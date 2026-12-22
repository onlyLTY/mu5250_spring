//! B31 接管模式的时区初始化与 SNTP 校时。
use crate::Device;
use anyhow::{ensure, Context, Result};
use std::{
    fs::File,
    io::Read,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{lookup_host, UdpSocket},
    time::timeout,
};

const TZ_PATH: &str = "/tmp/TZ";
const SERVERS: [&str; 7] = [
    "ntp.aliyun.com:123",
    "ntp.tencent.com:123",
    "cn.ntp.org.cn:123",
    "203.107.6.88:123",
    "119.28.183.184:123",
    "time.cloudflare.com:123",
    "pool.ntp.org:123",
];
const NTP_UNIX_OFFSET: u32 = 2_208_988_800;
const SERVER_TIMEOUT: Duration = Duration::from_millis(2500);

/// B31 的 /etc/TZ 指向 /tmp/TZ，已有设置优先。
pub fn ensure_timezone(d: &dyn Device) -> Result<()> {
    apply_timezone(d, None)
}

/// POSIX TZ 记录从当地时间换算到 UTC 的偏移，符号与 NITZ 相反。
pub fn format_posix_tz(offset_minutes: i16) -> String {
    match offset_minutes {
        0 => return "UTC0".into(),
        480 => return "CST-8".into(),
        _ => {}
    }
    let sign = if offset_minutes > 0 { '-' } else { '+' };
    let minutes = offset_minutes.unsigned_abs();
    let mut zone = format!("UTC{sign}{}", minutes / 60);
    if !minutes.is_multiple_of(60) {
        zone.push_str(&format!(":{:02}", minutes % 60));
    }
    zone
}

pub fn apply_timezone(d: &dyn Device, offset_minutes: Option<i16>) -> Result<()> {
    let Some(minutes) = offset_minutes else {
        return d.save_public(TZ_PATH, b"CST-8\n", false);
    };
    ensure!((-720..=840).contains(&minutes), "无效的时区偏移");
    let value = format!("{}\n", format_posix_tz(minutes));
    if d.read(TZ_PATH).as_deref() != Some(&value) {
        d.save_public(TZ_PATH, value.as_bytes(), true)?;
    }
    Ok(())
}

pub fn parse_reply(buf: &[u8], expected_origin: &[u8; 8]) -> Result<(i64, u32)> {
    ensure!(buf.len() >= 48, "SNTP 响应过短");
    ensure!(buf[0] >> 6 != 3, "SNTP 服务器未同步");
    ensure!(buf[0] & 7 == 4, "SNTP 响应模式错误");
    ensure!((1..=15).contains(&buf[1]), "SNTP 服务器层级无效");
    ensure!(&buf[24..32] == expected_origin, "SNTP 请求标识不匹配");
    ensure!(buf[40..48] != [0; 8], "SNTP 发送时间为空");

    // 32 位 NTP 秒数会在 2036 年回绕，模减后可直接表示 1970 至 2106 年的 Unix 秒。
    let secs = u32::from_be_bytes(buf[40..44].try_into()?).wrapping_sub(NTP_UNIX_OFFSET);
    ensure!(
        (1_735_689_600..=4_102_444_800).contains(&secs),
        "SNTP 时间越界"
    );
    let frac = u32::from_be_bytes(buf[44..48].try_into()?);
    let nsec = (u64::from(frac) * 1_000_000_000) >> 32;
    Ok((i64::from(secs), nsec as u32))
}

async fn query(server: &str) -> Result<(i64, u32)> {
    let peer = lookup_host(server)
        .await?
        .next()
        .context("未解析到 SNTP 地址")?;
    let socket = UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    socket.connect(peer).await?;
    let mut nonce = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let mut request = [0; 48];
    request[0] = 0x23;
    request[40..48].copy_from_slice(&nonce);
    socket.send(&request).await?;
    let mut reply = [0; 512];
    let size = socket.recv(&mut reply).await?;
    parse_reply(&reply[..size], &nonce)
}

async fn network_time(servers: &[&str]) -> Result<(i64, u32)> {
    let mut last_error = anyhow::anyhow!("未配置 SNTP 服务器");
    for &server in servers {
        let result = timeout(SERVER_TIMEOUT, query(server)).await;
        last_error = match result {
            Ok(Ok(time)) => return Ok(time),
            Ok(Err(e)) => e.context(server.to_owned()),
            Err(_) => anyhow::anyhow!("{server} 超时"),
        };
    }
    Err(last_error)
}

