//! SDX75 B31 的 rmnet_ipa 私有 ABI。只在创建虚拟设备时发送 NEWLINK。
use crate::{Device, Linux};
use anyhow::{ensure, Result};
use std::io;

const EXT: u32 = 0x89fd;
const EXT_V2: u32 = 0x89fe;
const ETHTOOL: u32 = 0x8946;
const COUNTRY: u32 = 0x89f1;
const PARENT: &str = "rmnet_ipa0";
const DATA: &str = "rmnet_data0";
pub type Endpoints = (u32, u32, u32);
const DEFAULT: Endpoints = (1, 2, 30);

trait Driver {
    fn ioctl(&self, name: &str, request: u32, bytes: &mut [u8]) -> io::Result<()>;
    fn create(&self, packet: &[u8]) -> io::Result<()>;
}
#[cfg(not(target_os = "linux"))]
impl Driver for Linux {
    fn ioctl(&self, _: &str, _: u32, _: &mut [u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn create(&self, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{
        mem::{size_of_val, zeroed},
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };
    fn sock(domain: i32, ty: i32) -> io::Result<OwnedFd> {
        let fd = unsafe { libc::socket(domain, ty | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
    impl Driver for Linux {
        fn ioctl(&self, name: &str, request: u32, bytes: &mut [u8]) -> io::Result<()> {
            if name.is_empty() || name.len() >= libc::IFNAMSIZ || name.contains('\0') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let fd = sock(libc::AF_INET, libc::SOCK_DGRAM)?;
            // ifr_data 只在同步 ioctl 期间由内核读写。缓冲区由各 ABI 编码器分配。
            let mut ifr: libc::ifreq = unsafe { zeroed() };
            for (d, s) in ifr.ifr_name.iter_mut().zip(name.bytes()) {
                *d = s as _
            }
            ifr.ifr_ifru.ifru_data = bytes.as_mut_ptr().cast();
            if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, &mut ifr) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        fn create(&self, packet: &[u8]) -> io::Result<()> {
            let fd = sock(libc::AF_NETLINK, libc::SOCK_RAW)?;
            let fd = fd.as_raw_fd();
            let mut kernel: libc::sockaddr_nl = unsafe { zeroed() };
            kernel.nl_family = libc::AF_NETLINK as _;
            let tv = libc::timeval {
                tv_sec: 2,
                tv_usec: 0,
            };
            let mut ack = [0u8; 512];
            // NETLINK_ROUTE 自动绑定本地端口，单次请求只接受内核返回的 seq=1 ACK。
            let mut source: libc::sockaddr_nl = unsafe { zeroed() };
            let mut len = size_of_val(&source) as libc::socklen_t;
            let n = unsafe {
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&raw const tv).cast(),
                    size_of_val(&tv) as _,
                ) < 0
                    || libc::sendto(
                        fd,
                        packet.as_ptr().cast(),
                        packet.len(),
                        0,
                        (&raw const kernel).cast(),
                        len,
                    ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                libc::recvfrom(
                    fd,
                    ack.as_mut_ptr().cast(),
                    ack.len(),
                    0,
                    (&raw mut source).cast(),
                    &mut len,
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if n < 20 || source.nl_pid != 0 || ack[4..6] != 2u16.to_ne_bytes() || word(&ack, 8) != 1
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let code = word(&ack, 16) as i32;
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code.saturating_neg()));
            }
            Ok(())
        }
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn put(bytes: &mut [u8], offset: usize, n: u32) {
    bytes[offset..offset + 4].copy_from_slice(&n.to_ne_bytes())
}
fn ext(
    driver: &dyn Driver,
    name: &str,
    op: u32,
    data: u32,
    payload: &[u8],
) -> io::Result<[u8; 32]> {
    let mut msg = [0u8; 32];
    put(&mut msg, 0, op);
    put(&mut msg, 4, data);
    msg[8..8 + payload.len()].copy_from_slice(payload);
    driver.ioctl(name, EXT, &mut msg)?;
    Ok(msg)
}
fn query(driver: &dyn Driver, name: &str) -> io::Result<Endpoints> {
    let ep = ext(driver, name, 3, 0, &[])?;
    let pair = ext(driver, name, 0x10, 0, &[])?;
    Ok((word(&ep, 4), word(&pair, 4), word(&pair, 8)))
}
pub fn query_ipa_endpoints(ifname: &str) -> Endpoints {
    query(&Linux, ifname).unwrap_or(DEFAULT)
}

fn descriptor<T>(buf: &mut [T], size: u32, value: u32) -> [u8; 16] {
    let mut desc = [0; 16];
    desc[..8].copy_from_slice(&(buf.as_mut_ptr() as u64).to_ne_bytes());
    put(&mut desc, 8, size);
    put(&mut desc, 12, value);
    desc
}
fn format_v2<const N: usize>(
    driver: &dyn Driver,
    op: u32,
    mut params: [[u32; N]; 2],
) -> io::Result<()> {
    let mut endpoints = descriptor(&mut params, (N * 4) as u32, 2);
    let mut arg = descriptor(&mut endpoints, 16, op);
    match driver.ioctl(PARENT, EXT_V2, &mut arg) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(()),
        result => result,
    }
}

fn attr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
    buf.extend(((value.len() + 4) as u16).to_ne_bytes());
    buf.extend(kind.to_ne_bytes());
    buf.extend(value);
    buf.resize(buf.len().next_multiple_of(4), 0);
}
fn newlink(index: u32) -> Vec<u8> {
    let mut msg = vec![0; 32]; // nlmsghdr + ifinfomsg
    msg[4..6].copy_from_slice(&16u16.to_ne_bytes());
    msg[6..8].copy_from_slice(&0x605u16.to_ne_bytes()); // REQUEST | ACK | CREATE | EXCL
    put(&mut msg, 8, 1);
    attr(&mut msg, 31, &31u32.to_ne_bytes());
    attr(&mut msg, 5, &index.to_ne_bytes());
    attr(&mut msg, 3, b"rmnet_data0\0");
    let mut data = vec![];
    attr(&mut data, 1, &1u16.to_ne_bytes());
    attr(&mut data, 2, &[0x71, 0, 0, 0, 255, 255, 255, 255]);
    let mut info = vec![];
    attr(&mut info, 1, b"rmnet\0");
    attr(&mut info, 2, &data);
    attr(&mut msg, 18, &info);
    let len = msg.len() as u32;
    put(&mut msg, 0, len);
    msg
}

fn features(name: &str, strings: &[u8]) -> Vec<u8> {
    let blocks = (strings.len() / 32).div_ceil(32);
    let mut result = vec![0; 8 + 8 * blocks];
    put(&mut result, 0, 0x3b); // ETHTOOL_SFEATURES
    put(&mut result, 4, blocks as u32);
    for (i, s) in strings.as_chunks::<32>().0.iter().enumerate() {
        let feature = std::str::from_utf8(s).unwrap_or("").trim_end_matches('\0');
        let rmnet = name.starts_with("rmnet_");
        let on = feature == "rx-gro"
            || rmnet
                && matches!(
                    feature,
                    "rx-checksum"
                        | "tx-checksum-ipv4"
                        | "tx-checksum-ipv6"
                        | "tx-scatter-gather"
                        | "tx-generic-segmentation"
                        | "rx-gro-hw"
                );
        let off = matches!(feature, "rx-udp-gro-forwarding" | "rx-gro-list")
            || (rmnet || name.starts_with("wlan"))
                && (feature == "tx-udp-segmentation"
                    || feature.starts_with("tx-tcp") && feature.ends_with("-segmentation"));
        if on || off {
            let offset = 8 + 8 * (i / 32) + (i % 32) / 8;
            result[offset] |= 1 << (i % 8);
            if on {
                result[offset + 4] |= 1 << (i % 8)
            }
        }
    }
    result
}
fn set_features(driver: &dyn Driver, name: &str) -> io::Result<()> {
    let mut info = [0u8; 24];
    put(&mut info, 0, 0x37); // ETHTOOL_GSSET_INFO
    put(&mut info, 8, 1 << 4); // ETH_SS_FEATURES
    driver.ioctl(name, ETHTOOL, &mut info)?;
    let n = word(&info, 16);
    if !(1..=512).contains(&n) || word(&info, 8) == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut strings = vec![0; 12 + 32 * n as usize];
    put(&mut strings, 0, 0x1b);
    put(&mut strings, 4, 4);
    put(&mut strings, 8, n);
    driver.ioctl(name, ETHTOOL, &mut strings)?;
    let mut msg = features(name, &strings[12..]);
    if msg[8..].iter().any(|&b| b != 0) {
        driver.ioctl(name, ETHTOOL, &mut msg)?
    }
    Ok(())
}
fn offloads(dev: &dyn Device, driver: &dyn Driver) {
    for name in [
        PARENT, DATA, "wlan0", "wlan2", "br-lan", "usb0", "usb1", "ncm0", "ecm0", "rndis0",
    ] {
        if dev.exists(&format!("/sys/class/net/{name}")) {
            if let Err(e) = set_features(driver, name) {
                tracing::warn!("{name} ethtool: {e}")
            }
        }
    }
}
pub fn apply_offloads() {
    offloads(&Linux, &Linux)
}

fn initialize(dev: &dyn Device, driver: &dyn Driver) -> Result<()> {
    dev.set("/proc/sys/net/ipv6/conf/rmnet_ipa0/disable_ipv6", "1")?;
    let _ = dev.run("ip", &["-6", "addr", "flush", "dev", PARENT]);
    dev.run("ip", &["link", "set", "dev", PARENT, "up"])?;
    // GRO_HW 必须先于 ingress，否则不会建立 IPA WAN COAL 消费管道。
    offloads(dev, driver);
    if !dev.exists("/sys/class/net/rmnet_data0") {
        let index = dev
            .number("/sys/class/net/rmnet_ipa0/ifindex")
            .unwrap_or_default();
        ensure!(index > 0, "rmnet_ipa0 未就绪");
        let _ = ext(driver, PARENT, 0x14, 0, &[]);
        let pipes = (|| -> io::Result<()> {
            format_v2(
                driver,
                0,
                [[0, 0, 1, 1, 0, 0, 16, 20], [3, 0, 0, 0, 0, 0, 16, 20]],
            )?;
            format_v2(
                driver,
                1,
                [
                    [0, 0, 1, 8192, 32000, 500, 30, 16, 20, 0],
                    [1, 0, 1, 4096, 32000, 500, 30, 16, 20, 0],
                ],
            )?;
            if let Err(e) = ext(driver, PARENT, 5, 1, DATA.as_bytes()) {
                if !matches!(
                    e.raw_os_error(),
                    Some(libc::EEXIST | libc::EBUSY | libc::EPERM)
                ) {
                    return Err(e);
                }
            }
            let _ = ext(driver, PARENT, 0x18, 3, &[1]);
            Ok(())
        })();
        let _ = ext(driver, PARENT, 0x14, 1, &[]);
        pipes?;
        if !dev.exists("/sys/class/net/rmnet_data0") {
            if let Err(e) = driver.create(&newlink(index as u32)) {
                if !dev.exists("/sys/class/net/rmnet_data0") {
                    return Err(e.into());
                }
            }
        }
        offloads(dev, driver);
    }
    dev.run("ip", &["link", "set", "dev", DATA, "up"])?;
    Ok(())
}
pub fn init_rmnet() -> Result<Endpoints> {
    initialize(&Linux, &Linux)?;
    Ok(query_ipa_endpoints(PARENT))
}
pub fn push_wifi_country_code(ifname: &str, cc: &str) -> Result<()> {
    ensure!(
        cc.len() == 2 && cc.bytes().all(|v| v.is_ascii_uppercase()),
        "监管域须为两个大写字母"
    );
    let mut cmd = [0u8; 64];
    cmd[..10].copy_from_slice(format!("COUNTRY {cc}").as_bytes());
    Linux.ioctl(ifname, COUNTRY, &mut descriptor(&mut cmd, 11, 64))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Fake;
    impl Driver for Fake {
        fn ioctl(&self, _: &str, request: u32, data: &mut [u8]) -> io::Result<()> {
            self.log.lock().unwrap().push(format!(
                "{request:x}:{}:{}",
                word(data, if request == EXT_V2 { 12 } else { 0 }),
                word(data, 4)
            ));
            if request == EXT_V2 && word(data, 12) == 1 && self.exists("fail") {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        }
        fn create(&self, msg: &[u8]) -> io::Result<()> {
            assert_eq!(word(msg, 0), msg.len() as u32);
            assert_eq!(&msg[msg.len() - 8..], &[113, 0, 0, 0, 255, 255, 255, 255]);
            self.log.lock().unwrap().push("NEWLINK".into());
            Ok(())
        }
    }
    #[test]
    fn init_order_and_clock_unvote() {
        let dev = Fake::default();
        dev.put("/sys/class/net/rmnet_ipa0/ifindex", "42");
        initialize(&dev, &dev).unwrap();
        let log = dev.take();
        assert_eq!(log[0], "disable_ipv6=1");
        assert_eq!(log[3], "89fd:20:0");
        assert!(log[4].starts_with("89fe:0:"));
        assert!(log[5].starts_with("89fe:1:"));
        assert_eq!(
            &log[6..10],
            ["89fd:5:1", "89fd:24:3", "89fd:20:1", "NEWLINK"]
        );
        assert!(!log.join("").contains("xps"));
        dev.put("fail", "");
        assert!(initialize(&dev, &dev).is_err());
        assert_eq!(dev.take().last().unwrap(), "89fd:20:1");
    }
    #[test]
    fn ethtool_masks() {
        let names = [
            "rx-checksum",
            "tx-checksum-ipv4",
            "tx-checksum-ipv6",
            "tx-scatter-gather",
            "tx-generic-segmentation",
            "rx-gro",
            "rx-gro-hw",
            "tx-tcp6-segmentation",
            "tx-udp-segmentation",
            "rx-udp-gro-forwarding",
            "rx-gro-list",
            "other",
        ];
        let mut raw = vec![0; 32 * names.len()];
        for (i, s) in names.iter().enumerate() {
            raw[32 * i..32 * i + s.len()].copy_from_slice(s.as_bytes())
        }
        let mask = features(DATA, &raw);
        assert_eq!(word(&mask, 8), 2047);
        assert_eq!(word(&mask, 12), 127);
        assert_eq!(word(&features("wlan2", &raw), 12), 32);
    }
}
