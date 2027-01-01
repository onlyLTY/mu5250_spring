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

pub(crate) fn tune_queues(d: &dyn Device, iface: &str, rps_cpus: &str, replace_qdisc: bool) {
    let path = format!("/sys/class/net/{iface}");
    if !d.exists(&path) {
        return;
    }
    if replace_qdisc {
        let _ = d.run(
            "tc",
            &["qdisc", "replace", "dev", iface, "root", "fq_codel"],
        );
    }
    let mut queues = d.list(&format!("{path}/queues"));
    queues.sort_unstable();
    for q in queues.iter().filter(|q| q.starts_with("rx-")) {
        let _ = d.set(&format!("{path}/queues/{q}/rps_cpus"), rps_cpus);
    }
}

/// 缩短切站时的重试和保活周期，关闭后恢复设备 5.15 内核的常规参数。
pub fn set_high_speed_rail(d: &dyn Device, enabled: bool) {
    for (name, rail, normal) in [
        ("tcp_early_retrans", "3", "3"),
        ("tcp_recovery", "1", "1"),
        ("tcp_thin_linear_timeouts", "1", "0"),
        ("tcp_mtu_probing", "1", "1"),
        ("tcp_frto", "2", "2"),
        ("tcp_retries2", "8", "15"),
        ("tcp_syn_retries", "4", "6"),
        ("tcp_keepalive_time", "45", "120"),
        ("tcp_keepalive_intvl", "10", "75"),
        ("tcp_keepalive_probes", "3", "9"),
    ] {
        let _ = d.set(
            &format!("/proc/sys/net/ipv4/{name}"),
            if enabled { rail } else { normal },
        );
    }
}

/// 每次网络接口就绪后重新应用，内核缺少某项支持时继续设置其余项。
pub fn tune(d: &dyn Device) {
    let _ = d.set("/proc/sys/net/core/rmem_max", "8388608");
    let _ = d.set("/proc/sys/net/core/wmem_max", "8388608");
    let _ = d.set("/proc/sys/net/ipv4/tcp_rmem", "4096 131072 8388608");
    let _ = d.set("/proc/sys/net/ipv4/tcp_wmem", "4096 65536 8388608");
    let _ = d.set("/proc/sys/net/ipv4/tcp_fastopen", "3");
    let _ = d.set("/proc/sys/net/ipv4/tcp_slow_start_after_idle", "0");
    let _ = d.set("/proc/sys/net/ipv4/tcp_mtu_probing", "1");
    let _ = d.set("/proc/sys/net/ipv4/tcp_notsent_lowat", "131072");
    let _ = d.set("/proc/sys/net/ipv4/tcp_max_syn_backlog", "1024");
    let _ = d.set("/proc/sys/net/core/netdev_max_backlog", "4096");
    let _ = d.set("/proc/sys/net/core/netdev_budget", "600");
    let _ = d.set("/proc/sys/net/core/netdev_budget_usecs", "16000");
    let _ = d.set("/proc/sys/net/core/default_qdisc", "fq_codel");
    let _ = d.set(
        "/proc/sys/net/netfilter/nf_conntrack_tcp_timeout_established",
        "7440",
    );
    let _ = d.set(
        "/proc/sys/net/netfilter/nf_conntrack_tcp_timeout_time_wait",
        "30",
    );
    let _ = d.set(
        "/proc/sys/net/netfilter/nf_conntrack_tcp_timeout_fin_wait",
        "30",
    );
    let _ = d.set(
        "/proc/sys/net/netfilter/nf_conntrack_tcp_timeout_close_wait",
        "30",
    );

    if d.exists("/sys/class/net/rmnet_ipa0")
        && d.run("tc", &["qdisc", "show", "dev", "rmnet_ipa0"])
            .is_ok_and(|out| out.contains("pfifo_fast"))
    {
        let _ = d.run(
            "tc",
            &["qdisc", "replace", "dev", "rmnet_ipa0", "root", "mq"],
        );
    }

    // 蜂窝收包使用 CPU3 和 CPU0，避开 CPU1 的 Wi-Fi MSI 和 CPU2 的 GSI。
    tune_queues(d, "rmnet_ipa0", "8", false);
    tune_queues(d, "rmnet_data0", "9", true);
    tune_queues(d, "br-lan", "e", false);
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
    tune(d);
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
    let mut lan = None;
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
        lan = delegated(addr);
        if let Some(lan) = lan {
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
        }
    }
    tune(d);
    Ok(lan)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Counters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub hw_rx_bytes: u64,
    pub hw_tx_bytes: u64,
    pub hw_rx_packets: u64,
    pub hw_tx_packets: u64,
}
impl Counters {
    pub fn read(d: &dyn Device) -> Option<Self> {
        let field = |f: &str| {
            d.read(&format!("/sys/class/net/rmnet_data0/statistics/{f}"))?
                .trim()
                .parse()
                .ok()
        };
        let mut counters = Self {
            rx_bytes: field("rx_bytes")?,
            tx_bytes: field("tx_bytes")?,
            rx_packets: field("rx_packets")?,
            tx_packets: field("tx_packets")?,
            ..Self::default()
        };
        if let Some(stats) = d.read("/sys/kernel/debug/ipa/hw_stats/tethering") {
            counters.add_tethering(&stats);
        }
        Some(counters)
    }