#[cfg(target_os = "linux")]
fn apply_system_time(secs: i64, nsec: u32) -> Result<()> {
    let ts = libc::timespec {
        tv_sec: secs as _,
        tv_nsec: nsec as _,
    };
    // SAFETY: ts 在系统调用期间有效，纳秒值由 SNTP 小数转换，范围为 0..1_000_000_000。
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_system_time(_secs: i64, _nsec: u32) -> Result<()> {
    anyhow::bail!("设置系统时间需要 Linux")
}

fn needs_adjustment(now: SystemTime, target: SystemTime) -> bool {
    match now.duration_since(target) {
        Ok(ahead) => ahead >= Duration::from_secs(2),
        Err(_) => true,
    }
}

pub async fn sync_once() -> Result<(i64, u32)> {
    let (secs, nsec) = network_time(&SERVERS).await?;
    let target = UNIX_EPOCH + Duration::new(secs as u64, nsec);
    if needs_adjustment(SystemTime::now(), target) {
        apply_system_time(secs, nsec)?;
    }
    Ok((secs, nsec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Fake;

    #[test]
    fn timezone_preserves_existing_setting() {
        let d = Fake::default();
        ensure_timezone(&d).unwrap();
        assert_eq!(d.read("/tmp/TZ").as_deref(), Some("CST-8\n"));
        d.put("/tmp/TZ", "UTC0\n");
        ensure_timezone(&d).unwrap();
        assert_eq!(d.read("/tmp/TZ").as_deref(), Some("UTC0\n"));
        apply_timezone(&d, Some(330)).unwrap();
        assert_eq!(d.read("/tmp/TZ").as_deref(), Some("UTC-5:30\n"));
        apply_timezone(&d, None).unwrap();
        assert!(apply_timezone(&d, Some(841)).is_err());
        assert_eq!(d.read("/tmp/TZ").as_deref(), Some("UTC-5:30\n"));
    }

    #[test]
    fn posix_offsets_reverse_the_sign_and_preserve_minutes() {
        for (minutes, zone) in [
            (480, "CST-8"),
            (540, "UTC-9"),
            (330, "UTC-5:30"),
            (345, "UTC-5:45"),
            (-480, "UTC+8"),
            (-210, "UTC+3:30"),
            (-15, "UTC+0:15"),
            (0, "UTC0"),
        ] {
            assert_eq!(format_posix_tz(minutes), zone);
        }
    }

    #[cfg(unix)]
    #[test]
    fn public_files_have_readable_permissions_and_atomic_replacements() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("TZ");
        let name = path.to_str().unwrap();
        crate::save_public_file(name, b"CST-8\n", false).unwrap();
        crate::save_public_file(name, b"UTC0\n", false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"CST-8\n");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
        let mut original = File::open(&path).unwrap();
        crate::save_public_file(name, b"UTC0\n", true).unwrap();
        let mut previous = String::new();
        original.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, "CST-8\n");
        assert_eq!(std::fs::read(&path).unwrap(), b"UTC0\n");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
    }

    fn reply(origin: &[u8], secs: u32, frac: u32) -> [u8; 48] {
        let mut buf = [0; 48];
        buf[0] = 0x24;
        buf[1] = 2;
        buf[24..32].copy_from_slice(origin);
        buf[40..44].copy_from_slice(&secs.wrapping_add(NTP_UNIX_OFFSET).to_be_bytes());
        buf[44..48].copy_from_slice(&frac.to_be_bytes());
        buf
    }

    #[tokio::test]
    async fn udp_falls_back_after_mismatched_origin() {
        let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a = first.local_addr().unwrap().to_string();
        let b = second.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            for (socket, wrong) in [(first, true), (second, false)] {
                let mut request = [0; 64];
                let (len, peer) = socket.recv_from(&mut request).await.unwrap();
                assert_eq!(len, 48);
                assert_eq!(request[0], 0x23);
                assert_eq!(&request[1..40], &[0; 39]);
                let mut response = reply(&request[40..48], 1_735_689_600, 0x8000_0000);
                if wrong {
                    response[31] ^= 1;
                }
                socket.send_to(&response, peer).await.unwrap();
            }
        });
        let time = network_time(&[&a, &b]).await.unwrap();
        assert_eq!(time, (1_735_689_600, 500_000_000));
        timeout(SERVER_TIMEOUT, server).await.unwrap().unwrap();
    }

    #[test]
    fn rejects_invalid_headers_and_timestamps() {
        let nonce = b"12345678";
        let valid = reply(nonce, 1_735_689_600, 0);
        assert!(parse_reply(&valid[..47], nonce).is_err());
        for (index, value) in [(0, 0xe4), (0, 0x23), (1, 0), (1, 16), (24, 0)] {
            let mut bad = valid;
            bad[index] = value;
            assert!(parse_reply(&bad, nonce).is_err());
        }
        for secs in [1_735_689_599, 4_102_444_801] {
            assert!(parse_reply(&reply(nonce, secs, 0), nonce).is_err());
        }
        let mut missing = valid;
        missing[40..48].fill(0);
        assert!(parse_reply(&missing, nonce).is_err());
    }

    #[test]
    fn decodes_both_ntp_eras_and_fraction_limits() {
        let nonce = b"12345678";
        for secs in [1_735_689_600, 2_085_978_495, 2_085_978_496, 4_102_444_800] {
            let mut buf = reply(nonce, secs, u32::MAX).to_vec();
            buf.extend([0; 16]);
            assert_eq!(
                parse_reply(&buf, nonce).unwrap(),
                (i64::from(secs), 999_999_999)
            );
        }
    }

    #[test]
    fn advances_immediately_but_avoids_small_backward_steps() {
        let target = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        assert!(needs_adjustment(target - Duration::from_nanos(1), target));
        assert!(!needs_adjustment(target, target));
        assert!(!needs_adjustment(
            target + Duration::from_millis(1999),
            target
        ));
        assert!(needs_adjustment(target + Duration::from_secs(2), target));
    }
}
