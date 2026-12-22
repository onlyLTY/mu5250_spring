use crate::{MainWindow, ProfileRow};
use mu5250_proto::{
    config::{ChargePolicy, ProxyMode, WifiBandwidth},
    esim::{EsimProfile, ProfileState},
    telemetry::{Rat, RunningMode, TelemetrySnapshot},
};
use slint::SharedString;

// The bitmap atlas contains printable ASCII. Keep numbers (notably SMS codes)
// and available Latin words, with an explicit label for non-Latin-only text.
pub fn readable(text: &str, fallback: &str) -> SharedString {
    let text = match text.trim() {
        "中国移动" => "China Mobile",
        "中国电信" => "China Telecom",
        "中国联通" => "China Unicom",
        "中国广电" => "China Broadnet",
        other => other,
    };
    // Bound text layout even if one IPC frame contains a very long SMS.
    let mut line = String::new();
    for c in text.chars() {
        if c.is_ascii_graphic() {
            line.push(if c == '`' { '\'' } else { c });
        } else if !line.is_empty() && !line.ends_with(' ') {
            line.push(' ');
        }
        if line.len() >= 96 {
            break;
        }
    }
    if line.is_empty() {
        fallback.into()
    } else {
        line.trim_end().into()
    }
}

pub fn set_battery(ui: &MainWindow, level: Option<u8>, mw: Option<i32>) {
    ui.set_battery(level.map_or_else(|| "--%".into(), |n| format!("{n}%").into()));
    ui.set_watts(mw.map_or_else(
        || "-- W".into(),
        |n| format!("{:+.1} W", n as f64 / 1000.).into(),
    ));
}

pub fn telemetry(ui: &MainWindow, s: &TelemetrySnapshot) {
    ui.set_wan_connected(s.modem.connected);
    ui.set_wan_v4(
        s.modem
            .ipv4
            .map_or_else(|| "--".into(), |ip| ip.to_string().into()),
    );
    ui.set_wan_v6(
        s.modem
            .ipv6
            .map_or_else(|| "--".into(), |ip| ip.to_string().into()),
    );
    let cell = s.modem.primary.as_ref();
    let rat = cell.and_then(|c| c.rat);
    let (badge, name, prefix) = match rat {
        Some(Rat::NrSa) => ("5G", "NR SA", "n"),
        Some(Rat::NrNsa) => ("5G", "NR NSA", "n"),
        Some(Rat::Lte) => ("4G", "LTE", "B"),
        None => ("--", "Searching", ""),
    };
    ui.set_carrier(readable(
        s.modem.carrier.as_deref().unwrap_or_default(),
        "MU5250",
    ));
    ui.set_rat(badge.into());
    let mut band = name.to_owned();
    if let Some(n) = cell.and_then(|c| c.band) {
        band.push_str(&format!(" {prefix}{n}"));
    }
    if let Some(khz) = cell.and_then(|c| c.bandwidth_khz) {
        band.push_str(&format!("  /  {} MHz", khz as f64 / 1000.));
    }
    ui.set_band(band.into());
    let rsrp = cell.and_then(|c| c.rsrp_dbm_x10);
    let sinr = cell.and_then(|c| c.sinr_db_x10);
    let signal = |value: Option<i16>, unit: &str| -> SharedString {
        value
            .map_or_else(
                || format!("-- {unit}"),
                |v| format!("{:.1} {unit}", v as f32 / 10.),
            )
            .into()
    };
    ui.set_rsrp(signal(rsrp, "dBm"));
    ui.set_sinr(signal(sinr, "dB"));
    ui.set_strength(rsrp.map_or(0, |v| ((v as i32 + 1250) / 5).clamp(0, 100)));
    ui.set_quality(sinr.map_or(0, |v| ((v as i32 + 100) / 4).clamp(0, 100)));
    let speed = |bps: u64| -> SharedString { format!("{:.1}", bps as f64 / 1e6).into() };
    ui.set_down(speed(s.traffic.downlink_bps));
    ui.set_up(speed(s.traffic.uplink_bps));
    let bytes = s
        .traffic
        .downlink_bytes
        .saturating_add(s.traffic.uplink_bytes);
    ui.set_total(
        if bytes < 1_000_000_000 {
            format!("{:.1} MB", bytes as f64 / 1e6)
        } else {
            format!("{:.2} GB", bytes as f64 / 1e9)
        }
        .into(),
    );
    let bat = &s.battery;
    set_battery(ui, bat.level_percent, bat.power_mw);
    ui.set_charge(bat.policy.map_or(-1, |p| p as i32));
    ui.set_charging(
        match bat.policy {
            Some(ChargePolicy::Bypass) => "0mA Bypass",
            _ if bat.power_mw.is_some_and(|p| p > 0) => "Charging",
            _ if bat.power_mw.is_some_and(|p| p < 0) => "On battery",
            Some(ChargePolicy::Limited) => "80% Limit",
            _ if bat.level_percent == Some(100) => "Full",
            _ => "Idle",
        }
        .into(),
    );
    let temp = |mc: Option<i32>| -> SharedString {
        mc.map_or_else(
            || "-- C".into(),
            |v| format!("{:.1} C", v as f32 / 1000.).into(),
        )
    };
    ui.set_cpu(temp(s.thermal.cpu_mc));
    ui.set_modem(temp(s.thermal.modem_mc));
    ui.set_wifi(s.wifi.enabled);
    ui.set_wifi_ssid(readable(
        s.wifi.ssid.as_deref().unwrap_or_default(),
        "Wi-Fi",
    ));
    let mut radio = String::new();
    if let Some(ch) = s.wifi.channel {
        radio.push_str(&format!("CH {ch}"));
    }
    if let Some(bw) = s.wifi.bandwidth {
        let mhz = match bw {
            WifiBandwidth::Eht20 => 20,
            WifiBandwidth::Eht40 => 40,
            WifiBandwidth::Eht80 => 80,
            WifiBandwidth::Eht160 => 160,
        };
        radio.push_str(&format!("   {mhz} MHz"));
    }
    ui.set_wifi_radio(radio.into());
    ui.set_wifi_info(if s.wifi.enabled {
        format!("Wi-Fi   /   {} clients", s.wifi.clients.len()).into()
    } else {
        "Wi-Fi off".into()
    });
    ui.set_proxy(s.proxy.mode.map_or(-1, |m| m as i32));
    ui.set_proxy_info(
        match (s.proxy.running, s.proxy.mode) {
            (false, _) => "Proxy off",
            (true, Some(ProxyMode::Direct)) => "Direct",
            (true, Some(ProxyMode::Rule)) => "Rule",
            (true, Some(ProxyMode::Global)) => "Global",
            (true, None) => "Proxy on",
        }
        .into(),
    );
    ui.set_esim(readable(
        s.modem.active_esim_profile.as_deref().unwrap_or_default(),
        "--",
    ));
    ui.set_boot_mode(
        match s.system.boot_mode {
            RunningMode::Stock => "STOCK",
            RunningMode::Custom => "CUSTOM",
        }
        .into(),
    );
}

