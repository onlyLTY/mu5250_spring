use crate::{Device, Services};
use anyhow::{ensure, Result};
use mu5250_proto::config::LanConfig;
use std::{fmt::Write, net::Ipv4Addr};

const DNS: &str = "/tmp/mu5250/dnsmasq.conf";
const RA: &str = "/tmp/mu5250/odhcpd.conf";
const XML: &str = "/tmp/mu5250/IPACM_cfg.xml";
const SHIM: &str = "/data/mu5250_spring/lib/libmu5250_ipacm_shim.so";

pub fn dnsmasq(c: &LanConfig) -> Result<String> {
    let mut conf=String::from("interface=br-lan\nbind-dynamic\nno-resolv\ndomain-needed\nbogus-priv\ncache-size=4000\nall-servers\nmin-cache-ttl=120\nuse-stale-cache=3600\nserver=223.5.5.5\nserver=223.6.6.6\nserver=119.29.29.29\nserver=2400:3200::1\nserver=2400:3200:baba::1\nserver=2402:4e00::\ndhcp-leasefile=/tmp/mu5250/dnsmasq.leases\npid-file=/tmp/mu5250/dnsmasq.pid\n");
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
    Ok(conf)
}
pub fn odhcpd() -> &'static str {
    // odhcpd 从 br-lan 的内核地址选取当前 /64。前缀轮换后重新启动，避免缓存旧 RA。
    "config odhcpd 'odhcpd'
 option maindhcp '0'
 option leasefile '/tmp/mu5250/odhcpd.leases'
config dhcp 'lan'
 option interface 'lan'
 option ifname 'br-lan'
 option ignore '0'
 option dhcpv4 'disabled'
 option dhcpv6 'disabled'
 option ra 'server'
 option ra_slaac '1'
 option ra_default '1'
 option ra_mininterval '10'
 option ra_maxinterval '30'
 option ra_lifetime '180'
 list dns '2400:3200::1'
 list dns '2402:4e00::'
"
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
    for (prefix, count, category) in [
        ("rmnet_data", 9, "WAN"),
        ("rmnet_eth", 1, "WAN"),
        ("wlan", 5, "UNKNOWN"),
        ("mld", 4, "UNKNOWN"),
    ] {
        for i in 0..count {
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
    text.push_str(
        "<Iface><Name>br-lan</Name><Category>VIRTUAL</Category></Iface>
</IPACMIface><IPACMALG>\n",
    );
    for (proto, port, name) in [
        ("UDP", 53, "DNS"),
        ("TCP", 53, "DNS"),
        ("UDP", 67, "DHCP"),
        ("TCP", 21, "FTP"),
        ("TCP", 554, "RTSP"),
        ("TCP", 5060, "SIP"),
        ("UDP", 5060, "SIP"),
        ("UDP", 4500, "IPSEC"),
    ] {
        let _=writeln!(text,"<ALG><Protocol>{proto}</Protocol><Port>{port}</Port><Description>{name}</Description></ALG>");
    }
    text.push_str("</IPACMALG>
<IPACMNAT><MaxNatEntries>4096</MaxNatEntries><NatTableType>HYBRID</NatTableType></IPACMNAT>
<IPACMIPV6CT><IPv6CTEnabled>1</IPv6CTEnabled><CTTableType>HYBRID</CTTableType><MaxIpv6CTEntries>4096</MaxIpv6CTEntries></IPACMIPV6CT>
<IPACMIPV6NAT><IPV6NATEnabled>0</IPV6NATEnabled></IPACMIPV6NAT>
<IPACMMPDN><IPACMMPDNEnabled>1</IPACMMPDNEnabled></IPACMMPDN>
<IPACMLog><IPACMfilevar>2097152</IPACMfilevar></IPACMLog>
</IPACM></system>\n");
    text
}
pub fn dns(d: &dyn Device, s: &mut Services, lan: &LanConfig) -> Result<()> {
    d.save(DNS, dnsmasq(lan)?.as_bytes())?;
    s.start(d, "dnsmasq", "/usr/sbin/dnsmasq", &["-k", "-C", DNS], &[])
}
pub fn ra(d: &dyn Device, s: &mut Services) -> Result<()> {
    // B31 的 odhcpd 默认读取 UCI dhcp 包，保留原件，用 RAM 文件临时覆盖。
    if !s.mounted(d, "/etc/config/dhcp") {
        d.save(RA, odhcpd().as_bytes())?;
        s.bind(d, RA, "/etc/config/dhcp")?;
    }
    s.start(d, "odhcpd", "/usr/sbin/odhcpd", &[], &[])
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
    s.start(d, "ipacm", "/usr/bin/ipacm", &[], &[("LD_PRELOAD", SHIM)])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_environment_and_reverse_unmount() {
        let d = crate::mock::Fake::default();
        d.put(SHIM, "shim");
        d.put("/proc/sys/net/netfilter/nf_conntrack_pkt_threshold", "0");
        let mut s = Services::default();
        dns(&d, &mut s, &LanConfig::default()).unwrap();
        ra(&d, &mut s).unwrap();
        ipacm(&d, &mut s).unwrap();
        assert!(s.running("ipacm") && s.running("dnsmasq") && s.running("odhcpd"));
        let log = d.take();
        assert_eq!(log.iter().filter(|v| v.contains("LD_PRELOAD")).count(), 1);
        let last = log.last().unwrap();
        assert!(last.contains(SHIM) && last.contains("/usr/bin/ipacm"));
        assert!(log.contains(&"nf_conntrack_pkt_threshold=5".to_string()));
        s.shutdown(&d);
        assert_eq!(
            d.take(),
            [
                "umount /etc/data/ipa/IPACM_cfg.xml",
                "umount /etc/config/dhcp"
            ]
        );
        assert!(!s.running("ipacm"));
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
            "server=2402:4e00::",
            "/tmp/mu5250/dnsmasq.leases",
        ] {
            assert!(dns.contains(line))
        }
        c.dhcp_enabled = false;
        assert!(!dnsmasq(&c).unwrap().contains("dhcp-range="));
        assert!(odhcpd().contains("ra_slaac '1'"));
        let xml = ipacm_xml();
        for line in [
            "<Name>rmnet_data0</Name><Category>WAN",
            "<Name>br-lan</Name><Category>VIRTUAL",
            "<Name>wlan2</Name>",
            "<IPv6CTEnabled>1",
            "<NatTableType>HYBRID",
            "<MaxIpv6CTEntries>4096",
        ] {
            assert!(xml.contains(line))
        }
    }
}
