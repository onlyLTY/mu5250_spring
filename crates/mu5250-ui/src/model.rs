use crate::{MainWindow, ProfileRow, SmsRow};
use mu5250_proto::{
    config::{ChargePolicy, ProxyMode, WifiBandwidth},
    esim::{EsimProfile, ProfileState, SimSlot},
    sms::{SmsDirection, SmsMessage},
    telemetry::{Rat, RunningMode, TelemetrySnapshot},
};
use slint::{SharedString, VecModel};
use std::{collections::HashSet, rc::Rc, sync::OnceLock};

const EMBEDDED_GLYPHS_SRC: &str = include_str!("../ui/glyphs.slint");
const APN_PRESETS: [&str; 4] = ["3gnet", "cmnet", "ctnet", "cbnet"];
const SHORT_TEXT_MAX_CHARS: usize = 64;
const MULTILINE_TEXT_MAX_CHARS: usize = 512;

fn embedded_glyphs() -> &'static HashSet<char> {
    static SET: OnceLock<HashSet<char>> = OnceLock::new();
    SET.get_or_init(|| {
        EMBEDDED_GLYPHS_SRC
            .chars()
            .filter(|c| !c.is_ascii())
            .collect()
    })
}

#[cfg(test)]
pub fn embedded_glyph_count() -> usize {
    embedded_glyphs().len()
}

fn is_renderable(c: char) -> bool {
    c.is_ascii_graphic() || embedded_glyphs().contains(&c)
}

/// Filters text to characters embedded in the bitmap font atlas (printable ASCII
/// plus all embedded CJK/punctuation glyphs) for single-line labels.
pub fn readable(text: &str, fallback: &str) -> SharedString {
    let mut line = String::new();
    let mut count = 0usize;
    for c in text.trim().chars() {
        if is_renderable(c) {
            line.push(c);
            count += 1;
        } else if !line.is_empty() && !line.ends_with(' ') {
            line.push(' ');
            count += 1;
        }
        if count >= SHORT_TEXT_MAX_CHARS {
            break;
        }
    }
    let trimmed = line.trim_end();
    if trimmed.is_empty() {
        fallback.into()
    } else {
        trimmed.into()
    }
}

/// Filters text to embedded glyphs while preserving line breaks for full SMS display.
pub fn readable_multiline(text: &str, fallback: &str) -> SharedString {
    let mut out = String::new();
    let mut count = 0usize;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    for c in normalized.chars() {
        if count >= MULTILINE_TEXT_MAX_CHARS {
            break;
        }
        if c == '\n' {
            while out.ends_with(' ') {
                out.pop();
            }
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
                count += 1;
            }
        } else if is_renderable(c) {
            out.push(c);
            count += 1;
        } else if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
            out.push(' ');
            count += 1;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        fallback.into()
    } else {
        trimmed.into()
    }
}

pub fn set_apn(ui: &MainWindow, apn: Option<&str>) {
    let apn = apn.map(str::trim).filter(|s| !s.is_empty());
    let mut options: Vec<SharedString> = Vec::with_capacity(APN_PRESETS.len() + 2);
    options.push("自动（默认）".into());
    for preset in APN_PRESETS {
        options.push(preset.into());
    }
    let (selected, label) = match apn {
        None => (0, SharedString::from("自动")),
        Some(value) => {
            if let Some(pos) = APN_PRESETS
                .iter()
                .position(|p| p.eq_ignore_ascii_case(value))
            {
                ((pos + 1) as i32, SharedString::from(APN_PRESETS[pos]))
            } else {
                let display = readable(value, "自定义");
                options.push(display.clone());
                ((APN_PRESETS.len() + 1) as i32, display)
            }
        }
    };
    ui.set_apn_options(Rc::new(VecModel::from(options)).into());
    ui.set_apn_selected(selected);
    ui.set_apn_label(label);
}

pub fn sim_summary(slot: SimSlot, carrier: Option<&str>, iccid: Option<&str>) -> SharedString {
    let mut parts = vec![format!("卡{}", slot as u8)];
    if let Some(c) = carrier {
        let c = readable(c, "");
        if !c.is_empty() {
            parts.push(c.to_string());
        }
    }
    if let Some(id) = iccid {
        let tail: String = id
            .chars()
            .skip(id.chars().count().saturating_sub(5))
            .collect();
        let tail = readable(&tail, "");
        if !tail.is_empty() {
            parts.push(tail.to_string());
        }
    }
    parts.join(" · ").into()
}

