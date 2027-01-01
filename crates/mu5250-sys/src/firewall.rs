//! 在同一 nft 批次中替换 inet 基础防火墙与 ip、ip6 透明代理表。
use crate::Device;
use anyhow::{ensure, Result};
use mu5250_proto::config::{ProxyConfig, ProxyEngine, ProxyMode};
use std::{fmt::Write, net::IpAddr};

const FILE: &str = "/tmp/mu5250/mu5250.nft";
const WAN_MTU: &str = "/sys/class/net/rmnet_data0/mtu";
const DEFAULT_MTU: u16 = 1400;
const TABLE_FAMILIES: [&str; 3] = ["inet", "ip", "ip6"];
pub const CN4: &str = "/data/mu5250_spring/proxy/chnroute.txt";
pub const CN6: &str = "/data/mu5250_spring/proxy/chnroute6.txt";

fn cidrs(text: &str, v6: bool) -> Result<String> {
    let mut result = vec![];
    for line in text.lines() {
        let s = line.split('#').next().unwrap_or_default().trim();
        if s.is_empty() {
            continue;
        }
        let (ip, len) = s
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("路由表缺少前缀长度"))?;
        let ip: IpAddr = ip.parse()?;
        let len: u8 = len.parse()?;
        ensure!(
            ip.is_ipv6() == v6 && len > 0 && len <= if v6 { 128 } else { 32 },
            "路由表地址族或前缀错误"
        );
        result.push(format!("{ip}/{len}"));
    }
    Ok(result.join(", "))
}

pub fn active(c: &ProxyConfig) -> bool {
    c.enabled && c.mode != ProxyMode::Direct
}

fn wan_mtu(d: &dyn Device) -> u16 {
    match d.number(WAN_MTU) {
        Some(mtu @ 1280..=1500) => mtu as u16,
        _ => DEFAULT_MTU,
    }
}

pub fn rules(c: &ProxyConfig, china4: &str, china6: &str) -> Result<String> {
    rules_with_mtu(c, china4, china6, DEFAULT_MTU)
}