    fn add_tethering(&mut self, stats: &str) {
        enum Direction {
            Rx,
            Tx,
        }
        let is_q6 = |s: &str| s.trim().trim_end_matches(':').starts_with("IPA_CLIENT_Q6_");
        let mut direction = None;
        for line in stats.lines() {
            if let Some((prod, cons)) = line.split_once("->") {
                direction = match (is_q6(prod), is_q6(cons)) {
                    (true, false) => Some(Direction::Rx),
                    (false, true) => Some(Direction::Tx),
                    _ => None,
                };
                continue;
            }
            let (bytes, packets) = match direction {
                Some(Direction::Rx) => (&mut self.hw_rx_bytes, &mut self.hw_rx_packets),
                Some(Direction::Tx) => (&mut self.hw_tx_bytes, &mut self.hw_tx_packets),
                None => continue,
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let counter = match key.trim() {
                "num_ipv4_bytes" | "num_ipv6_bytes" => bytes,
                "num_ipv4_pkts" | "num_ipv6_pkts" => packets,
                _ => continue,
            };
            if let Ok(n) = value.trim().parse::<u64>() {
                *counter = counter.saturating_add(n);
            }
        }
    }

    pub fn total_rx_bytes(&self) -> u64 {
        self.rx_bytes.saturating_add(self.hw_rx_bytes)
    }
    pub fn total_tx_bytes(&self) -> u64 {
        self.tx_bytes.saturating_add(self.hw_tx_bytes)
    }
    pub fn total_rx_packets(&self) -> u64 {
        self.rx_packets.saturating_add(self.hw_rx_packets)
    }
    pub fn total_tx_packets(&self) -> u64 {
        self.tx_packets.saturating_add(self.hw_tx_packets)
    }

    // rmnet 和 IPA 会独立重置，先逐项差分，再合并两个通道。
    fn deltas(&self, prev: &Self, delta: fn(u64, u64) -> u64) -> Self {
        Self {
            rx_bytes: delta(self.rx_bytes, prev.rx_bytes),
            tx_bytes: delta(self.tx_bytes, prev.tx_bytes),
            rx_packets: delta(self.rx_packets, prev.rx_packets),
            tx_packets: delta(self.tx_packets, prev.tx_packets),
            hw_rx_bytes: delta(self.hw_rx_bytes, prev.hw_rx_bytes),
            hw_tx_bytes: delta(self.hw_tx_bytes, prev.hw_tx_bytes),
            hw_rx_packets: delta(self.hw_rx_packets, prev.hw_rx_packets),
            hw_tx_packets: delta(self.hw_tx_packets, prev.hw_tx_packets),
        }
    }

    /// 累计流量保留各通道重置后已产生的增量。
    pub fn increments_since(&self, prev: &Self) -> Self {
        self.deltas(prev, |now, old| now.checked_sub(old).unwrap_or(now))
    }

    // 速率和断流检测只使用可在完整采样窗口内差分的计数。
    fn interval_since(&self, prev: &Self) -> Self {
        self.deltas(prev, u64::saturating_sub)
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
        let rate = |bytes: u64| {
            (u128::from(bytes) * 8_000_000)
                .checked_div(dt)
                .unwrap_or_default()
                .min(u128::from(u64::MAX)) as u64
        };
        let increment = c.increments_since(&prev);
        let interval = c.interval_since(&prev);
        let totals = &mut self.totals;
        totals.downlink_bytes = totals
            .downlink_bytes
            .saturating_add(increment.total_rx_bytes());
        totals.uplink_bytes = totals
            .uplink_bytes
            .saturating_add(increment.total_tx_bytes());
        totals.downlink_bps = rate(interval.total_rx_bytes());
        totals.uplink_bps = rate(interval.total_tx_bytes());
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
        let interval = c.interval_since(&last);
        if interval.total_tx_packets() < 8 || interval.total_rx_packets() != 0 || probe() {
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
        || Counters::read(d).is_some_and(|p| p.total_rx_packets() > c.total_rx_packets())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_speed_rail_tunes_and_restores_all_tcp_settings() {
        let d = crate::mock::Fake::default();
        let keys = [
            "tcp_early_retrans",
            "tcp_recovery",
            "tcp_thin_linear_timeouts",
            "tcp_mtu_probing",
            "tcp_frto",
            "tcp_retries2",
            "tcp_syn_retries",
            "tcp_keepalive_time",
            "tcp_keepalive_intvl",
            "tcp_keepalive_probes",
        ];
        for (enabled, values) in [
            (true, [3, 1, 1, 1, 2, 8, 4, 45, 10, 3]),
            (false, [3, 1, 0, 1, 2, 15, 6, 120, 75, 9]),
        ] {
            set_high_speed_rail(&d, enabled);
            assert_eq!(d.take().len(), keys.len());
            for (key, expected) in keys.into_iter().zip(values) {
                assert_eq!(
                    d.number(&format!("/proc/sys/net/ipv4/{key}")),
                    Some(expected),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn high_speed_rail_continues_after_a_missing_sysctl() {
        let d = crate::mock::Fake::default();
        let missing = "/proc/sys/net/ipv4/tcp_thin_linear_timeouts";
        d.fail_next_write(missing, libc::ENOENT);
        set_high_speed_rail(&d, true);
        assert_eq!(d.take().len(), 10);
        assert!(!d.exists(missing));
        assert_eq!(d.number("/proc/sys/net/ipv4/tcp_keepalive_probes"), Some(3));
    }

    const SYSCTLS: [(&str, &str); 17] = [
        ("core/rmem_max", "8388608"),
        ("core/wmem_max", "8388608"),
        ("ipv4/tcp_rmem", "4096 131072 8388608"),
        ("ipv4/tcp_wmem", "4096 65536 8388608"),
        ("ipv4/tcp_fastopen", "3"),
        ("ipv4/tcp_slow_start_after_idle", "0"),
        ("ipv4/tcp_mtu_probing", "1"),
        ("ipv4/tcp_notsent_lowat", "131072"),
        ("ipv4/tcp_max_syn_backlog", "1024"),
        ("core/netdev_max_backlog", "4096"),
        ("core/netdev_budget", "600"),
        ("core/netdev_budget_usecs", "16000"),
        ("core/default_qdisc", "fq_codel"),
        ("netfilter/nf_conntrack_tcp_timeout_established", "7440"),
        ("netfilter/nf_conntrack_tcp_timeout_time_wait", "30"),
        ("netfilter/nf_conntrack_tcp_timeout_fin_wait", "30"),
        ("netfilter/nf_conntrack_tcp_timeout_close_wait", "30"),
    ];

    #[test]
    fn tune_applies_sysctls_and_interface_specific_queues() {
        let d = crate::mock::Fake::default();
        for iface in ["rmnet_ipa0", "rmnet_data0", "br-lan"] {
            d.put(&format!("/sys/class/net/{iface}"), "");
            for q in ["rx-1", "tx-0", "rx-0"] {
                d.put(&format!("/sys/class/net/{iface}/queues/{q}/rps_cpus"), "0");
            }
        }
        for _ in 0..2 {
            tune(&d);
            for (key, value) in SYSCTLS {
                let path = format!("/proc/sys/net/{key}");
                assert_eq!(d.read(&path), Some(format!("{value}\n")), "{path}");
            }
            assert_eq!(
                &d.take()[SYSCTLS.len()..],
                [
                    "tc qdisc show dev rmnet_ipa0",
                    "rps_cpus=8",
                    "rps_cpus=8",
                    "tc qdisc replace dev rmnet_data0 root fq_codel",
                    "rps_cpus=9",
                    "rps_cpus=9",
                    "rps_cpus=e",
                    "rps_cpus=e",
                ]
            );
        }
        for (iface, mask) in [
            ("rmnet_ipa0", "8\n"),
            ("rmnet_data0", "9\n"),
            ("br-lan", "e\n"),
        ] {
            for q in ["rx-0", "rx-1"] {
                let path = format!("/sys/class/net/{iface}/queues/{q}/rps_cpus");
                assert_eq!(d.read(&path).as_deref(), Some(mask));
            }
        }
    }

    #[test]
    fn tune_skips_missing_interfaces_and_continues_after_failures() {
        let d = crate::mock::Fake::default();
        d.fail_next_write("/proc/sys/net/core/rmem_max", libc::ENOENT);
        d.fail_next_write("/proc/sys/net/core/netdev_budget", libc::EACCES);
        tune(&d);
        assert_eq!(d.take().len(), SYSCTLS.len());
        for (key, value) in SYSCTLS {
            let path = format!("/proc/sys/net/{key}");
            if matches!(key, "core/rmem_max" | "core/netdev_budget") {
                assert!(!d.exists(&path));
            } else {
                assert_eq!(d.read(&path), Some(format!("{value}\n")), "{path}");
            }
        }

        d.put("/sys/class/net/rmnet_data0", "");
        d.fail_next_write(
            "/proc/sys/net/netfilter/nf_conntrack_tcp_timeout_close_wait",
            libc::ENOENT,
        );
        d.put("fail:tc", "");
        let path = "/sys/class/net/rmnet_data0/queues/rx-0/rps_cpus";
        d.put(path, "0");
        tune(&d);
        assert_eq!(d.read(path).as_deref(), Some("9\n"));
    }

    #[test]
    fn tune_upgrades_rmnet_ipa0_qdisc_only_when_pfifo_fast() {
        let d = crate::mock::Fake::default();
        tune(&d);
        let log = d.take();
        assert!(!log.iter().any(|cmd| cmd.contains("rmnet_ipa0")));

        d.put("/sys/class/net/rmnet_ipa0", "");
        d.put(
            "tc qdisc show dev rmnet_ipa0",
            "qdisc mq 0: root\nqdisc pfifo_fast 0: parent :1 bands 3\n",
        );
        tune(&d);
        assert_eq!(
            &d.take()[SYSCTLS.len()..],
            [
                "tc qdisc show dev rmnet_ipa0",
                "tc qdisc replace dev rmnet_ipa0 root mq",
            ]
        );

        d.put(
            "tc qdisc show dev rmnet_ipa0",
            "qdisc mq 0: root\nqdisc fq_codel 0: parent :1 limit 10240p\n",
        );
        tune(&d);
        assert_eq!(&d.take()[SYSCTLS.len()..], ["tc qdisc show dev rmnet_ipa0"]);

        d.put("fail:tc qdisc show dev rmnet_ipa0", "");
        tune(&d);
        assert_eq!(&d.take()[SYSCTLS.len()..], ["tc qdisc show dev rmnet_ipa0"]);
    }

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
    fn rmnet() -> crate::mock::Fake {
        let d = crate::mock::Fake::default();
        for (key, value) in [
            ("rx_bytes", "100"),
            ("tx_bytes", "200"),
            ("rx_packets", "10"),
            ("tx_packets", "20"),
        ] {
            d.put(
                &format!("/sys/class/net/rmnet_data0/statistics/{key}"),
                value,
            );
        }
        d
    }

    #[test]
    fn missing_tethering_stats_preserve_rmnet_counters() {
        let c = Counters::read(&rmnet()).unwrap();
        assert_eq!((c.hw_rx_bytes, c.hw_tx_bytes), (0, 0));
        assert_eq!((c.hw_rx_packets, c.hw_tx_packets), (0, 0));
        assert_eq!((c.total_rx_bytes(), c.total_tx_bytes()), (100, 200));
        assert_eq!((c.total_rx_packets(), c.total_tx_packets()), (10, 20));
    }

    #[test]
    fn tethering_counts_both_ip_families_across_q6_clients() {
        let d = rmnet();
        let before = Counters::read(&d).unwrap();
        d.put(
            "/sys/kernel/debug/ipa/hw_stats/tethering",
            "num_ipv4_bytes=999
             IPA_CLIENT_A5_WLAN_AMPDU_PROD->IPA_CLIENT_Q6_UL_NLO_DATA_CONS:
             num_ipv4_bytes=1234
             num_ipv6_bytes=2366
             num_ipv4_pkts=4
             num_ipv6_pkts=8

             IPA_CLIENT_Q6_DL_NLO_DATA_PROD->IPA_CLIENT_WLAN2_CONS:
             num_ipv4_bytes=242756642
             num_ipv6_bytes=1967574
             num_ipv4_pkts=324155
             num_ipv6_pkts=1459

             IPA_CLIENT_WLAN_PROD->IPA_CLIENT_USB_CONS:
             num_ipv4_bytes=999
             num_ipv4_pkts=999
             IPA_CLIENT_Q6_DL_PROD -> IPA_CLIENT_USB_CONS:
             num_ipv4_bytes=784
             num_ipv6_pkts=6
             num_ipv4_pkts=invalid
             num_ipv4_drops=999
             IPA_CLIENT_USB_PROD -> IPA_CLIENT_Q6_UL_CONS:
             num_ipv6_bytes=400
             num_ipv4_pkts=8
             IPA_CLIENT_Q6_DL_PROD->IPA_CLIENT_Q6_UL_CONS:
             num_ipv6_bytes=999
             num_ipv6_pkts=999",
        );
        let c = Counters::read(&d).unwrap();
        assert_eq!((c.hw_rx_bytes, c.hw_rx_packets), (244_725_000, 325_620));
        assert_eq!((c.hw_tx_bytes, c.hw_tx_packets), (4_000, 20));
        assert_eq!(
            (c.total_rx_bytes(), c.total_tx_bytes()),
            (244_725_100, 4_200)
        );
        assert_eq!((c.total_rx_packets(), c.total_tx_packets()), (325_630, 40));
        let settings = [Settings::default(), Settings::default()];
        assert!(probe(&d, before, &settings));
        assert!(!probe(&d, c, &settings));
    }

    #[test]
    fn tethering_and_combined_totals_saturate() {
        let d = rmnet();
        d.put(
            "/sys/kernel/debug/ipa/hw_stats/tethering",
            "IPA_CLIENT_Q6_DL_PROD->IPA_CLIENT_WLAN2_CONS:
             num_ipv4_bytes=18446744073709551615
             num_ipv6_bytes=1
             num_ipv4_pkts=18446744073709551615
             num_ipv6_pkts=1",
        );
        let c = Counters::read(&d).unwrap();
        assert_eq!((c.hw_rx_bytes, c.hw_rx_packets), (u64::MAX, u64::MAX));
        assert_eq!(
            (c.total_rx_bytes(), c.total_rx_packets()),
            (u64::MAX, u64::MAX)
        );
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
    fn stall_detection_tracks_packets_across_independent_resets() {
        let mut st = StallDetector::default();
        let c = |rx_packets, tx_packets, hw_rx_packets, hw_tx_packets| Counters {
            rx_packets,
            tx_packets,
            hw_rx_packets,
            hw_tx_packets,
            ..Default::default()
        };
        for sample in [
            c(100, 80, 400, 40),
            c(100, 88, 401, 40), // 只有 IPA 收包
            c(0, 0, 501, 48),    // rmnet 清零，总收包数不变
            c(501, 8, 0, 0),     // IPA 清零，总收包数不变
        ] {
            assert!(!st.check(sample, || panic!("unexpected probe")));
        }
        // 软件和硬件合计达到上行阈值，随后只有硬件继续上行。
        for i in 0..3 {
            assert_eq!(st.check(c(501, 12, 0, 4 + 8 * i), || false), i == 2);
        }
    }

    #[test]
    fn meter_tracks_offload_rates_and_independent_resets() {
        let mut meter = Meter::default();
        let mut step = |ms, rx_bytes, tx_bytes, hw_rx_bytes, hw_tx_bytes| {
            meter.update(
                Counters {
                    rx_bytes,
                    tx_bytes,
                    hw_rx_bytes,
                    hw_tx_bytes,
                    ..Default::default()
                },
                Duration::from_millis(ms),
            )
        };
        let first = step(500, 120, 80, 10_000_000, 1_000_000);
        assert_eq!((first.downlink_bps, first.uplink_bps), (0, 0));
        assert_eq!(
            (first.downlink_bytes, first.uplink_bytes),
            (10_000_120, 1_000_080)
        );
        let hw = step(1_000, 120, 80, 10_125_000, 1_000_000);
        assert_eq!((hw.downlink_bps, hw.uplink_bps), (2_000_000, 0));
        let sw_reset = step(2_000, 0, 0, 10_125_100, 1_000_050);
        assert_eq!((sw_reset.downlink_bps, sw_reset.uplink_bps), (800, 400));
        let hw_reset = step(3_000, 30, 20, 0, 0);
        assert_eq!((hw_reset.downlink_bps, hw_reset.uplink_bps), (240, 160));
        assert_eq!(
            (hw_reset.downlink_bytes, hw_reset.uplink_bytes),
            (10_125_250, 1_000_150)
        );
        let both = step(4_000, 40, 25, 100, 50);
        assert_eq!((both.downlink_bps, both.uplink_bps), (880, 440));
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
        assert_eq!(
            wan(&d, &[v4, v6]).unwrap(),
            Some("240e:1::1".parse().unwrap())
        );
        let log = d.take().join("\n");
        for text in [
            "default via 10.0.0.1",
            "240e:1::abba/128 dev rmnet_data0",
            "240e:1::1/64 dev br-lan",
            "default_qdisc=fq_codel",
        ] {
            assert!(log.contains(text))
        }
    }
}
