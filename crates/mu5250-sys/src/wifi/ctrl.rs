//! 直接查询 hostapd 控制接口和 Linux 邻居表。
use super::valid_mac;
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    net::Ipv6Addr,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_millis(500);

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn hostapd_query(ctrl_dir: &str, iface: &str, cmd: &str) -> Result<String> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let mut dir = PathBuf::from("/tmp/mu5250");
    if !dir.is_dir() {
        dir = std::env::temp_dir();
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("hostapd_ctrl_{}_{seq}.sock", std::process::id()));
    let socket = UnixDatagram::bind(&path)?;
    let _guard = SocketPath(path);
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    socket.connect(Path::new(ctrl_dir).join(iface))?;

    let mut buf = [0; 8192];
    let mut query = |request: &str| -> Result<String> {
        socket.send(request.as_bytes())?;
        let len = socket.recv(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..len]).into_owned())
    };
    match cmd {
        "status" => return query("STATUS"),
        "all_sta" => {}
        _ => return query(cmd),
    }

    let mut seen = HashSet::new();
    let mut stations = String::new();
    let mut request = String::from("STA-FIRST");
    for _ in 0..256 {
        let reply = query(&request)?;
        let Some(mac) = reply.lines().next().map(str::trim) else {
            break;
        };
        if reply.starts_with("FAIL") || !valid_mac(mac) || !seen.insert(mac.to_ascii_lowercase()) {
            break;
        }
        if !stations.is_empty() {
            stations.push('\n');
        }
        stations.push_str(reply.trim_end_matches('\n'));
        request = format!("STA-NEXT {mac}");
    }
    Ok(stations)
}

// Linux UAPI 使用本机字节序，消息和属性均按 4 字节对齐。按字节读以兼容未对齐的切片。
const NLMSG_HDRLEN: usize = 16;
const NDMSG_LEN: usize = 12;
const RTM_NEWNEIGH: u16 = 28;
const AF_INET6: u8 = 10;
const NUD_INCOMPLETE: u16 = 0x01;
const NUD_FAILED: u16 = 0x20;
const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;

fn messages(mut buf: &[u8]) -> impl Iterator<Item = (u16, u16, &[u8])> {
    std::iter::from_fn(move || {
        let header = buf.get(..NLMSG_HDRLEN)?;
        let len = u32::from_ne_bytes(header[..4].try_into().unwrap()) as usize;
        let kind = u16::from_ne_bytes([header[4], header[5]]);
        let flags = u16::from_ne_bytes([header[6], header[7]]);
        let payload = buf.get(NLMSG_HDRLEN..len)?;
        buf = buf.get(len.next_multiple_of(4)..).unwrap_or_default();
        Some((kind, flags, payload))
    })
}

fn neighbor(msg: &[u8], target_ifindex: i32) -> Option<(String, Ipv6Addr)> {
    let mut attrs = msg.get(NDMSG_LEN..)?;
    let ifindex = i32::from_ne_bytes(msg[4..8].try_into().unwrap());
    let state = u16::from_ne_bytes([msg[8], msg[9]]);
    if msg[0] != AF_INET6 || ifindex != target_ifindex || state & (NUD_FAILED | NUD_INCOMPLETE) != 0
    {
        return None;
    }

    let mut ip = None;
    let mut mac = None;
    while attrs.len() >= 4 {
        let len = u16::from_ne_bytes([attrs[0], attrs[1]]) as usize;
        let kind = u16::from_ne_bytes([attrs[2], attrs[3]]);
        let value = attrs.get(4..len)?;
        match (kind, value) {
            (NDA_DST, bytes) if bytes.len() == 16 => {
                ip = Some(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).unwrap()));
            }
            (NDA_LLADDR, [a, b, c, d, e, f]) => {
                mac = Some(format!("{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}"));
            }
            _ => {}
        }
        attrs = attrs.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Some((mac?, ip?))
}

pub(crate) fn parse_rtm_newneigh(
    buf: &[u8],
    target_ifindex: i32,
) -> HashMap<String, Vec<Ipv6Addr>> {
    let mut grouped = HashMap::<String, Vec<Ipv6Addr>>::new();
    for (kind, _, msg) in messages(buf) {
        if kind == RTM_NEWNEIGH {
            if let Some((mac, ip)) = neighbor(msg, target_ifindex) {
                grouped.entry(mac).or_default().push(ip);
            }
        }
    }
    grouped
}