pub fn rules_with_mtu(c: &ProxyConfig, china4: &str, china6: &str, wan_mtu: u16) -> Result<String> {
    let mut text = String::new();
    for family in TABLE_FAMILIES {
        writeln!(text, "add table {family} mu5250")?;
        writeln!(text, "delete table {family} mu5250")?;
    }
    text.push_str(
        r#"table inet mu5250 {
 chain input {
  type filter hook input priority filter; policy drop;
  iifname { "lo", "br-lan" } accept
  ct state established,related accept
  meta l4proto ipv6-icmp accept
  ip protocol icmp icmp type { destination-unreachable, time-exceeded, parameter-problem } accept
 }
 chain forward {
  type filter hook forward priority filter; policy drop;
  ct state invalid drop
  ct state established,related accept
  iifname "br-lan" oifname { "rmnet_data0", "rmnet_eth0" } accept
 }
 chain nat4 {
  type nat hook postrouting priority srcnat; policy accept;
  meta nfproto ipv4 oifname { "rmnet_data0", "rmnet_eth0" } masquerade
 }
"#,
    );
    let wan = r#"{ "rmnet_data0", "rmnet_eth0" }"#;
    let syn = "tcp flags & (fin | syn | rst) == syn";
    let mss4 = wan_mtu.saturating_sub(40).clamp(536, 1460);
    let mss6 = wan_mtu.saturating_sub(60).clamp(1220, 1440);
    for hook in ["forward", "postrouting"] {
        writeln!(text," chain mss_{hook} {{\n  type filter hook {hook} priority mangle + 1; policy accept;\n  oifname {wan} {syn} tcp option maxseg size set rt mtu")?;
        if hook == "forward" {
            for (family, mss) in [("ipv4", mss4), ("ipv6", mss6)] {
                writeln!(text,"  iifname {wan} meta nfproto {family} {syn} tcp option maxseg size {}-65535 tcp option maxseg size set {mss}",mss+1)?;
            }
        }
        text.push_str(" }\n");
    }
    text.push_str("}\n");
    if !active(c) {
        return Ok(text);
    }

    // 原厂内核仅在 ip 和 ip6 表支持 fib，按地址族排除本机动态地址。
    let local4 = "ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 } return";
    let local6 = "ip6 daddr { ::/128, ::1/128, fc00::/7, fe80::/10, ff00::/8 } return";
    for (family, ty, raw, local, fake_ip) in [
        ("ip", "ipv4_addr", china4, local4, "198.18.0.0/16"),
        ("ip6", "ipv6_addr", china6, local6, "2001:2::/48"),
    ] {
        writeln!(text, "table {family} mu5250 {{")?;
        let mut skip = String::new();
        if c.mode == ProxyMode::Rule {
            let entries = cidrs(raw, family == "ip6")?;
            let set = format!("china_{family}_route");
            writeln!(text, " set {set} {{ type {ty}; flags interval; auto-merge;")?;
            if !entries.is_empty() {
                writeln!(text, "  elements = {{ {entries} }}")?;
            }
            text.push_str(" }\n");
            writeln!(skip, "  {family} daddr @{set} return")?;
        }
        // 双栈直连保留 conntrack，供 IPA v5 双向卸载。代理流量双向跳过跟踪，DNS 保留 NAT 重定向。
        writeln!(
            text,
            r#" chain raw_prerouting {{
  type filter hook prerouting priority -300; policy accept;
  iifname != "br-lan" return
  fib daddr type local return
  {local}
  meta l4proto {{ tcp, udp }} th dport 53 return
  meta l4proto {{ tcp, udp }} socket transparent 1 notrack accept
  {family} daddr {fake_ip} meta l4proto {{ tcp, udp }} notrack accept
{skip}  meta l4proto {{ tcp, udp }} notrack
 }}
 chain raw_output {{
  type filter hook output priority -300; policy accept;
  oifname "br-lan" meta l4proto {{ tcp, udp }} socket transparent 1 notrack
 }}"#
        )?;
        writeln!(
            text,
            r#" chain mangle_prerouting {{
  type filter hook prerouting priority mangle; policy accept;
  iifname != "br-lan" return
  fib daddr type local return
  {local}
  ct direction reply return
  meta l4proto {{ tcp, udp }} th dport 53 return
  meta l4proto {{ tcp, udp }} socket transparent 1 meta mark set 0x162 accept"#
        )?;
        if c.mode == ProxyMode::Rule && c.engine == ProxyEngine::Mihomo {
            for proto in ["tcp", "udp"] {
                writeln!(text, "  {family} daddr {fake_ip} meta l4proto {proto} tproxy to :7895 meta mark set 0x162 accept")?;
            }
        }
        text.push_str(&skip);
        for proto in ["tcp", "udp"] {
            writeln!(
                text,
                "  meta l4proto {proto} tproxy to :7895 meta mark set 0x162 accept"
            )?;
        }
        text.push_str(" }\n");
        if c.engine == ProxyEngine::Mihomo {
            writeln!(
                text,
                r#" chain nat_prerouting {{
  type nat hook prerouting priority dstnat; policy accept;
  iifname != "br-lan" return
  fib daddr type local return
  meta l4proto {{ tcp, udp }} th dport 53 redirect to :53
 }}"#
            )?;
        }
        text.push_str("}\n");
    }
    Ok(text)
}

pub fn clear_tables(d: &dyn Device) {
    for family in TABLE_FAMILIES {
        let _ = d.run("nft", &["delete", "table", family, "mu5250"]);
    }
}

