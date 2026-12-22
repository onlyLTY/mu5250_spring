use crate::Device;
use anyhow::{ensure, Result};
use mu5250_proto::{config::LanConfig, telemetry::TrafficTelemetry};
use mu5250_qmi::wds::Settings;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};

/// 原厂拨号会话由其他进程持有。以内核地址作用域为准，保留运营商分配的私网 IPv4。
pub fn wan_addresses(d: &dyn Device) -> (Option<Ipv4Addr>, Option<Ipv6Addr>) {
    let output = d
        .run("ip", &["addr", "show", "dev", "rmnet_data0"])
        .unwrap_or_default();
    let (mut ipv4, mut ipv6) = (None, None);
    for line in output.lines() {
        let mut fields = line.split_ascii_whitespace();
        let family = fields.next();
        let Some(addr) = fields.next().and_then(|s| s.split('/').next()) else {
            continue;
        };
        if !fields.any(|s| s == "scope") || fields.next() != Some("global") {
            continue;
        }
        match family {
            Some("inet") if ipv4.is_none() => ipv4 = addr.parse().ok(),
            Some("inet6") if ipv6.is_none() => ipv6 = addr.parse().ok(),
            _ => {}
        }
    }
    (ipv4, ipv6)
}

pub fn bridge(d: &dyn Device, lan: &LanConfig) -> Result<()> {
    // 接管启动跳过原厂网络脚本，看门狗通过 127.0.0.1 检查 HTTP 服务。
    d.run("ip", &["link", "set", "dev", "lo", "up"])?;
    let _ = d.run("ip", &["-4", "addr", "replace", "127.0.0.1/8", "dev", "lo"]);
    let _ = d.run("ip", &["-6", "addr", "replace", "::1/128", "dev", "lo"]);
    if !d.exists("/sys/class/net/br-lan") {
        d.run("ip", &["link", "add", "name", "br-lan", "type", "bridge"])?;
    }
    d.run("ip", &["link", "set", "dev", "br-lan", "up"])?;
    d.run(
        "ip",
        &[
            "-4",
            "addr",
            "replace",
            &format!("{}/{}", lan.address, lan.prefix_len),
            "dev",
            "br-lan",
        ],
    )?;
    d.set("/proc/sys/net/ipv4/ip_forward", "1")?;
    d.set("/proc/sys/net/ipv6/conf/all/forwarding", "1")?;
    Ok(())
}

pub fn delegated(addr: Ipv6Addr) -> Option<Ipv6Addr> {
    let n = u128::from(addr);
    if n >> 125 != 1 {
        return None;
    }
    let prefix = n & (u128::MAX << 64);
    Some(Ipv6Addr::from(prefix + if n == prefix + 1 { 2 } else { 1 }))
}