#[cfg(target_os = "linux")]
pub fn ipv6_neighbors(iface: &str) -> Result<HashMap<String, Vec<String>>> {
    use anyhow::{bail, ensure};
    use std::{
        io, mem,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    let ifindex: i32 = std::fs::read_to_string(format!("/sys/class/net/{iface}/ifindex"))?
        .trim()
        .parse()?;
    ensure!(ifindex > 0, "接口编号无效");
    // SAFETY: socket 成功后将新描述符的唯一所有权交给 OwnedFd。
    let fd = unsafe {
        let raw = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        );
        if raw < 0 {
            return Err(io::Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(raw)
    };
    // SAFETY: 全零 sockaddr_nl 的 pid 和 groups 指向内核，保留字段也必须为零。
    let mut kernel: libc::sockaddr_nl = unsafe { mem::zeroed() };
    kernel.nl_family = libc::AF_NETLINK as _;
    let timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: TIMEOUT.as_micros() as _,
    };
    // SAFETY: 指针指向有效的 timeval，长度与其类型一致。
    if unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            mem::size_of_val(&timeout) as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error().into());
    }

    let mut request = [0u8; NLMSG_HDRLEN + NDMSG_LEN];
    let size = request.len() as u32;
    request[..4].copy_from_slice(&size.to_ne_bytes());
    request[4..6].copy_from_slice(&libc::RTM_GETNEIGH.to_ne_bytes());
    let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
    request[6..8].copy_from_slice(&flags.to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[NLMSG_HDRLEN] = AF_INET6;
    request[NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8].copy_from_slice(&ifindex.to_ne_bytes());
    // SAFETY: 请求和目标地址的指针、长度在调用期间均有效。
    if unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
            (&kernel as *const libc::sockaddr_nl).cast(),
            mem::size_of_val(&kernel) as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error().into());
    }

    let mut grouped = HashMap::<String, Vec<Ipv6Addr>>::new();
    let mut buf = vec![0u8; 65536];
    loop {
        // SAFETY: recv 最多写入 buf.len() 字节，MSG_TRUNC 返回完整报文长度。
        let n = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(
            n > 0 && n as usize <= buf.len(),
            "Netlink 邻居表报文为空或被截断"
        );
        let data = &buf[..n as usize];
        for (mac, ips) in parse_rtm_newneigh(data, ifindex) {
            grouped.entry(mac).or_default().extend(ips);
        }
        for (kind, flags, payload) in messages(data) {
            ensure!(
                flags & libc::NLM_F_DUMP_INTR as u16 == 0,
                "Netlink 邻居表查询中断"
            );
            match kind as i32 {
                libc::NLMSG_ERROR => bail!("Netlink 邻居表查询失败"),
                libc::NLMSG_DONE => {
                    ensure!(
                        payload.is_empty() || payload.starts_with(&[0; 4]),
                        "Netlink 邻居表查询未完成"
                    );
                    return Ok(super::sorted_ipv6_neighbors(grouped));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(cmd: &str, steps: &[(&str, &str)]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let server = UnixDatagram::bind(dir.path().join("wlan2")).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut buf = [0; 128];
                let mut paths = Vec::new();
                for &(request, reply) in steps {
                    let (n, addr) = server.recv_from(&mut buf).unwrap();
                    assert_eq!(&buf[..n], request.as_bytes());
                    let path = addr.as_pathname().unwrap();
                    assert!(path.exists());
                    paths.push(path.to_owned());
                    server.send_to(reply.as_bytes(), path).unwrap();
                }
                paths
            });
            let reply = hostapd_query(dir.path().to_str().unwrap(), "wlan2", cmd).unwrap();
            let paths = worker.join().unwrap();
            assert!(paths.iter().all(|path| !path.exists()));
            reply
        })
    }

    #[test]
    fn hostapd_status_and_raw_commands_clean_up_sockets() {
        assert_eq!(
            exchange("status", &[("STATUS", "state=ENABLED\n")]),
            "state=ENABLED\n"
        );
        assert_eq!(exchange("PING", &[("PING", "PONG\n")]), "PONG\n");
    }

    #[test]
    fn hostapd_walks_stations_until_fail_or_empty() {
        let stations = exchange(
            "all_sta",
            &[
                ("STA-FIRST", "00:11:22:aa:bb:cc\nsignal=-44\n"),
                (
                    "STA-NEXT 00:11:22:aa:bb:cc",
                    "aa:bb:cc:dd:ee:ff\nsignal=-55",
                ),
                ("STA-NEXT aa:bb:cc:dd:ee:ff", "FAIL\n"),
            ],
        );
        assert_eq!(
            stations,
            "00:11:22:aa:bb:cc\nsignal=-44\naa:bb:cc:dd:ee:ff\nsignal=-55"
        );
        for reply in ["FAIL\n", ""] {
            assert!(exchange("all_sta", &[("STA-FIRST", reply)]).is_empty());
        }
    }

    #[test]
    fn hostapd_breaks_a_repeated_station_cycle() {
        let stations = exchange(
            "all_sta",
            &[
                ("STA-FIRST", "00:11:22:aa:bb:cc"),
                ("STA-NEXT 00:11:22:aa:bb:cc", "00:11:22:AA:BB:CC\n"),
            ],
        );
        assert_eq!(stations, "00:11:22:aa:bb:cc");
    }

    fn packet(ip: &str, index: i32, state: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 60];
        buf[..4].copy_from_slice(&60u32.to_ne_bytes());
        buf[4..6].copy_from_slice(&28u16.to_ne_bytes());
        buf[16] = 10;
        buf[20..24].copy_from_slice(&index.to_ne_bytes());
        buf[24..26].copy_from_slice(&state.to_ne_bytes());
        // 先放 6 字节 MAC，确保解析下一项时跨过 2 字节填充。
        buf[28..30].copy_from_slice(&10u16.to_ne_bytes());
        buf[30..32].copy_from_slice(&2u16.to_ne_bytes());
        buf[32..38].copy_from_slice(&[0, 0x11, 0x22, 0xaa, 0xbb, 0xcc]);
        buf[40..42].copy_from_slice(&20u16.to_ne_bytes());
        buf[42..44].copy_from_slice(&1u16.to_ne_bytes());
        buf[44..60].copy_from_slice(&ip.parse::<Ipv6Addr>().unwrap().octets());
        buf
    }

    #[test]
    fn netlink_filters_interface_family_state_and_message_type() {
        let mut wrong_family = packet("::1", 8, 2);
        wrong_family[16] = 2;
        let mut deleted = packet("::2", 8, 2);
        deleted[4..6].copy_from_slice(&29u16.to_ne_bytes());
        let buf = [
            packet("fe80::3", 8, 2),
            packet("2409::a", 9, 2),
            packet("2409::b", 8, 0x20),
            packet("2409::c", 8, 0x01),
            wrong_family,
            deleted,
            packet("fd00::5", 8, 4),
            packet("2409::d", 8, 8),
            packet("fe80::3", 8, 2),
        ]
        .concat();
        let grouped = super::super::sorted_ipv6_neighbors(parse_rtm_newneigh(&buf, 8));
        assert_eq!(grouped.len(), 1);
        assert_eq!(
            grouped["00:11:22:aa:bb:cc"],
            ["2409::d", "fd00::5", "fe80::3"]
        );
    }

    #[test]
    fn netlink_ignores_truncated_messages_and_invalid_lengths() {
        let buf = packet("2409::a", 8, 2);
        for n in 0..buf.len() {
            assert!(parse_rtm_newneigh(&buf[..n], 8).is_empty());
            let mut truncated = buf.clone();
            truncated[..4].copy_from_slice(&(n as u32).to_ne_bytes());
            assert!(parse_rtm_newneigh(&truncated, 8).is_empty());
        }
        for offset in [28, 40] {
            for len in [0u16, 3, 4, 9, u16::MAX] {
                let mut bad = buf.clone();
                bad[offset..offset + 2].copy_from_slice(&len.to_ne_bytes());
                assert!(parse_rtm_newneigh(&bad, 8).is_empty());
            }
        }
    }
}