pub fn profiles(ui: &MainWindow, items: &[EsimProfile]) {
    let rows: Vec<_> = items
        .iter()
        .map(|item| {
            let tail: String = item
                .iccid
                .chars()
                .skip(item.iccid.chars().count().saturating_sub(6))
                .collect();
            let label = item
                .nickname
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&item.name);
            ProfileRow {
                label: readable(label, "eSIM profile"),
                tail: readable(&tail, "------"),
                enabled: item.state == ProfileState::Enabled,
            }
        })
        .collect();
    ui.set_profiles(std::rc::Rc::new(slint::VecModel::from(rows)).into());
}

pub fn sample(ui: &MainWindow) {
    use mu5250_proto::{esim::ProfileClass, telemetry::*};
    let mut s = TelemetrySnapshot::default();
    s.modem.carrier = Some("China Mobile".into());
    s.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100000),
        rsrp_dbm_x10: Some(-854),
        sinr_db_x10: Some(212),
        ..Default::default()
    });
    s.modem.active_esim_profile = Some("Metro 5G".into());
    s.traffic.downlink_bps = 385_300_000;
    s.traffic.uplink_bps = 42_800_000;
    s.traffic.downlink_bytes = 12_582_000_000;
    s.battery.level_percent = Some(78);
    s.battery.power_mw = Some(6200);
    s.battery.policy = Some(ChargePolicy::Limited);
    s.thermal.cpu_mc = Some(43800);
    s.thermal.modem_mc = Some(41200);
    s.wifi.enabled = true;
    s.proxy.running = true;
    s.proxy.mode = Some(ProxyMode::Rule);
    s.system.boot_mode = RunningMode::Custom;
    telemetry(ui, &s);
    let items: Vec<_> = ["Metro 5G", "Travel data", "Work SIM", "Backup"]
        .iter()
        .enumerate()
        .map(|(i, name)| EsimProfile {
            iccid: format!("898600123456789013{i}"),
            isd_p_aid: String::new(),
            name: name.to_string(),
            nickname: None,
            state: if i == 0 {
                ProfileState::Enabled
            } else {
                ProfileState::Disabled
            },
            provider: String::new(),
            class: ProfileClass::Operational,
        })
        .collect();
    profiles(ui, &items);
    ui.set_sms_number("10086".into());
    ui.set_sms("Your plan has 38.2 GB left.".into());
    ui.set_online(true);
    ui.set_network(1);
    ui.set_bands(1);
    ui.set_slot(2);
    ui.set_progress(78);
    ui.set_phase(0.48);
}
