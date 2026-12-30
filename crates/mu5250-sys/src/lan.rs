use crate::{Device, Services};
use anyhow::{ensure, Context, Result};
use mu5250_proto::config::LanConfig;
use std::{fmt::Write, net::Ipv4Addr};

const DNS: &str = "/tmp/mu5250/dnsmasq.conf";
const DNSMASQ: &str = "/data/mu5250_spring/bin/dnsmasq";
const RESOLV_DIR: &str = "/tmp/resolv.conf.d";
const RESOLV_AUTO: &str = "/tmp/resolv.conf.d/resolv.conf.auto";
pub(super) const ZWRT_REDIRECT: &str = "/etc/config/zwrt_redirect";
pub(super) const ZWRT_ROUTER: &str = "/etc/config/zwrt_router";
pub(super) const IPACM_LOG: &str = "/data/data_ipa/log_file.txt";
const RAM_IPACM_LOG: &str = "/tmp/mu5250/ipacm.log";
const XML: &str = "/tmp/mu5250/IPACM_cfg.xml";
const SHIM: &str = "/data/mu5250_spring/lib/libmu5250_ipacm_shim.so";

pub fn dnsmasq(c: &LanConfig) -> Result<String> {
    dnsmasq_with_proxy(c, false)
}
pub fn dnsmasq_with_proxy(c: &LanConfig, proxy_dns: bool) -> Result<String> {
    let mut conf = String::from(
        "interface=br-lan\ninterface=lo\nbind-dynamic\nno-resolv\ndomain-needed\nbogus-priv\n\
         dhcp-leasefile=/tmp/mu5250/dnsmasq.leases\npid-file=/tmp/mu5250/dnsmasq.pid\n",
    );
    conf.push_str(if proxy_dns {
        "cache-size=0\nserver=127.0.0.1#1053\n"
    } else {
        "cache-size=4000\nall-servers\nmin-cache-ttl=120\nuse-stale-cache=3600\n\
         server=223.5.5.5\nserver=223.6.6.6\nserver=119.29.29.29\n\
         server=2400:3200::1\nserver=2400:3200:baba::1\nserver=2402:4e00::\n"
    });
    if c.dhcp_enabled {
        ensure!((1..=30).contains(&c.prefix_len), "DHCP 需要可用主机地址");
        let addr = u32::from(c.address);
        let mask = u32::MAX << (32 - c.prefix_len);
        let network = addr & mask;
        let broadcast = network | !mask;
        ensure!(
            addr != network && addr != broadcast,
            "网关不能用网络地址或广播地址"
        );
        let (start, end) = if addr - network <= broadcast - addr {
            let start = if c.prefix_len <= 24 && addr - network < 100 {
                network + 100
            } else {
                addr + 1
            };
            (start, (broadcast - 1).min(start.saturating_add(149)))
        } else {
            (network + 1, (addr - 1).min(network + 150))
        };
        writeln!(
            conf,
            "dhcp-authoritative\ndhcp-range={},{},{},12h\ndhcp-option=3,{}\ndhcp-option=6,{}",
            Ipv4Addr::from(start),
            Ipv4Addr::from(end),
            Ipv4Addr::from(mask),
            c.address,
            c.address
        )?;
    }
    // SLAAC 独立于 IPv4 地址池，拨号后从 br-lan 动态获取委派前缀。
    // IPv6 RA 统一通告本机路由器作为 DNS（与 IPv4 dhcp-option=6 一致），
    // 切换透明代理时由本机 dnsmasq 无缝切到 Fake-IP，避免客户端缓存旧上游 RDNSS 绕过 Mihomo。
    conf.push_str(
        "enable-ra\ndhcp-range=::,constructor:br-lan,ra-only,64,12h\n\
         dhcp-option=option6:dns-server,[::]\n",
    );
    Ok(conf)
}
pub fn ipacm_xml() -> String {
    let mut text = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<system xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ipacm_cfg.xsd">
<ODUCFG><OduMode>router</OduMode><eMBMS_offload>0</eMBMS_offload></ODUCFG>
<LANStats><EnableLANStats>0</EnableLANStats></LANStats>
<PublicIpSupport><EnablePublicIpSupport>0</EnablePublicIpSupport></PublicIpSupport>
<IPACM><IPACMIface>
"#,
    );
    for (prefix, indices, category) in [
        ("rmnet_data", 0..1, "WAN"),
        ("rmnet_eth", 0..1, "WAN"),
        ("rmnet_data", 1..9, "WAN"),
        ("wlan", 0..5, "UNKNOWN"),
    ] {
        for i in indices {
            let mode = if prefix == "wlan" {
                "<WlanMode>full</WlanMode>"
            } else if category == "WAN" && i == 0 {
                "<Mode>ROUTER</Mode>"
            } else {
                ""
            };
            let _ = writeln!(
                text,
                "<Iface><Name>{prefix}{i}</Name><Category>{category}</Category>{mode}</Iface>"
            );
        }
    }
    text.push_str("<Iface><Name>br-lan</Name><Category>VIRTUAL</Category></Iface>\n");
    for i in 0..4 {
        let _ = writeln!(
            text,
            "<Iface><Name>mld{i}</Name><Category>UNKNOWN</Category></Iface>"
        );
    }
    text.push_str("</IPACMIface>
<GREFlag><GREAutolearn>1</GREAutolearn><GREEnabled>0</GREEnabled><GREServer>172.20.98.78</GREServer></GREFlag>
<PolicyBasedRouting><StaticPolicyEnabled>0</StaticPolicyEnabled><DSCPMode>1</DSCPMode></PolicyBasedRouting>
<IPACMALG>\n");
    for (proto, port, name) in [
        ("TCP", 21, "FTP"),
        ("TCP", 554, "RTSP"),
        ("TCP", 5060, "SIP"),
        ("UDP", 5060, "SIP"),
        ("TCP", 4500, "IPSEC"),
        ("UDP", 4500, "IPSEC"),
        ("TCP", 1723, "PPTP"),
        ("UDP", 69, "TFTP"),
        ("UDP", 53, "DNS"),
        ("TCP", 53, "DNS"),
        ("UDP", 10080, "AMANDA"),
        ("UDP", 1719, "H323"),
        ("TCP", 1720, "H323"),
        ("TCP", 6667, "IRC"),
        ("UDP", 137, "NETBIOS_NS"),
        ("UDP", 138, "NETBIOS_NS"),
        ("TCP", 6566, "SANE"),
        ("UDP", 67, "DHCP"),
    ] {
        let _=writeln!(text,"<ALG><Protocol>{proto}</Protocol><Port>{port}</Port><Description>{name}</Description></ALG>");
    }
    text.push_str("</IPACMALG>
<IPACMNAT><MaxNatEntries>4096</MaxNatEntries><NatTableType>HYBRID</NatTableType></IPACMNAT>
<IPACMIPV6CT><IPv6CTEnabled>1</IPv6CTEnabled><CTTableType>HYBRID</CTTableType><MaxIpv6CTEntries>4096</MaxIpv6CTEntries></IPACMIPV6CT>
<IPACMIPV6NAT><IPV6NATEnabled>0</IPV6NATEnabled></IPACMIPV6NAT>
<IPACML2TP><IPACML2TPEnabled>0</IPACML2TPEnabled></IPACML2TP>
<IPACMMPDN><IPACMMPDNEnabled>1</IPACMMPDNEnabled></IPACMMPDN>
<IPACMEMESH><IPACMEMESHEnabled>0</IPACMEMESHEnabled><IPACMEMESHMode>0</IPACMEMESHMode><IPACMEMESHTrafficSeparation>0</IPACMEMESHTrafficSeparation></IPACMEMESH>
<IPACMDUALBACKHAUL><IPACMDUALBHEnabled>0</IPACMDUALBHEnabled></IPACMDUALBACKHAUL>
<IPACMEoGRE><IPACMv6optEnabled>0</IPACMv6optEnabled></IPACMEoGRE>
<IPACMVLANMPDN><IPACMVlanMpdnEnabled>0</IPACMVlanMpdnEnabled></IPACMVLANMPDN>
<IPACMQOS><IPACMQOSEnabled>0</IPACMQOSEnabled></IPACMQOS>
<IPACMPPPOE><IPACMPPPOEEnabled>0</IPACMPPPOEEnabled></IPACMPPPOE>
<IPACMIPOEEthVlanWan><IPOEEthVlanWanEnabled>0</IPOEEthVlanWanEnabled><IPOEVlanLanWanIface>eth0</IPOEVlanLanWanIface></IPACMIPOEEthVlanWan>
<MultiVlanBridgeConfig><MultiVlanOnBridgeEnable>0</MultiVlanOnBridgeEnable></MultiVlanBridgeConfig>
<InterBridgeLanToLanConfig><InterBridgeLanToLanEnable>0</InterBridgeLanToLanEnable></InterBridgeLanToLanConfig>
<LAN2LANStats><EnableLAN2LANStats>0</EnableLAN2LANStats></LAN2LANStats>
<IPACMMSGFLT><IPACMMSGFLTEnable>0</IPACMMSGFLTEnable></IPACMMSGFLT>
<IPACMMAPE><IPACMMAPEEnable>0</IPACMMAPEEnable><MAPEPhyIface>eth0</MAPEPhyIface></IPACMMAPE>
<IPACMLog><IPACMfilevar>65536</IPACMfilevar></IPACMLog>
</IPACM></system>\n");
    text
}
// 原厂 dnsmasq 通过 libzterouter 读取 UCI，接管时原厂 WAN 状态会一直显示断开。
fn prepare_stock_dns(d: &dyn Device, s: &mut Services) -> Result<()> {
    for (target, source, key, value) in [
        (ZWRT_REDIRECT, "/tmp/mu5250/zwrt_redirect", "switch", "0"),
        (
            ZWRT_ROUTER,
            "/tmp/mu5250/zwrt_router",
            "current_wan_status",
            "ipv4_ipv6_connected",
        ),
    ] {
        if s.mounted(d, target) {
            continue;
        }
        let original = d
            .read(target)
            .with_context(|| format!("无法读取 {target}"))?;
        let mut ram = String::with_capacity(original.len());
        let replacement = format!("option {key} '{value}'");
        let mut found = false;
        for line in original.split_inclusive('\n') {
            let directive = line.split_once('#').map_or(line, |(text, _)| text).trim();
            let mut fields = directive.split_ascii_whitespace();
            if fields.next() == Some("option") && fields.next() == Some(key) {
                ram.push_str(&line.replacen(directive, &replacement, 1));
                found = true;
            } else {
                ram.push_str(line);
            }
        }
        ensure!(found, "{target} 缺少选项 {key}");
        d.save(source, ram.as_bytes())?;
        s.bind(d, source, target)?;
    }
    Ok(())
}

pub fn dns(d: &dyn Device, s: &mut Services, lan: &LanConfig) -> Result<()> {
    dns_with_proxy(d, s, lan, false)
}
pub fn dns_with_proxy(
    d: &dyn Device,
    s: &mut Services,
    lan: &LanConfig,
    proxy_dns: bool,
) -> Result<()> {
    d.save(DNS, dnsmasq_with_proxy(lan, proxy_dns)?.as_bytes())?;
    // 接管模式跳过 netifd，补齐 /etc/resolv.conf 链接的目标文件。
    d.mkdir(RESOLV_DIR)?;
    // 本机流量不经过 br-lan 的 TPROXY，不能将 Fake-IP 返回给拨号和订阅下载进程。
    let resolv = if proxy_dns {
        "nameserver 223.5.5.5\nnameserver 119.29.29.29\n"
    } else {
        "nameserver 127.0.0.1\nnameserver 223.5.5.5\nnameserver 119.29.29.29\n"
    };
    d.save(RESOLV_AUTO, resolv.as_bytes())?;
    // Device 默认以 0700/0600 创建目录和文件，普通进程也需要读取系统 DNS。
    d.run("chmod", &["a+rX", RESOLV_DIR, RESOLV_AUTO])?;
    let program = if d.exists(DNSMASQ) {
        DNSMASQ
    } else {
        prepare_stock_dns(d, s)?;
        "/usr/sbin/dnsmasq"
    };
    s.start(d, "dnsmasq", program, &["-k", "-C", DNS], &[])
}
pub fn ra(_d: &dyn Device, _s: &mut Services) -> Result<()> {
    // dnsmasq 的 constructor:br-lan 自动跟踪重拨后的地址变化。
    Ok(())
}
pub fn ipacm(d: &dyn Device, s: &mut Services) -> Result<()> {
    ensure!(d.exists(SHIM), "缺少 IPACM shim");
    for directory in [
        "/var/run/data/ipa",
        "/dev/socket/data/ipa",
        "/tmp/data_ipa",
        "/data/misc/ipa",
        "/data/data_ipa",
    ] {
        d.mkdir(directory)?
    }
    if !s.mounted(d, "/etc/data/ipa/IPACM_cfg.xml") {
        d.save(XML, ipacm_xml().as_bytes())?;
        s.bind(d, XML, "/etc/data/ipa/IPACM_cfg.xml")?;
    }
    if !s.mounted(d, IPACM_LOG) {
        d.remove(IPACM_LOG);
        d.save(IPACM_LOG, &[])?;
        d.save(RAM_IPACM_LOG, &[])?;
        s.bind(d, RAM_IPACM_LOG, IPACM_LOG)?;
    }
    for (name, value) in [
        ("nf_conntrack_tcp_be_liberal", "1"),
        ("nf_conntrack_acct", "1"),
        ("nf_conntrack_pkt_threshold", "5"),
    ] {
        let path = format!("/proc/sys/net/netfilter/{name}");
        if d.exists(&path) {
            d.set(&path, value)?
        }
    }
    for iface in ["wlan0", "wlan1", "wlan2", "wlan3"] {
        crate::wifi::ensure_ipa_ipv4(d, iface);
    }
    s.start(d, "ipacm", "/usr/bin/ipacm", &[], &[("LD_PRELOAD", SHIM)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Fake;

    const REDIRECT: &str =
        "config redirect 'main'\n\toption switch '1'  # redirect\n\toption switch_extra '1'\n";
    const ROUTER: &str = "config router 'main'\n# option current_wan_status 'old'\n  option\tcurrent_wan_status 'disconnected'\n  option status 'disconnected'";

    fn stock_device() -> Fake {
        let d = Fake::default();
        d.put("/etc/config/zwrt_redirect", REDIRECT);
        d.put("/etc/config/zwrt_router", ROUTER);
        d
    }

    fn assert_dns_files(d: &Fake) {
        let config = d.read(DNS).unwrap();
        for line in ["interface=lo", "interface=br-lan", "no-resolv"] {
            assert!(config.lines().any(|v| v == line));
        }
        assert_eq!(
            d.read("/tmp/resolv.conf.d/resolv.conf.auto").unwrap(),
            "nameserver 127.0.0.1\nnameserver 223.5.5.5\nnameserver 119.29.29.29\n"
        );
    }

    #[test]
    fn bundled_dnsmasq_owns_ra_without_stock_dns_mounts() {
        let d = stock_device();
        d.put("/data/mu5250_spring/bin/dnsmasq", "dnsmasq");
        d.put(SHIM, "shim");
        d.put("/proc/sys/net/netfilter/nf_conntrack_pkt_threshold", "0");
        let mut s = Services::default();
        dns(&d, &mut s, &LanConfig::default()).unwrap();
        assert_dns_files(&d);
        ra(&d, &mut s).unwrap();
        assert!(s.running("dnsmasq") && !s.running("odhcpd"));
        let log = d.take();
        assert!(!log.iter().any(|cmd| cmd.contains("zwrt_")));
        assert!(!d.exists("/tmp/mu5250/zwrt_redirect") && !d.exists("/tmp/mu5250/zwrt_router"));
        let last = log.last().unwrap();
        assert!(
            last.starts_with("spawn /data/mu5250_spring/bin/dnsmasq ")
                && !last.contains("LD_PRELOAD")
        );
        ipacm(&d, &mut s).unwrap();
        assert!(s.running("ipacm") && s.running("dnsmasq"));
        let log = d.take();
        assert_eq!(log.iter().filter(|v| v.contains("LD_PRELOAD")).count(), 1);
        let last = log.last().unwrap();
        assert!(last.contains(SHIM) && last.contains("/usr/bin/ipacm"));
        assert!(log.contains(&"nf_conntrack_pkt_threshold=5".to_string()));
        assert!(log.contains(&format!("mount --bind {RAM_IPACM_LOG} {IPACM_LOG}")));
        s.shutdown(&d);
        assert_eq!(
            d.take(),
            [
                "umount /data/data_ipa/log_file.txt",
                "umount /etc/data/ipa/IPACM_cfg.xml"
            ]
        );
        assert!(!s.running("ipacm"));
    }

    #[test]
    fn ipacm_sets_ipv4_on_existing_wlan_interfaces_before_spawn() {
        let d = Fake::default();
        d.put(SHIM, "shim");
        for iface in ["wlan1", "wlan2", "wlan3"] {
            d.put(&format!("/sys/class/net/{iface}"), "");
        }
        ipacm(&d, &mut Services::default()).unwrap();
        let log = d.take();
        let addresses: Vec<_> = log
            .iter()
            .filter(|cmd| cmd.starts_with("ip addr replace "))
            .collect();
        assert_eq!(
            addresses,
            [
                "ip addr replace 169.254.31.1/24 dev wlan1",
                "ip addr replace 169.254.32.1/24 dev wlan2",
                "ip addr replace 169.254.33.1/24 dev wlan3",
            ]
        );
        assert!(log.last().unwrap().starts_with("spawn /usr/bin/ipacm "));
    }

    #[test]
    fn ipacm_binds_log_to_tmpfs_idempotently_and_unmounts_on_shutdown() {
        let d = Fake::default();
        d.put(SHIM, "shim");
        d.put(IPACM_LOG, "stale flash log");
        let mut s = Services::default();
        assert!(crate::RAM_TARGETS.contains(&IPACM_LOG));

        ipacm(&d, &mut s).unwrap();
        assert_eq!(d.read(IPACM_LOG).as_deref(), Some(""));
        assert_eq!(d.read(RAM_IPACM_LOG).as_deref(), Some(""));
        let log = d.take();
        assert!(log.contains(&format!("mount --bind {RAM_IPACM_LOG} {IPACM_LOG}")));

        ipacm(&d, &mut s).unwrap();
        assert!(!d.take().iter().any(|cmd| cmd.starts_with("mount ")));

        s.shutdown(&d);
        assert_eq!(
            d.take(),
            [
                format!("umount {IPACM_LOG}"),
                "umount /etc/data/ipa/IPACM_cfg.xml".into()
            ]
        );
    }

    #[test]
    fn stock_dnsmasq_overrides_redirect_and_wan_only_in_ram() {
        let d = stock_device();
        let mut s = Services::default();
        dns(&d, &mut s, &LanConfig::default()).unwrap();
        assert_dns_files(&d);
        assert!(s.running("dnsmasq"));
        let log = d.take();
        assert!(log.ends_with(&[
            "mount --bind /tmp/mu5250/zwrt_redirect /etc/config/zwrt_redirect".into(),
            "mount --bind /tmp/mu5250/zwrt_router /etc/config/zwrt_router".into(),
            format!("spawn /usr/sbin/dnsmasq {:?} []", ["-k", "-C", DNS]),
        ]));
        assert_eq!(
            d.read("/tmp/mu5250/zwrt_redirect").unwrap(),
            REDIRECT.replace("switch '1'", "switch '0'")
        );
        assert_eq!(
            d.read("/tmp/mu5250/zwrt_router").unwrap(),
            ROUTER.replace(
                "option\tcurrent_wan_status 'disconnected'",
                "option current_wan_status 'ipv4_ipv6_connected'"
            )
        );
        assert_eq!(d.read(ZWRT_REDIRECT).unwrap(), REDIRECT);
        assert_eq!(d.read(ZWRT_ROUTER).unwrap(), ROUTER);
        for target in [ZWRT_REDIRECT, ZWRT_ROUTER] {
            assert!(crate::RAM_TARGETS.contains(&target));
        }

        dns(&d, &mut s, &LanConfig::default()).unwrap();
        assert!(!d.take().iter().any(|cmd| cmd.starts_with("mount ")));
        s.shutdown(&d);
        assert_eq!(
            d.take(),
            [
                "umount /etc/config/zwrt_router",
                "umount /etc/config/zwrt_redirect"
            ]
        );
    }

    #[test]
    fn stock_dnsmasq_waits_for_both_mounts() {
        let d = stock_device();
        d.put(
            "fail:mount --bind /tmp/mu5250/zwrt_router /etc/config/zwrt_router",
            "",
        );
        let mut s = Services::default();
        assert!(dns(&d, &mut s, &LanConfig::default()).is_err());
        assert!(!s.running("dnsmasq"));
        d.take();
        s.shutdown(&d);
        assert_eq!(d.take(), ["umount /etc/config/zwrt_redirect"]);
    }

    #[test]
    fn proxy_dns_uses_only_mihomo_and_never_caches_fake_addresses() {
        let c = LanConfig::default();
        assert_eq!(dnsmasq_with_proxy(&c, false).unwrap(), dnsmasq(&c).unwrap());
        let conf = dnsmasq_with_proxy(&c, true).unwrap();
        assert_eq!(
            conf.lines()
                .filter(|line| line.starts_with("server="))
                .collect::<Vec<_>>(),
            ["server=127.0.0.1#1053"]
        );
        for line in [
            "no-resolv",
            "cache-size=0",
            "dhcp-option=6,192.168.0.1",
            "dhcp-option=option6:dns-server,[::]",
        ] {
            assert!(conf.lines().any(|item| item == line));
        }
        for removed in [
            "min-cache-ttl",
            "use-stale-cache",
            "all-servers",
            "2400:3200",
            "2402:4e00",
        ] {
            assert!(!conf.contains(removed));
        }
    }
    #[test]
    fn lan_templates() {
        let mut c = LanConfig::default();
        let dns = dnsmasq(&c).unwrap();
        for line in [
            "192.168.0.100,192.168.0.249",
            "cache-size=4000",
            "min-cache-ttl=120",
            "use-stale-cache=3600",
            "all-servers",
            "server=2400:3200::1",
            "server=2402:4e00::",
            "/tmp/mu5250/dnsmasq.leases",
        ] {
            assert!(dns.contains(line))
        }
        c.dhcp_enabled = false;
        let no_dhcp = dnsmasq(&c).unwrap();
        assert!(!no_dhcp.contains("dhcp-range=192.") && !no_dhcp.contains("dhcp-authoritative"));
        for conf in [dns, no_dhcp] {
            for line in [
                "enable-ra",
                "dhcp-range=::,constructor:br-lan,ra-only,64,12h",
                "dhcp-option=option6:dns-server,[::]",
            ] {
                assert!(conf.lines().any(|v| v == line));
            }
            assert!(!conf.contains("dns-server,[2400:3200::1]"));
        }
    }
    #[test]
    fn b31_ipacm_schema() {
        let xml = ipacm_xml();
        assert_eq!(xml.matches("<Iface>").count(), 20);
        assert_eq!(xml.matches("<ALG>").count(), 18);
        for line in [
            "<Name>rmnet_data0</Name><Category>WAN",
            "<Name>br-lan</Name><Category>VIRTUAL",
            "<Name>wlan2</Name>",
            "<IPv6CTEnabled>1",
            "<NatTableType>HYBRID",
            "<MaxIpv6CTEntries>4096",
            "<GREFlag><GREAutolearn>1",
            "<PolicyBasedRouting><StaticPolicyEnabled>0",
            "<IPACML2TP>",
            "<IPACMEMESH>",
            "<IPACMDUALBACKHAUL>",
            "<IPACMEoGRE>",
            "<IPACMVLANMPDN>",
            "<IPACMQOS>",
            "<IPACMPPPOE>",
            "<IPACMIPOEEthVlanWan>",
            "<MultiVlanBridgeConfig>",
            "<InterBridgeLanToLanConfig>",
            "<LAN2LANStats>",
            "<IPACMMSGFLT>",
            "<IPACMMAPE>",
            "<IPACMfilevar>65536</IPACMfilevar>",
        ] {
            assert!(xml.contains(line), "缺少 {line}")
        }
    }
}