// 识别接管模式写入的固定偏移，其余时区交给系统 localtime_r。
fn posix_offset_seconds(zone: &str) -> Option<i64> {
    let zone = zone.trim();
    let value = zone
        .strip_prefix("UTC")
        .or_else(|| zone.strip_prefix("CST"))?;
    let (sign, value) = match value.as_bytes().first()? {
        b'-' => (1, &value[1..]),
        b'+' => (-1, &value[1..]),
        _ => (-1, value),
    };
    let (hours, minutes) = value.split_once(':').unwrap_or((value, "0"));
    let hours = hours.parse::<u8>().ok()?;
    let minutes = minutes.parse::<u8>().ok()?;
    let offset = sign * (i64::from(hours) * 60 + i64::from(minutes));
    (minutes < 60 && (-720..=840).contains(&offset)).then_some(offset * 60)
}

fn format_sms_time(timestamp_ms: Option<u64>, offset_seconds: Option<i64>) -> SharedString {
    let Some(ms) = timestamp_ms else {
        return SharedString::new();
    };
    let secs = ((ms / 1000) as i64 + offset_seconds.unwrap_or_default()) as _;
    let convert = if offset_seconds.is_some() {
        libc::gmtime_r
    } else {
        libc::localtime_r
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: secs 和 tm 在调用期间有效，tm 可写。
    let ok = unsafe { !convert(&secs, &mut tm).is_null() };
    if !ok {
        return SharedString::new();
    }
    format!(
        "{:02}-{:02} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
    .into()
}

pub fn sms_list(ui: &MainWindow, messages: &[SmsMessage]) {
    let offset = std::fs::read_to_string("/tmp/TZ")
        .ok()
        .as_deref()
        .and_then(posix_offset_seconds);
    let rows: Vec<SmsRow> = messages
        .iter()
        .map(|m| {
            let fallback = format!("短信（{} 字）", m.text.chars().count());
            SmsRow {
                number: readable(&m.number, "未知号码"),
                time: format_sms_time(m.timestamp_ms, offset),
                preview: readable(&m.text, &fallback),
                full: readable_multiline(&m.text, &fallback),
                incoming: m.direction == SmsDirection::Incoming,
            }
        })
        .collect();
    ui.set_sms_list(Rc::new(VecModel::from(rows)).into());
    if let Some(latest) = messages
        .iter()
        .find(|m| m.direction == SmsDirection::Incoming)
    {
        let fallback = format!("短信（{} 字）", latest.text.chars().count());
        ui.set_sms_number(readable(&latest.number, "收件箱"));
        ui.set_sms(readable(&latest.text, &fallback));
    } else {
        ui.set_sms_number("收件箱".into());
        ui.set_sms("暂无短信".into());
    }
}

#[test]
fn sms_time_follows_the_network_timezone_across_midnight() {
    let timestamp = Some(1_704_038_400_000); // 2023-12-31 16:00 UTC
    for (zone, expected) in [
        ("CST-8\n", "01-01 00:00"),
        ("UTC-9", "01-01 01:00"),
        ("UTC-5:30", "12-31 21:30"),
        ("UTC-5:45", "12-31 21:45"),
        ("UTC+8", "12-31 08:00"),
        ("UTC0", "12-31 16:00"),
    ] {
        let offset = posix_offset_seconds(zone).unwrap();
        assert_eq!(format_sms_time(timestamp, Some(offset)).as_str(), expected);
    }
    assert_eq!(posix_offset_seconds("UTC-5:60"), None);
    assert_eq!(posix_offset_seconds("Europe/London"), None);
    assert!(format_sms_time(None, Some(0)).is_empty());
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
    ui.set_roaming_enabled(s.modem.roaming_enabled);
    ui.set_roaming_active(s.modem.roaming == Some(true));
    set_apn(ui, s.modem.apn.as_deref());

    let cell = s.modem.primary.as_ref();
    let rat = cell.and_then(|c| c.rat);
    let (badge, name, prefix) = match rat {
        Some(Rat::NrSa) => ("5G", "NR SA", "n"),
        Some(Rat::NrNsa) => ("5G", "NR NSA", "n"),
        Some(Rat::Lte) => ("4G", "LTE", "B"),
        None => ("--", "搜网中", ""),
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
        band.push_str(&format!(" · {} MHz", khz as f64 / 1000.));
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
            Some(ChargePolicy::Bypass) => "0mA旁路",
            _ if bat.power_mw.is_some_and(|p| p > 0) => "充电中",
            _ if bat.power_mw.is_some_and(|p| p < 0) => "电池供电",
            Some(ChargePolicy::Limited) => "80%旁路",
            _ if bat.level_percent == Some(100) => "已充满",
            _ => "待机",
        }
        .into(),
    );
    let temp = |mc: Option<i32>| -> SharedString {
        mc.map_or_else(
            || "--°C".into(),
            |v| format!("{:.1}°C", v as f32 / 1000.).into(),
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
        if !radio.is_empty() {
            radio.push_str(" · ");
        }
        radio.push_str(&format!("{mhz} MHz"));
    }
    ui.set_wifi_radio(radio.into());
    ui.set_wifi_info(if s.wifi.enabled {
        format!("Wi-Fi · {} 台设备", s.wifi.clients.len()).into()
    } else {
        "Wi-Fi 已关闭".into()
    });
    let has_proxy = s.proxy.running || s.proxy.engine.is_some() || s.proxy.mode.is_some();
    ui.set_has_proxy(has_proxy);
    ui.set_proxy(s.proxy.mode.map_or(-1, |m| m as i32));
    ui.set_proxy_info(
        match (s.proxy.running, s.proxy.mode) {
            (false, _) => "代理已关",
            (true, Some(ProxyMode::Direct)) => "直连",
            (true, Some(ProxyMode::Rule)) => "规则",
            (true, Some(ProxyMode::Global)) => "全局",
            (true, None) => "代理已开",
        }
        .into(),
    );
    let esim_name = s.modem.active_esim_profile.as_deref().unwrap_or_default();
    ui.set_esim(readable(esim_name, "--"));
    ui.set_has_esim(!esim_name.trim().is_empty());
    ui.set_sim_summary(sim_summary(
        s.modem.sim_slot.unwrap_or_default(),
        s.modem.carrier.as_deref(),
        None,
    ));
    ui.set_stock_mode(s.system.boot_mode == RunningMode::Stock);
    ui.set_boot_mode(
        match s.system.boot_mode {
            RunningMode::Stock => "原厂",
            RunningMode::Custom => "自研",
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
                label: readable(label, "eSIM 配置"),
                tail: readable(&tail, "------"),
                enabled: item.state == ProfileState::Enabled,
            }
        })
        .collect();
    ui.set_profiles(Rc::new(VecModel::from(rows)).into());
}

pub fn sample(ui: &MainWindow) {
    use mu5250_proto::{esim::ProfileClass, telemetry::*};
    let mut s = TelemetrySnapshot::default();
    s.modem.carrier = Some("中国联通".into());
    s.modem.apn = Some("3gnet".into());
    s.modem.roaming_enabled = true;
    s.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100000),
        rsrp_dbm_x10: Some(-854),
        sinr_db_x10: Some(212),
        ..Default::default()
    });
    s.modem.active_esim_profile = Some("漫游 5G".into());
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
    let items: Vec<_> = ["漫游 5G", "流量副卡", "工作号码", "备用配置"]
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
    sms_list(
        ui,
        &[
            SmsMessage {
                id: 2,
                slot: SimSlot::Slot2,
                direction: SmsDirection::Incoming,
                number: "10010".into(),
                text: "【中国联通】您的本月剩余高速流量为 38.2 GB，请放心使用。".into(),
                timestamp_ms: Some(1_766_420_000_000),
                read: false,
            },
            SmsMessage {
                id: 1,
                slot: SimSlot::Slot2,
                direction: SmsDirection::Incoming,
                number: "10690000".into(),
                text: "验证码：839201，5分钟内有效，请勿向他人泄露。".into(),
                timestamp_ms: Some(1_766_410_000_000),
                read: true,
            },
        ],
    );
    ui.set_has_slot2(true);
    ui.set_online(true);
    ui.set_network(1);
    ui.set_bands(1);
    ui.set_slot(2);
    ui.set_progress(78);
    ui.set_phase(0.48);
}