fn route(d: &dyn Device, family: &str, gateway: Option<String>) -> Result<()> {
    let mut args = vec![family, "route", "replace", "default"];
    if let Some(ref gw) = gateway {
        let bits = if family == "-4" { 32 } else { 128 };
        d.run(
            "ip",
            &[
                family,
                "route",
                "replace",
                &format!("{gw}/{bits}"),
                "dev",
                "rmnet_data0",
            ],
        )?;
        args.extend(["via", gw]);
    }
    args.extend(["dev", "rmnet_data0", "metric", "20"]);
    d.run("ip", &args)?;
    Ok(())
}
pub fn clear_wan(d: &dyn Device) -> bool {
    let down = d
        .run("ip", &["link", "set", "dev", "rmnet_data0", "down"])
        .is_ok()
        || !d.exists("/sys/class/net/rmnet_data0");
    flush_wan(d);
    down
}
fn flush_wan(d: &dyn Device) {
    for family in ["-4", "-6"] {
        let _ = d.run(
            "ip",
            &[
                family,
                "route",
                "flush",
                "dev",
                "rmnet_data0",
                "scope",
                "global",
            ],
        );
        let _ = d.run(
            "ip",
            &[
                family,
                "addr",
                "flush",
                "dev",
                "rmnet_data0",
                "scope",
                "global",
            ],
        );
    }
    // 保留链路本地和 ULA，仅移除先前委派的全球单播地址。
    let _ = d.run(
        "ip",
        &["-6", "addr", "flush", "dev", "br-lan", "to", "2000::/3"],
    );
}
pub fn wan(d: &dyn Device, [v4, v6]: &[Settings; 2]) -> Result<Option<Ipv6Addr>> {
    let mtu = [v4.mtu, v6.mtu].into_iter().flatten().min().unwrap_or(1400);
    ensure!((1280..=65535).contains(&mtu), "WDS MTU 无效");
    ensure!(v4.ipv4.is_some() || v6.ipv6.is_some(), "WDS 未返回地址");
    // 刷新地址时已有活动 WDS 会话，保持刚配置好的 rmnet 链路在线。
    flush_wan(d);
    d.run(
        "ip",
        &[
            "link",
            "set",
            "dev",
            "rmnet_data0",
            "mtu",
            &mtu.to_string(),
            "up",
        ],
    )?;
    if let Some(addr) = v4.ipv4 {
        let prefix = v4.mask.map(|m| u32::from(m).leading_ones()).unwrap_or(30);
        d.run(
            "ip",
            &[
                "-4",
                "addr",
                "replace",
                &format!("{addr}/{prefix}"),
                "dev",
                "rmnet_data0",
            ],
        )?;
        route(d, "-4", v4.gateway4.map(|ip| ip.to_string()))?;
    }
    if let Some((addr, _)) = v6.ipv6 {
        d.run(
            "ip",
            &[
                "-6",
                "addr",
                "replace",
                &format!("{addr}/128"),
                "dev",
                "rmnet_data0",
            ],
        )?;
        route(d, "-6", v6.gateway6.map(|(ip, _)| ip.to_string()))?;
        if let Some(lan) = delegated(addr) {
            d.run(
                "ip",
                &[
                    "-6",
                    "addr",
                    "replace",
                    &format!("{lan}/64"),
                    "dev",
                    "br-lan",
                ],
            )?;
            return Ok(Some(lan));
        }
    }
    Ok(None)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Counters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
}
impl Counters {
    pub fn read(d: &dyn Device) -> Option<Self> {
        let field = |f: &str| {
            d.read(&format!("/sys/class/net/rmnet_data0/statistics/{f}"))?
                .trim()
                .parse()
                .ok()
        };
        Some(Self {
            rx_bytes: field("rx_bytes")?,
            tx_bytes: field("tx_bytes")?,
            rx_packets: field("rx_packets")?,
            tx_packets: field("tx_packets")?,
        })
    }
}
#[derive(Default)]
pub struct Meter {
    last: Option<(Counters, Duration)>,
    totals: TrafficTelemetry,
}
impl Meter {
    pub fn update(&mut self, c: Counters, now: Duration) -> TrafficTelemetry {
        let (prev, at) = self
            .last
            .replace((c, now))
            .unwrap_or((Counters::default(), now));
        let dt = now.saturating_sub(at).as_micros();
        let delta = |n: u64, old: u64| n.checked_sub(old).unwrap_or(n);
        let rate = |n: u64, old: u64| {
            (n.saturating_sub(old) as u128 * 8_000_000)
                .checked_div(dt)
                .unwrap_or_default() as u64
        };
        self.totals.downlink_bytes += delta(c.rx_bytes, prev.rx_bytes);
        self.totals.uplink_bytes += delta(c.tx_bytes, prev.tx_bytes);
        self.totals.downlink_bps = rate(c.rx_bytes, prev.rx_bytes);
        self.totals.uplink_bps = rate(c.tx_bytes, prev.tx_bytes);
        self.totals.clone()
    }
}
#[derive(Default)]
pub struct StallDetector {
    last: Option<Counters>,
    strikes: u8,
}
impl StallDetector {
    /// 仅在一个完整窗口内有持续上行且下行停滞时调用探测器。
    pub fn check(&mut self, c: Counters, probe: impl FnOnce() -> bool) -> bool {
        let Some(last) = self.last.replace(c) else {
            return false;
        };
        if c.tx_packets.saturating_sub(last.tx_packets) < 8
            || c.rx_packets != last.rx_packets
            || probe()
        {
            self.strikes = 0;
            return false;
        }
        self.strikes += 1;
        if self.strikes >= 3 {
            *self = Self::default();
            return true;
        }
        false
    }
}
pub fn ssr(d: &dyn Device) -> bool {
    d.read("/sys/class/remoteproc/remoteproc0/state")
        .is_some_and(|s| s.trim() != "running")
        || !d.exists("/sys/class/net/rmnet_data0")
}
pub fn probe(d: &dyn Device, c: Counters, settings: &[Settings; 2]) -> bool {
    let v4 = settings[0].gateway4.map(|a| a.to_string());
    let v6 = settings[1].gateway6.map(|(a, _)| a.to_string());
    let ping = |family: &str, addr: &str| {
        d.run(
            "ping",
            &[family, "-I", "rmnet_data0", "-c", "1", "-W", "2", addr],
        )
        .is_ok()
    };
    settings[0].ipv4.is_some()
        && v4
            .as_deref()
            .into_iter()
            .chain(["223.5.5.5", "119.29.29.29"])
            .any(|a| ping("-4", a))
        || settings[1].ipv6.is_some() && ping("-6", v6.as_deref().unwrap_or("2400:3200::1"))
        || Counters::read(d).is_some_and(|p| p.rx_packets > c.rx_packets)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bridge_brings_up_loopback_before_lan_even_without_ipv6() {
        let d = crate::mock::Fake::default();
        d.put("fail:ip -6 addr replace ::1/128 dev lo", "");
        bridge(&d, &LanConfig::default()).unwrap();
        assert_eq!(
            &d.take()[..4],
            [
                "ip link set dev lo up",
                "ip -4 addr replace 127.0.0.1/8 dev lo",
                "ip -6 addr replace ::1/128 dev lo",
                "ip link add name br-lan type bridge",
            ]
        );
        d.put("fail:ip link set dev lo up", "");
        assert!(bridge(&d, &LanConfig::default()).is_err());
        assert_eq!(d.take(), ["ip link set dev lo up"]);
    }

    #[test]
    fn stock_wan_reads_only_global_addresses() {
        let d = crate::mock::Fake::default();
        let cmd = "ip addr show dev rmnet_data0";
        d.put(
            cmd,
            "42: rmnet_data0@rmnet_ipa0: <UP> mtu 1500\n\
                    inet 169.254.1.3/16 scope link rmnet_data0\n\
                    inet 100.64.2.5/30 brd 100.64.2.7 scope global rmnet_data0\n\
                    inet6 fe80::1/64 scope link\n\
                    inet6 2408:1234::1/64 scope global dynamic\n",
        );
        assert_eq!(
            wan_addresses(&d),
            (
                Some(Ipv4Addr::new(100, 64, 2, 5)),
                Some("2408:1234::1".parse().unwrap())
            )
        );
        assert_eq!(d.take(), [cmd]);
        d.put(
            cmd,
            "inet6 fe80::1/64 scope link\ninet x/32 scope global\ninet 127.0.0.1/8 scope host",
        );
        assert_eq!(wan_addresses(&d), (None, None));
        d.put("fail:ip", "");
        assert_eq!(wan_addresses(&d), (None, None));
    }

    #[test]
    fn wan_shutdown_disables_link_and_clears_both_families() {
        let d = crate::mock::Fake::default();
        assert!(clear_wan(&d));
        let log = d.take();
        assert_eq!(log[0], "ip link set dev rmnet_data0 down");
        for family in ["-4", "-6"] {
            assert!(log.contains(&format!(
                "ip {family} addr flush dev rmnet_data0 scope global"
            )));
        }
        d.put("/sys/class/net/rmnet_data0", "");
        d.put("fail:ip", "");
        assert!(!clear_wan(&d));
    }
    #[test]
    fn passive_stall() {
        let mut st = StallDetector::default();
        let c = |tx_packets, rx_packets| Counters {
            tx_packets,
            rx_packets,
            ..Default::default()
        };
        for sample in [c(0, 0), c(7, 0), c(15, 1)] {
            assert!(!st.check(sample, || panic!("unexpected probe")))
        }
        assert!(!st.check(c(23, 1), || false));
        assert!(!st.check(c(31, 1), || true));
        for i in 1..=3 {
            assert_eq!(st.check(c(31 + 8 * i, 1), || false), i == 3)
        }
        assert!(!st.check(c(99, 1), || panic!()));
    }
    #[test]
    fn rates_survive_ssr() {
        let mut meter = Meter::default();
        let mut step = |rx_bytes, s| {
            meter.update(
                Counters {
                    rx_bytes,
                    ..Default::default()
                },
                Duration::from_secs(s),
            )
        };
        assert_eq!(step(40, 2).downlink_bps, 0);
        assert_eq!(step(140, 4).downlink_bps, 400);
        let reset = step(8, 5);
        assert_eq!((reset.downlink_bps, reset.downlink_bytes), (0, 148));
    }
    #[test]
    fn split_prefix_and_routes() {
        let d = crate::mock::Fake::default();
        let v4 = Settings {
            ipv4: Some("10.0.0.2".parse().unwrap()),
            gateway4: Some("10.0.0.1".parse().unwrap()),
            ..Default::default()
        };
        let v6 = Settings {
            ipv6: Some(("240e:1::abba".parse().unwrap(), 64)),
            ..Default::default()
        };
        wan(&d, &[v4, v6]).unwrap();
        let log = d.take().join("\n");
        for text in [
            "default via 10.0.0.1",
            "240e:1::abba/128 dev rmnet_data0",
            "240e:1::1/64 dev br-lan",
        ] {
            assert!(log.contains(text))
        }
    }
}