fn unroute(d: &dyn Device) {
    for family in ["-4", "-6"] {
        let _ = d.run(
            "ip",
            &[family, "rule", "del", "fwmark", "0x162", "table", "354"],
        );
        let _ = d.run(
            "ip",
            &[
                family, "route", "del", "local", "default", "dev", "lo", "table", "354",
            ],
        );
    }
}
fn route(d: &dyn Device) -> Result<()> {
    for family in ["-4", "-6"] {
        d.run(
            "ip",
            &[
                family, "route", "replace", "local", "default", "dev", "lo", "table", "354",
            ],
        )?;
        let existing = d.run("ip", &[family, "rule", "list"])?;
        if !existing
            .lines()
            .any(|s| s.contains("fwmark 0x162") && s.contains("lookup 354"))
        {
            d.run(
                "ip",
                &[family, "rule", "add", "fwmark", "0x162", "table", "354"],
            )?;
        }
    }
    Ok(())
}
#[derive(Default)]
pub struct Firewall {
    routed: bool,
    wan_mtu: Option<u16>,
}
impl Firewall {
    pub fn apply(&mut self, d: &dyn Device, c: &ProxyConfig) -> Result<()> {
        let routes = |p: &str| {
            if active(c) && c.mode == ProxyMode::Rule {
                d.read(p).unwrap_or_default()
            } else {
                String::new()
            }
        };
        let mtu = wan_mtu(d);
        let text = rules_with_mtu(c, &routes(CN4), &routes(CN6), mtu)?;
        d.save(FILE, text.as_bytes())?;
        let enable = active(c);
        let result = (|| -> Result<()> {
            if enable {
                route(d)?
            }
            d.run("nft", &["-f", FILE])?;
            Ok(())
        })();
        if result.is_err() {
            if enable && !self.routed {
                unroute(d)
            }
            return result;
        }
        if !enable && self.routed {
            unroute(d)
        }
        self.routed = enable;
        self.wan_mtu = Some(mtu);
        Ok(())
    }
    pub fn sync_wan_mtu(&mut self, d: &dyn Device, c: &ProxyConfig) -> Result<()> {
        if self.wan_mtu != Some(wan_mtu(d)) {
            self.apply(d, c)?;
        }
        Ok(())
    }
    pub fn clear(&mut self, d: &dyn Device) {
        if self.routed {
            unroute(d)
        }
        self.routed = false;
        self.wan_mtu = None;
        clear_tables(d);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_mss_tracks_valid_wan_mtu_and_defaults_to_1400() {
        let d = crate::mock::Fake::default();
        let mut f = Firewall::default();
        let c = ProxyConfig::default();
        let default_rules = rules(&c, "", "").unwrap();
        for raw in [
            None,
            Some("invalid"),
            Some("1279"),
            Some("1501"),
            Some("1400"),
        ] {
            if let Some(value) = raw {
                d.put(WAN_MTU, value);
            }
            f.apply(&d, &c).unwrap();
            assert_eq!(d.read(FILE).unwrap(), default_rules, "{raw:?}");
        }

        for (mtu, mss4, mss6) in [
            ("1400", 1360, 1340),
            ("1500\n", 1460, 1440),
            ("1280", 1240, 1220),
        ] {
            d.put(WAN_MTU, mtu);
            f.apply(&d, &c).unwrap();
            let text = d.read(FILE).unwrap();
            for (family, mss) in [("ipv4", mss4), ("ipv6", mss6)] {
                assert!(text.lines().any(|line| {
                    line.contains(&format!("meta nfproto {family}"))
                        && line.ends_with(&format!(
                            "{}-65535 tcp option maxseg size set {mss}",
                            mss + 1
                        ))
                }));
            }
        }
    }

    #[test]
    fn sync_wan_mtu_reloads_only_on_change_and_retries_failed_batches() {
        let d = crate::mock::Fake::default();
        let mut f = Firewall::default();
        let c = ProxyConfig::default();
        let nft = format!("nft -f {FILE}");
        f.apply(&d, &c).unwrap();
        d.take();
        d.put(WAN_MTU, "1400");
        f.sync_wan_mtu(&d, &c).unwrap();
        assert!(d.take().is_empty());

        d.put(WAN_MTU, "1500");
        d.put("fail:nft", "");
        assert!(f.sync_wan_mtu(&d, &c).is_err());
        d.take();
        d.remove("fail:nft");
        f.sync_wan_mtu(&d, &c).unwrap();
        assert_eq!(d.take(), [nft]);
        assert_eq!(
            d.read(FILE).unwrap(),
            rules_with_mtu(&c, "", "", 1500).unwrap()
        );
        f.sync_wan_mtu(&d, &c).unwrap();
        assert!(d.take().is_empty());
    }

    #[test]
    fn route_order_and_failed_batch_rollback() {
        let d = crate::mock::Fake::default();
        let mut f = Firewall::default();
        let c = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Global,
            ..Default::default()
        };
        f.apply(&d, &c).unwrap();
        let setup = d.take();
        assert_eq!(setup.last().unwrap(), "nft -f /tmp/mu5250/mu5250.nft");
        for family in ["-4", "-6"] {
            assert!(setup.contains(&format!("ip {family} rule add fwmark 0x162 table 354")));
            assert!(setup.contains(&format!(
                "ip {family} route replace local default dev lo table 354"
            )));
        }
        f.apply(&d, &ProxyConfig::default()).unwrap();
        let stopped = d.take();
        assert_eq!(stopped[0], "nft -f /tmp/mu5250/mu5250.nft");
        assert!(stopped[1].contains("rule del"));
        d.put("fail:nft", "");
        assert!(f.apply(&d, &c).is_err());
        let rollback = d.take();
        assert!(rollback.last().unwrap().contains("route del local default"));
        assert!(!f.routed);
    }
    #[test]
    fn clear_removes_all_tables() {
        let d = crate::mock::Fake::default();
        Firewall::default().clear(&d);
        assert_eq!(
            d.take(),
            [
                "nft delete table inet mu5250",
                "nft delete table ip mu5250",
                "nft delete table ip6 mu5250",
            ]
        );
    }
    #[test]
    fn atomic_and_mode_scoped() {
        let reset = "add table inet mu5250\ndelete table inet mu5250\n\
                     add table ip mu5250\ndelete table ip mu5250\n\
                     add table ip6 mu5250\ndelete table ip6 mu5250\n";
        for engine in [ProxyEngine::Mihomo, ProxyEngine::SingBox] {
            for mode in [ProxyMode::Rule, ProxyMode::Global, ProxyMode::Direct] {
                for enabled in [true, false] {
                    let c = ProxyConfig {
                        enabled,
                        engine,
                        mode,
                        ..Default::default()
                    };
                    let r = rules(&c, "223.5.5.0/24", "2400:3200::/32").unwrap();
                    assert!(!r.contains("flush ruleset"));
                    let mut tables = r.strip_prefix(reset).unwrap().split_terminator("\n}\n");
                    let inet = tables.next().unwrap();
                    assert!(inet.starts_with("table inet mu5250 {"));
                    assert!(!inet.contains("fib"));
                    assert!(!inet.contains("tproxy"));
                    assert!(inet.contains("masquerade"));
                    assert_eq!(inet.matches("maxseg size set rt mtu").count(), 2);
                    assert!(inet.contains("1361-65535 tcp option maxseg size set 1360"));
                    assert!(inet.contains("1341-65535 tcp option maxseg size set 1340"));
                    if !active(&c) {
                        assert!(tables.next().is_none());
                        assert!(!r.contains("table ip mu5250 {"));
                        assert!(!r.contains("table ip6 mu5250 {"));
                        assert!(!r.contains("tproxy"));
                        assert!(!r.contains("notrack"));
                        assert!(!r.contains("nat_prerouting"));
                        assert!(!r.contains("redirect to :53"));
                        continue;
                    }

                    let ip = tables.next().unwrap();
                    let ip6 = tables.next().unwrap();
                    assert!(tables.next().is_none());
                    assert!(ip.starts_with("table ip mu5250 {"));
                    assert!(ip6.starts_with("table ip6 mu5250 {"));
                    assert!(!ip.contains("ip6 daddr"));
                    assert!(!ip6.contains("ip daddr"));
                    let dns_redirect = engine == ProxyEngine::Mihomo;
                    for (table, family, cidr, fake_ip, chains) in [
                        (ip, "ip", "223.5.5.0/24", "198.18.0.0/16", 2),
                        (ip6, "ip6", "2400:3200::/32", "2001:2::/48", 2),
                    ] {
                        let guard = "iifname != \"br-lan\" return\n  fib daddr type local return";
                        let guard_count = chains + usize::from(dns_redirect);
                        assert_eq!(table.matches(guard).count(), guard_count);
                        assert_eq!(
                            table.matches("fib daddr type local return").count(),
                            guard_count
                        );
                        assert_eq!(table.matches("priority -300").count(), 2);
                        let (_, rest) = table.split_once("chain raw_prerouting {").unwrap();
                        let (raw, rest) = rest.split_once("chain raw_output {").unwrap();
                        let (output, rest) = rest.split_once("chain mangle_prerouting {").unwrap();
                        let dns = "meta l4proto { tcp, udp } th dport 53 return";
                        assert!(raw.find(dns).unwrap() < raw.find("notrack").unwrap());
                        assert!(raw.contains("socket transparent 1 notrack accept"));
                        assert!(output.contains("socket transparent 1 notrack"));
                        let fake = format!(
                            "{family} daddr {fake_ip} meta l4proto {{ tcp, udp }} notrack accept"
                        );
                        let fake_pos = raw.find(&fake).unwrap();
                        let fallback = raw.find("\n  meta l4proto { tcp, udp } notrack").unwrap();
                        assert!(fake_pos < fallback);
                        let (mangle, _) = rest.split_once("\n }").unwrap();
                        assert!(mangle.contains("socket transparent 1 meta mark set 0x162 accept"));
                        assert_eq!(table.contains("chain nat_prerouting"), dns_redirect);
                        assert_eq!(
                            table.contains(
                                "type nat hook prerouting priority dstnat; policy accept;"
                            ),
                            dns_redirect
                        );
                        assert_eq!(
                            table.contains("meta l4proto { tcp, udp } th dport 53 redirect to :53"),
                            dns_redirect
                        );
                        assert_eq!(table.contains("redirect to :53"), dns_redirect);
                        let rule = mode == ProxyMode::Rule;
                        assert_eq!(table.contains(&format!("set china_{family}_route")), rule);
                        assert_eq!(table.contains(cidr), rule);
                        let skip = format!("{family} daddr @china_{family}_route return");
                        assert_eq!(table.matches(&skip).count(), if rule { chains } else { 0 });
                        if rule {
                            let lookup = raw.find(&skip).unwrap();
                            assert!(fake_pos < lookup && lookup < fallback);
                        }
                        let shortcut = rule && engine == ProxyEngine::Mihomo;
                        for proto in ["tcp", "udp"] {
                            let target = format!(
                                "meta l4proto {proto} tproxy to :7895 meta mark set 0x162 accept"
                            );
                            let fast = format!("{family} daddr {fake_ip} {target}");
                            assert_eq!(table.matches(&fast).count(), usize::from(shortcut));
                            let fallback = mangle.find(&format!("\n  {target}")).unwrap();
                            if rule {
                                let lookup = mangle.find(&skip).unwrap();
                                assert!(lookup < fallback);
                                if shortcut {
                                    assert!(mangle.find(&fast).unwrap() < lookup);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(cidrs("1.2.3.4/24; drop", false).is_err());
    }
}
