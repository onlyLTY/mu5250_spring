//! 独立 inet 表，每次切换通过一个 nft 批次替换，不清空其他服务的表。
use crate::Device;
use anyhow::{ensure, Result};
use mu5250_proto::config::{ProxyConfig, ProxyMode};
use std::{fmt::Write, net::IpAddr};

const FILE: &str = "/tmp/mu5250/mu5250.nft";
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
pub fn rules(c: &ProxyConfig, china4: &str, china6: &str) -> Result<String> {
    let mut text = String::from(
        r#"add table inet mu5250
delete table inet mu5250
table inet mu5250 {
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
    for hook in ["forward", "postrouting"] {
        writeln!(text," chain mss_{hook} {{\n  type filter hook {hook} priority mangle + 1; policy accept;\n  oifname {wan} {syn} tcp option maxseg size set rt mtu")?;
        if hook == "forward" {
            for (family, mss) in [("ipv4", 1360), ("ipv6", 1340)] {
                writeln!(text,"  iifname {wan} meta nfproto {family} {syn} tcp option maxseg size {}-65535 tcp option maxseg size set {mss}",mss+1)?;
            }
        }
        text.push_str(" }\n");
    }
    if active(c) {
        let mut skip4 = String::new();
        let mut skip6 = String::new();
        if c.mode == ProxyMode::Rule {
            for (family, raw, skip) in [("ip", china4, &mut skip4), ("ip6", china6, &mut skip6)] {
                let entries = cidrs(raw, family == "ip6")?;
                let ty = if family == "ip" {
                    "ipv4_addr"
                } else {
                    "ipv6_addr"
                };
                let set = format!("china_{family}_route");
                writeln!(text, " set {set} {{ type {ty}; flags interval; auto-merge;")?;
                if !entries.is_empty() {
                    writeln!(text, "  elements = {{ {entries} }}")?;
                }
                text.push_str(" }\n");
                writeln!(skip, "  {family} daddr @{set} return")?;
            }
        }
        let skip6_local = "ip6 daddr { ::/128, ::1/128, fc00::/7, fe80::/10, ff00::/8 } return";
        writeln!(
            text,
            r#" chain raw_prerouting {{
  type filter hook prerouting priority -300; policy accept;
  iifname != "br-lan" return
  meta nfproto != ipv6 return
  fib daddr type local return
  {skip6_local}
  meta l4proto {{ tcp, udp }} th dport 53 return
  meta l4proto {{ tcp, udp }} socket transparent 1 notrack accept
  ip6 daddr 2001:2::/48 meta l4proto {{ tcp, udp }} notrack accept
{skip6}  meta l4proto {{ tcp, udp }} notrack
 }}
 chain raw_output {{
  type filter hook output priority -300; policy accept;
  oifname "br-lan" meta nfproto ipv6 meta l4proto {{ tcp, udp }} socket transparent 1 notrack
 }}
 chain mangle_prerouting {{
  type filter hook prerouting priority mangle; policy accept;
  iifname != "br-lan" return
  fib daddr type local return
  ip daddr {{ 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }} return
  {skip6_local}
  ct direction reply return
  meta l4proto {{ tcp, udp }} th dport 53 return
  meta l4proto {{ tcp, udp }} socket transparent 1 meta mark set 0x162 accept
{skip4}{skip6}  meta l4proto tcp tproxy to :7895 meta mark set 0x162 accept
  meta l4proto udp tproxy to :7895 meta mark set 0x162 accept
 }}"#
        )?;
    }
    text.push_str("}\n");
    Ok(text)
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
        let text = rules(c, &routes(CN4), &routes(CN6))?;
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
        Ok(())
    }
    pub fn clear(&mut self, d: &dyn Device) {
        let _ = d.run("nft", &["delete", "table", "inet", "mu5250"]);
        if self.routed {
            unroute(d)
        }
        self.routed = false;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
    fn atomic_and_mode_scoped() {
        for mode in [ProxyMode::Rule, ProxyMode::Global, ProxyMode::Direct] {
            for enabled in [true, false] {
                let c = ProxyConfig {
                    enabled,
                    mode,
                    ..Default::default()
                };
                let r = rules(&c, "223.5.5.0/24", "2400:3200::/32").unwrap();
                assert!(r.starts_with(
                    "add table inet mu5250\ndelete table inet mu5250\ntable inet mu5250 {"
                ));
                assert!(!r.contains("flush ruleset"));
                assert!(r.contains("masquerade"));
                assert_eq!(r.matches("maxseg size set rt mtu").count(), 2);
                assert!(r.contains("1361-65535 tcp option maxseg size set 1360"));
                assert!(r.contains("1341-65535 tcp option maxseg size set 1340"));
                for fragment in [
                    "socket transparent 1",
                    "tproxy to :7895",
                    "priority -300",
                    "notrack",
                    "0x162",
                    "iifname != \"br-lan\" return",
                ] {
                    assert_eq!(r.contains(fragment), active(&c))
                }
                assert_eq!(
                    r.contains("@china_ip6_route"),
                    enabled && mode == ProxyMode::Rule
                );
            }
        }
        assert!(cidrs("1.2.3.4/24; drop", false).is_err());
    }
}
