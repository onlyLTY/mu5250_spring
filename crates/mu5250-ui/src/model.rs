#[cfg(any(test, target_os = "linux"))]
use crate::{ProxyGroupRow, ProxyNodeRow};
use crate::{graphics, wallpaper, ClientRow, MainWindow, ProfileRow, SmsRow};
#[cfg(any(test, target_os = "linux"))]
use mu5250_proto::ipc::{ProxyGroupInfo, ProxyNodeItem};
use mu5250_proto::{
    config::{
        ChargePolicy, HighSpeedRailMode, ProxyEngine, ProxyMode, UsbMode, WifiBand, WifiBandwidth,
    },
    esim::{EsimProfile, ProfileState, SimSlot},
    sms::{SmsDirection, SmsMessage},
    telemetry::{
        ApnProfileSummary, DailyTraffic, DeviceIdentity, ModemTelemetry, Rat, RunningMode,
        TelemetrySnapshot, TrafficHistory, TypecPowerRole, WifiClient,
    },
};
use slint::{SharedString, VecModel};
use std::{
    collections::HashSet,
    rc::Rc,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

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

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else if bytes < 10_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.1} GB", bytes as f64 / 1e9)
    }
}

pub fn format_compact_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1}G", b / GIB)
    } else if b >= MIB {
        format!("{}M", (b / MIB).round() as u64)
    } else if b >= KIB {
        format!("{}K", (b / KIB).round() as u64)
    } else {
        format!("{bytes}B")
    }
}

fn format_cpu_freq(khz: Option<u32>) -> SharedString {
    match khz {
        None | Some(0) => "--".into(),
        Some(v) if v >= 1_000_000 => format!("{:.2} GHz", v as f64 / 1_000_000.0).into(),
        Some(v) => format!("{} MHz", (v as f64 / 1000.0).round() as u32).into(),
    }
}

fn format_usage_ratio(used: u64, total: u64) -> (i32, SharedString) {
    if total == 0 {
        return (0, "--".into());
    }
    let pct = ((used as f64 / total as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as i32;
    let text = format!(
        "{} / {} ({pct}%)",
        format_compact_bytes(used),
        format_compact_bytes(total)
    );
    (pct, text.into())
}

pub fn format_duration(secs: Option<u64>) -> String {
    match secs {
        None => "在线".to_owned(),
        Some(s) if s < 60 => format!("{s}秒"),
        Some(s) if s < 3600 => format!("{}分", s / 60),
        Some(s) => format!("{}时{}分", s / 3600, (s % 3600) / 60),
    }
}

pub fn mask_identifier(value: &str) -> String {
    let chars: Vec<char> = value.trim().chars().collect();
    if chars.is_empty() {
        return "--".to_owned();
    }
    if chars.len() > 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    } else if chars.len() > 4 {
        let head: String = chars[..2].iter().collect();
        let tail: String = chars[chars.len() - 2..].iter().collect();
        format!("{head}****{tail}")
    } else {
        "****".to_owned()
    }
}

pub fn mask_mac(mac: &str) -> String {
    let parts: Vec<&str> = mac.trim().split(':').collect();
    if parts.len() == 6 {
        format!("{}:{}:**:**:{}:{}", parts[0], parts[1], parts[4], parts[5])
    } else {
        mask_identifier(mac)
    }
}

#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApnChoice {
    Auto,
    Profile(String),
    Preset(&'static str),
    CustomRaw(String),
}

#[cfg(any(test, target_os = "linux"))]
pub fn default_apn_choices() -> Vec<ApnChoice> {
    let mut choices = Vec::with_capacity(1 + APN_PRESETS.len());
    choices.push(ApnChoice::Auto);
    for preset in APN_PRESETS {
        choices.push(ApnChoice::Preset(preset));
    }
    choices
}

fn apn_profile_display(name: &str, apn: &str) -> SharedString {
    let clean = readable(name, "");
    if !clean.is_empty() {
        clean
    } else {
        readable(apn, "自定义")
    }
}

pub fn set_apn(
    ui: &MainWindow,
    profiles: &[ApnProfileSummary],
    active_apn_id: Option<&str>,
    active_apn_name: Option<&str>,
    apn: Option<&str>,
) -> Vec<ApnChoice> {
    let active_id = active_apn_id.map(str::trim).filter(|s| !s.is_empty());
    let active_name = active_apn_name.map(str::trim).filter(|s| !s.is_empty());
    let apn = apn.map(str::trim).filter(|s| !s.is_empty());

    let mut options: Vec<SharedString> = Vec::with_capacity(1 + profiles.len() + APN_PRESETS.len() + 1);
    let mut choices: Vec<ApnChoice> = Vec::with_capacity(1 + profiles.len() + APN_PRESETS.len() + 1);

    options.push("自动（默认）".into());
    choices.push(ApnChoice::Auto);

    for p in profiles {
        options.push(apn_profile_display(&p.name, &p.apn));
        choices.push(ApnChoice::Profile(p.id.clone()));
    }

    let presets_start = options.len();
    for preset in APN_PRESETS {
        options.push(preset.into());
        choices.push(ApnChoice::Preset(preset));
    }

    let (selected, label) = if let Some(pos) =
        active_id.and_then(|id| profiles.iter().position(|p| p.id == id))
    {
        let idx = 1 + pos;
        let display = active_name
            .map(|n| readable(n, ""))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| options[idx].clone());
        (idx as i32, display)
    } else if let Some(name) = active_name {
        let display = readable(name, "");
        if !display.is_empty() {
            (-1, display)
        } else if let Some(value) = apn {
            if let Some(pos) = APN_PRESETS
                .iter()
                .position(|p| p.eq_ignore_ascii_case(value))
            {
                ((presets_start + pos) as i32, SharedString::from(APN_PRESETS[pos]))
            } else if active_id.is_none() {
                let raw_display = readable(value, "自定义");
                let idx = options.len() as i32;
                options.push(raw_display.clone());
                choices.push(ApnChoice::CustomRaw(value.to_owned()));
                (idx, raw_display)
            } else {
                (-1, readable(value, "自定义"))
            }
        } else {
            (-1, SharedString::from("自定义"))
        }
    } else {
        match apn {
            None => (0, SharedString::from("自动")),
            Some(value) => {
                if let Some(pos) = APN_PRESETS
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(value))
                {
                    ((presets_start + pos) as i32, SharedString::from(APN_PRESETS[pos]))
                } else if active_id.is_none() {
                    let display = readable(value, "自定义");
                    let idx = options.len() as i32;
                    options.push(display.clone());
                    choices.push(ApnChoice::CustomRaw(value.to_owned()));
                    (idx, display)
                } else {
                    (-1, readable(value, "自定义"))
                }
            }
        }
    };

    ui.set_apn_options(Rc::new(VecModel::from(options)).into());
    ui.set_apn_selected(selected);
    ui.set_apn_label(label);
    choices
}

pub fn set_apn_from_modem(ui: &MainWindow, modem: &ModemTelemetry) -> Vec<ApnChoice> {
    set_apn(
        ui,
        &modem.apn_profiles,
        modem.active_apn_id.as_deref(),
        modem.active_apn_name.as_deref(),
        modem.apn.as_deref(),
    )
}

pub fn format_msisdn(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let has_plus = trimmed.starts_with('+');
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    if let Some(rest) = digits.strip_prefix("86") {
        if rest.len() == 11 && rest.starts_with('1') {
            return Some(rest.to_owned());
        }
    }
    if has_plus {
        Some(format!("+{digits}"))
    } else {
        Some(digits)
    }
}

pub fn sim_summary(
    slot: SimSlot,
    carrier: Option<&str>,
    msisdn: Option<&str>,
    iccid: Option<&str>,
) -> SharedString {
    let mut parts = vec![format!("卡{}", slot as u8)];
    if let Some(c) = carrier {
        let c = readable(c, "");
        if !c.is_empty() {
            parts.push(c.to_string());
        }
    }
    let number = msisdn
        .and_then(format_msisdn)
        .map(|n| readable(&n, ""))
        .filter(|n| !n.is_empty());
    if let Some(n) = number {
        parts.push(n.to_string());
    } else if let Some(id) = iccid {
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
pub(crate) fn posix_offset_seconds(zone: &str) -> Option<i64> {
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

fn tz_offset_seconds() -> Option<i64> {
    std::fs::read_to_string("/tmp/TZ")
        .ok()
        .as_deref()
        .and_then(posix_offset_seconds)
}

fn to_tm(unix_secs: i64, offset_seconds: Option<i64>) -> Option<libc::tm> {
    let secs = (unix_secs + offset_seconds.unwrap_or_default()) as _;
    let convert = if offset_seconds.is_some() {
        libc::gmtime_r
    } else {
        libc::localtime_r
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: secs 和 tm 在调用期间有效，tm 可写。
    let ok = unsafe { !convert(&secs, &mut tm).is_null() };
    ok.then_some(tm)
}

pub fn format_clock_hm(unix_secs: i64, offset_seconds: Option<i64>) -> SharedString {
    let Some(tm) = to_tm(unix_secs, offset_seconds) else {
        return "--:--".into();
    };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min).into()
}

pub fn current_clock() -> SharedString {
    let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return "--:--".into();
    };
    format_clock_hm(dur.as_secs() as i64, tz_offset_seconds())
}

pub fn update_clock(ui: &MainWindow) {
    let now = current_clock();
    if ui.get_clock() != now {
        ui.set_clock(now);
    }
}

fn format_sms_time(timestamp_ms: Option<u64>, offset_seconds: Option<i64>) -> SharedString {
    let Some(ms) = timestamp_ms else {
        return SharedString::new();
    };
    let Some(tm) = to_tm((ms / 1000) as i64, offset_seconds) else {
        return SharedString::new();
    };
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
    let offset = tz_offset_seconds();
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
    let has_unread = messages
        .iter()
        .any(|m| m.direction == SmsDirection::Incoming && !m.read);
    ui.set_has_unread_sms(has_unread);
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

pub fn signal_bars(rsrp_dbm_x10: Option<i16>) -> i32 {
    match rsrp_dbm_x10 {
        None => 0,
        Some(v) if v >= -850 => 4,
        Some(v) if v >= -950 => 3,
        Some(v) if v >= -1050 => 2,
        Some(v) if v > -1250 => 1,
        Some(_) => 0,
    }
}

pub fn sync_status_title(ui: &MainWindow) {
    let title = if !ui.get_online() {
        "服务离线"
    } else if ui.get_wan_connected() {
        "网络连接正常"
    } else {
        "网络连接中断"
    };
    ui.set_status_title(title.into());
    if !ui.get_online() {
        ui.set_status_subtitle("等待设备服务响应".into());
    }
}

/// 稳态电流死区（±50 mA），过滤 0 mA 旁路稳态下的 PMIC ADC 抖动。
const BATTERY_CURRENT_DEADBAND_MA: i32 = 50;
/// 仅在 `current_ma` 缺失时回退使用的功率死区（±200 mW）。
const BATTERY_POWER_DEADBAND_MW: i32 = 200;

fn battery_is_charging(current_ma: Option<i32>, power_mw: Option<i32>) -> bool {
    match current_ma {
        Some(c) => c > BATTERY_CURRENT_DEADBAND_MA,
        None => power_mw.is_some_and(|p| p > BATTERY_POWER_DEADBAND_MW),
    }
}

fn battery_is_discharging(current_ma: Option<i32>, power_mw: Option<i32>) -> bool {
    match current_ma {
        Some(c) => c < -BATTERY_CURRENT_DEADBAND_MA,
        None => power_mw.is_some_and(|p| p < -BATTERY_POWER_DEADBAND_MW),
    }
}

pub fn set_battery(
    ui: &MainWindow,
    level: Option<u8>,
    current_ma: Option<i32>,
    mw: Option<i32>,
) {
    let charging = battery_is_charging(current_ma, mw);
    ui.set_battery_level(level.map_or(-1, i32::from));
    ui.set_battery_charging(charging);
    ui.set_battery_pill(level.map_or_else(
        || "--".into(),
        |n| {
            if charging {
                format!("+{n}").into()
            } else {
                format!("{n}").into()
            }
        },
    ));
    ui.set_battery(level.map_or_else(|| "--%".into(), |n| format!("{n}%").into()));
    ui.set_watts(mw.map_or_else(
        || "-- W".into(),
        |n| format!("{:+.1} W", n as f64 / 1000.).into(),
    ));
}

pub fn wifi_clients(ui: &MainWindow, clients: &[WifiClient], blacklist: &[String]) {
    let rows: Vec<ClientRow> = clients
        .iter()
        .map(|c| {
            let masked = mask_mac(&c.mac);
            let name = c
                .hostname
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| readable(s, &masked))
                .unwrap_or_else(|| SharedString::from(masked.as_str()));
            let ip = c
                .ipv4
                .map_or_else(|| "--".to_owned(), |ip| ip.to_string());
            let rssi = c
                .rssi_dbm
                .map_or_else(|| "-- dBm".to_owned(), |r| format!("{r} dBm"));
            ClientRow {
                name,
                ip: ip.into(),
                mac: c.mac.clone().into(),
                masked_mac: masked.into(),
                rssi: rssi.into(),
                duration: format_duration(c.connected_secs).into(),
            }
        })
        .collect();
    let bl: Vec<SharedString> = blacklist
        .iter()
        .map(|m| readable(m, "--"))
        .collect();
    ui.set_wifi_client_count(clients.len() as i32);
    ui.set_wifi_clients(Rc::new(VecModel::from(rows)).into());
    ui.set_wifi_blacklist(Rc::new(VecModel::from(bl)).into());
}

pub fn wifi_credentials(
    ui: &MainWindow,
    ssid: &str,
    passphrase: Option<&str>,
    band: WifiBand,
    channel: u16,
    bandwidth: WifiBandwidth,
) {
    let ssid_clean = readable(ssid, "MU5250");
    let band_str = match band {
        WifiBand::Ghz2_4 => "2.4 GHz",
        WifiBand::Ghz5 => "5 GHz",
    };
    let bw_mhz = match bandwidth {
        WifiBandwidth::Eht20 => 20,
        WifiBandwidth::Eht40 => 40,
        WifiBandwidth::Eht80 => 80,
        WifiBandwidth::Eht160 => 160,
    };
    let pass_str = passphrase.filter(|s| !s.is_empty());
    ui.set_qr_ssid(ssid_clean);
    ui.set_qr_band_info(format!("{band_str} · {bw_mhz} MHz · CH {channel}").into());
    ui.set_qr_has_pass(pass_str.is_some());
    ui.set_qr_passphrase(pass_str.map_or_else(SharedString::new, |p| readable(p, "")));
    ui.set_wifi_qr(graphics::render_wifi_qr(ssid, pass_str));
}

fn traffic_bar_percent(bytes: u64) -> i32 {
    if bytes == 0 {
        0
    } else {
        ((bytes as f64 / 50_000_000_000.0) * 100.0).clamp(12.0, 100.0) as i32
    }
}

pub fn traffic_totals(ui: &MainWindow, history: &TrafficHistory) {
    let total_bytes = history
        .total_rx_bytes
        .saturating_add(history.total_tx_bytes);
    let today_bytes = history
        .today_rx_bytes
        .saturating_add(history.today_tx_bytes);
    ui.set_total(format_bytes(total_bytes).into());
    ui.set_traffic_bar(traffic_bar_percent(total_bytes));
    ui.set_traffic_rx_total(format_bytes(history.total_rx_bytes).into());
    ui.set_traffic_tx_total(format_bytes(history.total_tx_bytes).into());
    ui.set_traffic_today(format_bytes(today_bytes).into());
}

pub fn traffic_history(ui: &MainWindow, history: &TrafficHistory, accent: [u8; 3]) {
    traffic_totals(ui, history);

    let mut ordered: Vec<&DailyTraffic> = history.daily.iter().collect();
    ordered.sort_by(|a, b| a.date.cmp(&b.date));
    if ordered.len() > 30 {
        ordered = ordered.split_off(ordered.len() - 30);
    }

    let peak_bytes = ordered
        .iter()
        .map(|d| d.rx_bytes.saturating_add(d.tx_bytes))
        .max()
        .unwrap_or(0);
    ui.set_traffic_peak(if ordered.is_empty() {
        "--".into()
    } else {
        format_bytes(peak_bytes).into()
    });
    ui.set_traffic_date_start(
        ordered
            .first()
            .map_or_else(SharedString::new, |d| readable(&d.date, "")),
    );
    ui.set_traffic_date_end(
        ordered
            .last()
            .map_or_else(SharedString::new, |d| readable(&d.date, "")),
    );
    ui.set_traffic_chart(graphics::render_traffic_chart(&history.daily, accent));
}

pub fn device_identity(ui: &MainWindow, identity: &DeviceIdentity, revealed: bool) {
    ui.set_id_model(readable(&identity.model, "MU5250"));
    ui.set_id_product_name(readable(&identity.product_name, "5G 移动热点"));
    ui.set_id_manufacturer(readable(&identity.manufacturer, "中兴通讯股份有限公司"));
    ui.set_id_os_version(readable(&identity.os_version, "MU5250 Spring"));
    ui.set_id_stock_version(
        identity
            .stock_version
            .as_deref()
            .map_or_else(|| "--".into(), |s| readable(s, "--")),
    );
    ui.set_id_rated_wh(readable(&identity.rated_wh, "38.32Wh"));
    ui.set_id_rated_detail(readable(&identity.rated_detail, "9800mAh · 3.91V"));
    ui.set_id_typical_capacity(readable(&identity.typical_capacity, "10000mAh"));

    let format_id = |opt: &Option<String>, is_mac: bool| -> SharedString {
        match opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => "--".into(),
            Some(raw) if revealed => readable(raw, "--"),
            Some(raw) if is_mac => readable(&mask_mac(raw), "--"),
            Some(raw) => readable(&mask_identifier(raw), "--"),
        }
    };
    ui.set_id_imei(format_id(&identity.imei, false));
    ui.set_id_iccid(format_id(&identity.iccid, false));
    ui.set_id_wifi_mac(format_id(&identity.wifi_mac, true));
    ui.set_id_serial(format_id(&identity.serial, false));
    ui.set_id_modem_fw(
        identity
            .modem_firmware
            .as_deref()
            .map_or_else(|| "--".into(), |s| readable(s, "--")),
    );
}

pub fn format_ambr_single(kbps: u64) -> String {
    if kbps < 1_000 {
        format!("{kbps}K")
    } else if kbps < 10_000_000 {
        if kbps.is_multiple_of(1_000) {
            format!("{}M", kbps / 1_000)
        } else {
            format!("{:.1}M", kbps as f64 / 1_000.0)
        }
    } else if kbps.is_multiple_of(1_000_000) {
        format!("{}G", kbps / 1_000_000)
    } else {
        format!("{:.1}G", kbps as f64 / 1_000_000.0)
    }
}

pub fn format_ambr(dl: Option<u64>, ul: Option<u64>) -> SharedString {
    match (dl, ul) {
        (Some(dl), Some(ul)) => {
            format!("下 {} / 上 {}", format_ambr_single(dl), format_ambr_single(ul)).into()
        }
        (Some(dl), None) => format!("下 {}", format_ambr_single(dl)).into(),
        (None, Some(ul)) => format!("上 {}", format_ambr_single(ul)).into(),
        (None, None) => "--".into(),
    }
}

fn format_signal_x10(value: Option<i16>, unit: &str) -> SharedString {
    value
        .map_or_else(
            || "--".to_owned(),
            |v| format!("{:.1} {unit}", v as f32 / 10.0),
        )
        .into()
}

fn format_signal_compact(value: Option<i16>) -> String {
    value.map_or_else(
        || "--".to_owned(),
        |v| {
            if v % 10 == 0 {
                format!("{}", v / 10)
            } else {
                format!("{:.1}", v as f32 / 10.0)
            }
        },
    )
}

pub fn hsr_mode_index(mode: HighSpeedRailMode) -> i32 {
    match mode {
        HighSpeedRailMode::Off => 0,
        HighSpeedRailMode::Auto => 1,
        HighSpeedRailMode::On => 2,
    }
}

pub fn hsr_status_label(mode: HighSpeedRailMode, active: bool, detected: bool) -> &'static str {
    match (mode, active, detected) {
        (HighSpeedRailMode::On, true, _) => "已生效 · 低中频防掉线",
        (HighSpeedRailMode::Auto, true, _) => "自动生效中",
        (HighSpeedRailMode::Auto, false, true) => "自动待命 · 专网已识别",
        (HighSpeedRailMode::Auto, false, false) => "自动待命",
        (HighSpeedRailMode::Off, false, true) => "已识别高铁专网",
        _ => "未开启",
    }
}

pub fn set_high_speed_rail(
    ui: &MainWindow,
    mode: HighSpeedRailMode,
    active: bool,
    detected: bool,
) {
    ui.set_hsr_mode(hsr_mode_index(mode));
    ui.set_hsr_active(active);
    ui.set_hst_detected(detected);
    ui.set_hsr_status_label(hsr_status_label(mode, active, detected).into());
}

pub fn telemetry(ui: &MainWindow, s: &TelemetrySnapshot) {
    telemetry_with_history_flag(ui, s, false);
}

pub fn telemetry_with_history_flag(
    ui: &MainWindow,
    s: &TelemetrySnapshot,
    has_history_total: bool,
) -> Vec<ApnChoice> {
    update_clock(ui);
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
    let roaming_active = s.modem.roaming == Some(true);
    ui.set_roaming_active(roaming_active);
    set_high_speed_rail(
        ui,
        s.modem.high_speed_rail_mode,
        s.modem.high_speed_rail,
        s.modem.hst_detected,
    );
    let apn_choices = set_apn_from_modem(ui, &s.modem);

    let cell = s.modem.primary.as_ref();
    let rat = cell.and_then(|c| c.rat);
    let has_ca = !s.modem.ca.is_empty();
    let is_nr = matches!(rat, Some(Rat::NrSa | Rat::NrNsa));
    let (badge, rat_paren, name, prefix) = match rat {
        Some(Rat::NrSa) => (if has_ca { "5G+" } else { "5G" }, "5G (SA)", "NR SA", "n"),
        Some(Rat::NrNsa) => (
            if has_ca { "5G+" } else { "5G" },
            "5G (NSA)",
            "NR NSA",
            "n",
        ),
        Some(Rat::Lte) => (if has_ca { "4G+" } else { "4G" }, "4G (LTE)", "LTE", "B"),
        None => ("--", "搜网中", "搜网中", ""),
    };
    let carrier = readable(s.modem.carrier.as_deref().unwrap_or_default(), "MU5250");
    ui.set_carrier(carrier.clone());
    ui.set_rat(badge.into());

    let band_num = cell.and_then(|c| c.band);
    let bw_khz = cell.and_then(|c| c.bandwidth_khz);
    let mut band = name.to_owned();
    if let Some(n) = band_num {
        band.push_str(&format!(" {prefix}{n}"));
    }
    if let Some(khz) = bw_khz {
        band.push_str(&format!(" · {} MHz", (khz as f64 / 1000.).round() as i64));
    }
    ui.set_band(band.into());

    let compact_rat_band = if rat.is_none() {
        "搜网中".to_owned()
    } else if roaming_active {
        format!("{badge} 漫游")
    } else if let Some(n) = band_num {
        format!("{badge} {prefix}{n}")
    } else {
        badge.to_owned()
    };
    ui.set_status_rat_band(compact_rat_band.into());

    let rsrp = cell.and_then(|c| c.rsrp_dbm_x10);
    let rsrq = cell.and_then(|c| c.rsrq_db_x10);
    let sinr = cell.and_then(|c| c.sinr_db_x10);
    let rssi = cell.and_then(|c| c.rssi_dbm_x10);
    ui.set_rsrp(format_signal_x10(rsrp, "dBm"));
    ui.set_rsrq(format_signal_x10(rsrq, "dB"));
    ui.set_sinr(format_signal_x10(sinr, "dB"));
    ui.set_rssi(format_signal_x10(rssi, "dBm"));
    ui.set_signal_bars(signal_bars(rsrp));

    // Carrier Aggregation summary & Cellular Detail fields
    let cc_count = if rat.is_some() {
        1 + s.modem.ca.len()
    } else {
        0
    };
    let total_bw_khz: u32 = bw_khz.unwrap_or(0)
        + s.modem
            .ca
            .iter()
            .filter_map(|c| c.bandwidth_khz)
            .sum::<u32>();
    let total_bw_mhz = (total_bw_khz as f64 / 1000.0).round() as u32;
    let primary_bw_mhz = bw_khz.map(|k| (k as f64 / 1000.0).round() as u32);

    ui.set_cell_ca_badge(if has_ca {
        format!("{cc_count}CC").into()
    } else {
        SharedString::new()
    });

    let cell_header = if rat.is_none() {
        "搜网中".to_owned()
    } else {
        let mut parts = vec![rat_paren.to_owned()];
        if let Some(n) = band_num {
            parts.push(format!("{prefix}{n}"));
        }
        if total_bw_mhz > 0 {
            parts.push(format!("{total_bw_mhz}MHz"));
        }
        parts.join(" · ")
    };
    ui.set_cell_header(cell_header.clone().into());

    let diag_cell_title = if rat.is_none() {
        "搜网中".to_owned()
    } else {
        let mut parts = vec![rat_paren.to_owned()];
        if let Some(n) = band_num {
            parts.push(format!("{prefix}{n}"));
        }
        if has_ca {
            if total_bw_mhz > 0 {
                parts.push(format!("{cc_count}CC {total_bw_mhz}MHz"));
            } else {
                parts.push(format!("{cc_count}CC"));
            }
        } else if let Some(mhz) = primary_bw_mhz {
            parts.push(format!("{mhz}MHz"));
        }
        parts.join(" · ")
    };
    ui.set_diag_cell_title(diag_cell_title.into());

    ui.set_diag_signal_line(
        format!(
            "RSRP {} · RSRQ {} · SINR {}",
            format_signal_compact(rsrp),
            format_signal_compact(rsrq),
            format_signal_compact(sinr)
        )
        .into(),
    );

    let pci_str = cell
        .and_then(|c| c.pci)
        .map_or_else(|| "--".to_owned(), |v| v.to_string());
    let stack_str = match (s.modem.ipv4.is_some(), s.modem.ipv6.is_some()) {
        (true, true) => " · v4/v6",
        (true, false) => " · v4",
        (false, true) => " · v6",
        (false, false) => "",
    };
    let has_ambr = s.modem.ambr_dl_kbps.is_some() || s.modem.ambr_ul_kbps.is_some();
    let cell_ambr = format_ambr(s.modem.ambr_dl_kbps, s.modem.ambr_ul_kbps);
    let qos_key = match rat {
        Some(Rat::NrSa | Rat::NrNsa) => "5QI",
        Some(Rat::Lte) => "QCI",
        None => "5QI / QCI",
    };
    let qos_tag = match rat {
        Some(Rat::Lte) => "QCI",
        _ => "5QI",
    };
    let hsr_suffix = if s.modem.high_speed_rail {
        " · 高铁生效"
    } else if s.modem.hst_detected {
        " · 高铁专网"
    } else {
        ""
    };
    let diag_meta_line = if !hsr_suffix.is_empty() {
        match s.modem.qos_5qi {
            Some(v) => format!("PCI {pci_str} · {carrier} · {qos_tag} {v}{hsr_suffix}"),
            None => format!("PCI {pci_str} · {carrier}{hsr_suffix}"),
        }
    } else {
        match (has_ambr, s.modem.qos_5qi) {
            (true, Some(v)) => format!("PCI {pci_str} · {carrier} · {qos_tag} {v}"),
            (true, None) => format!("PCI {pci_str} · {carrier}"),
            (false, Some(v)) => format!("PCI {pci_str} · {carrier} · {qos_tag} {v}{stack_str}"),
            (false, None) => format!("PCI {pci_str} · {carrier}{stack_str}"),
        }
    };
    ui.set_diag_meta_line(diag_meta_line.into());
    ui.set_diag_qos_line(if has_ambr {
        format!("签约 {cell_ambr}{stack_str}").into()
    } else {
        "点击查看蜂窝与载波详情".into()
    });
    ui.set_cell_ambr(cell_ambr);
    ui.set_cell_qos_key(qos_key.into());
    ui.set_cell_qos_val(
        s.modem
            .qos_5qi
            .map_or_else(|| "--".into(), |v| v.to_string().into()),
    );

    let plmn = s
        .modem
        .plmn
        .as_deref()
        .map(|p| readable(p, "--"))
        .unwrap_or_else(|| "--".into());
    let roam_word = if roaming_active { "漫游" } else { "本地" };
    ui.set_cell_operator_line(format!("{carrier} · PLMN {plmn} · {roam_word}").into());
    let sim_name = match s.modem.sim_slot.unwrap_or_default() {
        SimSlot::Slot1 => "SIM1",
        SimSlot::Slot2 => "SIM2",
    };
    let conn_word = if s.modem.connected {
        "已连接"
    } else {
        "未连接"
    };
    ui.set_cell_sim_line(format!("{sim_name} · {conn_word}").into());

    let band_detail = match (band_num, primary_bw_mhz) {
        (Some(n), Some(mhz)) => format!("{prefix}{n} · {mhz}MHz"),
        (Some(n), None) => format!("{prefix}{n}"),
        (None, Some(mhz)) => format!("{mhz}MHz"),
        (None, None) => "--".to_owned(),
    };
    ui.set_cell_band_detail(band_detail.into());
    ui.set_cell_pci(pci_str.into());
    ui.set_cell_arfcn(
        cell.and_then(|c| c.arfcn)
            .map_or_else(|| "--".into(), |v| v.to_string().into()),
    );
    ui.set_cell_id(
        s.modem
            .cell_id
            .map_or_else(|| "--".into(), |v| v.to_string().into()),
    );
    ui.set_cell_tac(
        s.modem
            .tac
            .map_or_else(|| "--".into(), |v| v.to_string().into()),
    );

    let ca_detail = if !has_ca {
        "单载波".to_owned()
    } else {
        let mut bands: Vec<String> = Vec::with_capacity(cc_count);
        if let Some(n) = band_num {
            bands.push(format!("{prefix}{n}"));
        }
        for scc in &s.modem.ca {
            let p = match scc.rat {
                Some(Rat::Lte) => "B",
                _ => "n",
            };
            if let Some(n) = scc.band {
                bands.push(format!("{p}{n}"));
            }
        }
        let tech = if is_nr { "NR" } else { "LTE" };
        if bands.is_empty() {
            format!("{tech} {cc_count}CC")
        } else {
            format!("{tech} {cc_count}CC · {}", bands.join("+"))
        }
    };
    ui.set_cell_ca_detail(ca_detail.into());

    // Speed & fallback session traffic total
    let speed = |bps: u64| -> SharedString { format!("{:.1}", bps as f64 / 1e6).into() };
    ui.set_down(speed(s.traffic.downlink_bps));
    ui.set_up(speed(s.traffic.uplink_bps));
    if !has_history_total {
        let bytes = s
            .traffic
            .downlink_bytes
            .saturating_add(s.traffic.uplink_bytes);
        ui.set_total(format_bytes(bytes).into());
        ui.set_traffic_bar(traffic_bar_percent(bytes));
        ui.set_traffic_rx_total(format_bytes(s.traffic.downlink_bytes).into());
        ui.set_traffic_tx_total(format_bytes(s.traffic.uplink_bytes).into());
    }

    // Battery & thermal
    let bat = &s.battery;
    let is_charging = battery_is_charging(bat.current_ma, bat.power_mw);
    let is_discharging = battery_is_discharging(bat.current_ma, bat.power_mw);
    set_battery(ui, bat.level_percent, bat.current_ma, bat.power_mw);
    ui.set_charge(bat.policy.map_or(-1, |p| p as i32));
    let charging_short = match bat.policy {
        Some(ChargePolicy::Bypass) => {
            if is_discharging {
                "电池供电"
            } else {
                "0mA直供"
            }
        }
        Some(ChargePolicy::Limited) => {
            if is_charging {
                "充电中"
            } else if is_discharging {
                "电池供电"
            } else {
                "80%旁路"
            }
        }
        _ => {
            if is_charging {
                "充电中"
            } else if is_discharging {
                "电池供电"
            } else if bat.level_percent == Some(100) {
                "已充满"
            } else {
                "待机"
            }
        }
    };
    ui.set_charging(charging_short.into());

    let power_detail = match bat.policy {
        Some(ChargePolicy::Bypass) => {
            if is_discharging {
                "0mA直供 · 电池供电"
            } else if is_charging {
                "0mA直供 · 保护充电"
            } else {
                "0mA直供 · 停充中"
            }
        }
        Some(ChargePolicy::Limited) => {
            if is_charging {
                "80%旁路 · 充电中"
            } else if is_discharging {
                "80%旁路 · 电池供电"
            } else {
                "80%旁路 · 停充中"
            }
        }
        Some(ChargePolicy::Normal) => {
            if is_charging {
                "正常满充 · 充电中"
            } else if is_discharging {
                "正常满充 · 电池供电"
            } else if bat.level_percent == Some(100) {
                "正常满充 · 已充满"
            } else {
                "正常满充 · 待机"
            }
        }
        None => charging_short,
    };
    ui.set_power_status_detail(power_detail.into());

    let ma_str = bat
        .current_ma
        .map_or_else(|| "-- mA".to_owned(), |v| format!("{v} mA"));
    let v_str = bat
        .voltage_mv
        .map_or_else(|| "-- V".to_owned(), |v| format!("{:.2} V", v as f64 / 1000.0));
    let w_str = bat
        .power_mw
        .map_or_else(|| "-- W".to_owned(), |v| format!("{:.2} W", (v as f64 / 1000.0).abs()));
    ui.set_power_elec_line(format!("{ma_str} · {v_str} · {w_str}").into());
    ui.set_battery_soh(
        bat.soh_percent
            .map_or_else(|| "--".into(), |v| format!("{v}%").into()),
    );
    ui.set_typec_attached(bat.typec_attached);
    ui.set_typec_role(match bat.typec_power_role {
        TypecPowerRole::None => 0,
        TypecPowerRole::Sink => 1,
        TypecPowerRole::Source => 2,
        TypecPowerRole::Unknown => 3,
    });
    ui.set_powerbank_enabled(bat.powerbank_enabled);
    ui.set_usb_attached(bat.usb_attached);
    ui.set_usb_mode(match bat.usb_mode {
        None => -1,
        Some(UsbMode::Auto) => 0,
        Some(UsbMode::Rndis) => 1,
        Some(UsbMode::Charging) => 2,
        Some(UsbMode::Debug) => 3,
    });
    ui.set_cycle_text(
        bat.cycle_count
            .map_or_else(|| "--".into(), |c| format!("{c} 次").into()),
    );

    // Hardware resources
    ui.set_cpu_freq_text(format_cpu_freq(s.system.cpu_freq_khz));
    if let Some(usage) = s.system.cpu_usage_percent {
        let clamped = usage.min(100);
        ui.set_cpu_usage_pct(i32::from(clamped));
        ui.set_cpu_usage_text(format!("{clamped}%").into());
    } else {
        ui.set_cpu_usage_pct(0);
        ui.set_cpu_usage_text("--".into());
    }
    ui.set_cpu_gov(
        s.system
            .cpu_governor
            .as_deref()
            .filter(|g| !g.trim().is_empty())
            .map_or_else(|| "--".into(), |g| readable(g, "--")),
    );
    match (s.system.memory_total_bytes, s.system.memory_available_bytes) {
        (Some(total), Some(avail)) if total > 0 => {
            let used = total.saturating_sub(avail);
            let (pct, text) = format_usage_ratio(used, total);
            ui.set_mem_usage_pct(pct);
            ui.set_mem_usage_text(text);
        }
        _ => {
            ui.set_mem_usage_pct(0);
            ui.set_mem_usage_text("--".into());
        }
    }
    match (s.system.data_total_bytes, s.system.data_used_bytes) {
        (Some(total), Some(used)) if total > 0 => {
            let (_, text) = format_usage_ratio(used, total);
            ui.set_data_usage_text(text);
        }
        _ => {
            ui.set_data_usage_text("--".into());
        }
    }

    let bat_mc = s.thermal.battery_mc.or(s.battery.temperature_mc);
    let cpu_mc = s.thermal.cpu_mc;
    let modem_mc = s.thermal.modem_mc;
    let fmt_deg = |mc: Option<i32>| -> String {
        mc.map_or_else(
            || "--°".to_owned(),
            |v| format!("{:.0}°", v as f32 / 1000.0),
        )
    };
    let primary_temp = bat_mc.or(modem_mc);
    let thermal_line = match (primary_temp, cpu_mc) {
        (Some(b), Some(c)) => format!("{:.0}° · CPU {:.0}°", b as f32 / 1000.0, c as f32 / 1000.0),
        (None, Some(c)) => format!("CPU {:.0}°", c as f32 / 1000.0),
        (Some(b), None) => format!("电池 {:.0}°", b as f32 / 1000.0),
        (None, None) => "--° · CPU --°".to_owned(),
    };
    ui.set_thermal_line(thermal_line.into());
    ui.set_thermal_detail(
        format!(
            "电池 {} · CPU {} · 基带 {}",
            fmt_deg(bat_mc),
            fmt_deg(cpu_mc),
            fmt_deg(modem_mc)
        )
        .into(),
    );
    let max_temp_mc = [bat_mc, cpu_mc, modem_mc, s.thermal.pmic_mc]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0);
    let throttled = max_temp_mc >= 65_000;
    ui.set_thermal_throttled(throttled);
    ui.set_thermal_status(if throttled {
        "温控状态：温控降频保护中".into()
    } else {
        "温控状态：正常（未限流）".into()
    });

    // Wi-Fi state, clients & blacklist
    ui.set_wifi(s.wifi.enabled);
    ui.set_wifi_ssid(readable(
        s.wifi.ssid.as_deref().unwrap_or_default(),
        "MU5250",
    ));
    let band_label = match s.wifi.band.unwrap_or(WifiBand::Ghz5) {
        WifiBand::Ghz2_4 => "2.4 GHz",
        WifiBand::Ghz5 => "5 GHz",
    };
    ui.set_wifi_band_label(band_label.into());
    let ch = s.wifi.channel.unwrap_or(149);
    ui.set_wifi_channel(ch as i32);
    let bw_mhz = match s.wifi.bandwidth.unwrap_or(WifiBandwidth::Eht80) {
        WifiBandwidth::Eht20 => 20,
        WifiBandwidth::Eht40 => 40,
        WifiBandwidth::Eht80 => 80,
        WifiBandwidth::Eht160 => 160,
    };
    ui.set_wifi_bw_mhz(bw_mhz);
    let mut radio = String::new();
    if let Some(c) = s.wifi.channel {
        radio.push_str(&format!("CH {c}"));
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
    wifi_clients(ui, &s.wifi.clients, &s.wifi.blacklist);

    // Proxy
    let has_proxy = s.proxy.running
        || s.proxy.configured
        || s.proxy.engine.is_some()
        || s.proxy.mode.is_some();
    ui.set_has_proxy(has_proxy);
    ui.set_proxy_running(s.proxy.running);
    ui.set_proxy_engine_label(proxy_engine_label(s.proxy.engine.unwrap_or_default()).into());
    ui.set_proxy(s.proxy.mode.map_or(-1, |m| m as i32));
    let proxy_info = match (s.proxy.running, s.proxy.mode) {
        (false, _) => "已停止",
        (true, Some(mode)) => proxy_mode_label(mode),
        (true, None) => "运行中",
    };
    ui.set_proxy_info(proxy_info.into());
    let current_node = if s.proxy.running {
        s.proxy
            .current_node
            .as_deref()
            .map(|n| readable(n, ""))
            .unwrap_or_default()
    } else {
        SharedString::new()
    };
    ui.set_proxy_current_node(current_node);

    // SIM / eSIM / Boot mode
    let esim_name = s.modem.active_esim_profile.as_deref().unwrap_or_default();
    let esim_display = readable(esim_name, "--");
    let has_esim = !esim_name.trim().is_empty();
    ui.set_esim(esim_display);
    ui.set_has_esim(has_esim);
    ui.set_sim_summary(sim_summary(
        s.modem.sim_slot.unwrap_or_default(),
        s.modem.carrier.as_deref(),
        None,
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

    // Home status card subtitle
    let subtitle = if !s.modem.connected {
        format!("{carrier} · 正在搜网或等待拨号")
    } else if s.modem.ipv4.is_some() && s.modem.ipv6.is_some() && rat.is_none() {
        if !hsr_suffix.is_empty() {
            format!("{carrier}{hsr_suffix}")
        } else {
            format!("{carrier} · 双栈硬件加速运行稳定")
        }
    } else if rat.is_some() {
        let mut detail = format!("{carrier} · {badge}");
        if let Some(n) = band_num {
            detail.push_str(&format!(" {prefix}{n}"));
        }
        if !hsr_suffix.is_empty() {
            detail.push_str(hsr_suffix);
        } else if has_ca {
            detail.push_str(&format!(" · {cc_count}CC"));
        } else if s.modem.ipv4.is_some() && s.modem.ipv6.is_some() {
            detail.push_str(" · 双栈稳定运行");
        } else if let Some(mhz) = primary_bw_mhz {
            detail.push_str(&format!(" · {mhz}MHz"));
        }
        detail
    } else if !hsr_suffix.is_empty() {
        format!("{carrier}{hsr_suffix}")
    } else {
        format!("{carrier} · 双栈硬件加速运行稳定")
    };
    ui.set_status_subtitle(subtitle.into());
    sync_status_title(ui);
    apn_choices
}

pub fn proxy_engine_label(engine: ProxyEngine) -> &'static str {
    match engine {
        ProxyEngine::Mihomo => "Mihomo",
        ProxyEngine::SingBox => "sing-box",
    }
}

pub fn proxy_mode_label(mode: ProxyMode) -> &'static str {
    match mode {
        ProxyMode::Direct => "直连",
        ProxyMode::Rule => "规则",
        ProxyMode::Global => "全局",
    }
}

#[cfg(any(test, target_os = "linux"))]
pub fn proxy_group_kind_label(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "selector" => "手动选择",
        "urltest" | "url-test" => "自动测速",
        "fallback" => "故障转移",
        "loadbalance" | "load-balance" => "负载均衡",
        "relay" => "链式代理",
        _ => "策略组",
    }
}

#[cfg(any(test, target_os = "linux"))]
pub fn is_proxy_node_testable(node: &ProxyNodeItem) -> bool {
    let kind = node.kind.trim().to_ascii_lowercase();
    let name = node.name.trim();
    !matches!(
        kind.as_str(),
        "direct" | "reject" | "rejectdrop" | "pass" | "compatible"
    ) && !name.eq_ignore_ascii_case("DIRECT")
        && !name.eq_ignore_ascii_case("REJECT")
        && !name.eq_ignore_ascii_case("PASS")
}

#[cfg(any(test, target_os = "linux"))]
pub fn proxy_node_kind_badge(kind: &str) -> SharedString {
    match kind.trim().to_ascii_lowercase().as_str() {
        "" => SharedString::new(),
        "direct" => "直连".into(),
        "reject" | "rejectdrop" => "拒绝".into(),
        "pass" => "放行".into(),
        "compatible" => "兼容".into(),
        "selector" => "策略组".into(),
        "urltest" | "url-test" => "自动".into(),
        "fallback" => "回退".into(),
        "loadbalance" | "load-balance" => "均衡".into(),
        "shadowsocks" | "ss" => "SS".into(),
        "shadowsocksr" | "ssr" => "SSR".into(),
        "vmess" => "VMess".into(),
        "vless" => "VLESS".into(),
        "trojan" => "Trojan".into(),
        "hysteria" => "Hy".into(),
        "hysteria2" => "Hy2".into(),
        "tuic" => "TUIC".into(),
        "wireguard" => "WG".into(),
        "anytls" => "AnyTLS".into(),
        "socks5" => "SOCKS".into(),
        "http" => "HTTP".into(),
        "relay" => "中继".into(),
        other => {
            let clean = readable(other, "");
            let short: String = clean.chars().take(6).collect();
            short.into()
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
pub fn proxy_groups(
    ui: &MainWindow,
    groups: &[ProxyGroupInfo],
    selected: usize,
    timeouts: &HashSet<(String, String)>,
) {
    if groups.is_empty() {
        ui.set_proxy_groups(Rc::new(VecModel::<ProxyGroupRow>::default()).into());
        ui.set_proxy_group_selected(0);
        ui.set_proxy_group_meta(SharedString::new());
        ui.set_proxy_group_now(SharedString::new());
        ui.set_proxy_group_selectable(false);
        ui.set_proxy_nodes(Rc::new(VecModel::<ProxyNodeRow>::default()).into());
        return;
    }

    let sel = selected.min(groups.len() - 1);
    let group_rows: Vec<ProxyGroupRow> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let fallback = format!("策略组 {}", i + 1);
            ProxyGroupRow {
                label: readable(&g.name, &fallback),
                selected: i == sel,
            }
        })
        .collect();

    let current = &groups[sel];
    let kind_label = proxy_group_kind_label(&current.kind);
    let meta = format!("{kind_label} · {} 节点", current.nodes.len());
    let now_label = current
        .now
        .as_deref()
        .map(|n| readable(n, ""))
        .unwrap_or_default();

    let node_rows: Vec<ProxyNodeRow> = current
        .nodes
        .iter()
        .enumerate()
        .map(|(i, node)| {
            let fallback = format!("节点 {}", i + 1);
            let is_selected = current.now.as_deref() == Some(node.name.as_str());
            let is_timeout = timeouts.contains(&(current.name.clone(), node.name.clone()));
            let (badge, badge_tone) = match node.delay_ms {
                Some(ms) if ms > 0 => {
                    let tone = if ms < 150 {
                        1
                    } else if ms <= 400 {
                        2
                    } else {
                        3
                    };
                    (SharedString::from(format!("{ms}ms")), tone)
                }
                _ if is_timeout => (SharedString::from("超时"), 3),
                _ => (proxy_node_kind_badge(&node.kind), 0),
            };
            ProxyNodeRow {
                label: readable(&node.name, &fallback),
                selected: is_selected,
                badge,
                badge_tone,
            }
        })
        .collect();

    ui.set_proxy_groups(Rc::new(VecModel::from(group_rows)).into());
    ui.set_proxy_group_selected(sel as i32);
    ui.set_proxy_group_meta(meta.into());
    ui.set_proxy_group_now(now_label);
    ui.set_proxy_group_selectable(current.selectable);
    ui.set_proxy_nodes(Rc::new(VecModel::from(node_rows)).into());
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
    let theme = wallpaper::apply(ui, 0);
    let mut s = TelemetrySnapshot::default();
    s.modem.connected = true;
    s.modem.carrier = Some("中国联通".into());
    s.modem.plmn = Some("460-01".into());
    s.modem.cell_id = Some(148_291_073);
    s.modem.tac = Some(24_810);
    s.modem.apn = Some("3gnet".into());
    s.modem.qos_5qi = Some(8);
    s.modem.ambr_dl_kbps = Some(500_000);
    s.modem.ambr_ul_kbps = Some(100_000);
    s.modem.roaming_enabled = true;
    s.modem.roaming = Some(false);
    s.modem.ipv4 = Some("100.64.12.88".parse().unwrap());
    s.modem.ipv6 = Some("2408:8207::1".parse().unwrap());
    s.modem.sim_slot = Some(SimSlot::Slot1);
    s.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100_000),
        pci: Some(282),
        arfcn: Some(627_264),
        rsrp_dbm_x10: Some(-840),
        rsrq_db_x10: Some(-100),
        sinr_db_x10: Some(185),
        rssi_dbm_x10: Some(-560),
    });
    s.modem.ca = vec![CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(41),
        bandwidth_khz: Some(100_000),
        pci: Some(282),
        arfcn: Some(504_990),
        ..Default::default()
    }];
    s.traffic.downlink_bps = 284_400_000;
    s.traffic.uplink_bps = 40_000_000;
    s.traffic.downlink_bytes = 36_800_000_000;
    s.traffic.uplink_bytes = 6_400_000_000;
    s.battery.level_percent = Some(82);
    s.battery.voltage_mv = Some(3910);
    s.battery.current_ma = Some(-18);
    s.battery.power_mw = Some(-70);
    s.battery.soh_percent = Some(100);
    s.battery.policy = Some(ChargePolicy::Limited);
    s.battery.cycle_count = Some(10);
    s.battery.typec_attached = true;
    s.battery.typec_power_role = TypecPowerRole::Sink;
    s.battery.powerbank_enabled = false;
    s.battery.usb_attached = true;
    s.battery.usb_mode = Some(UsbMode::Auto);
    s.thermal.battery_mc = Some(33_000);
    s.thermal.cpu_mc = Some(41_000);
    s.thermal.modem_mc = Some(39_000);
    s.system.cpu_usage_percent = Some(24);
    s.system.cpu_freq_khz = Some(1_651_200);
    s.system.cpu_governor = Some("schedutil".into());
    s.system.memory_total_bytes = Some(1_717_986_918);
    s.system.memory_available_bytes = Some(1_458_986_918);
    s.system.data_total_bytes = Some(1_932_735_283);
    s.system.data_used_bytes = Some(105_906_176);
    s.wifi.enabled = true;
    s.wifi.ssid = Some("MU5250_5G".into());
    s.wifi.band = Some(WifiBand::Ghz5);
    s.wifi.channel = Some(149);
    s.wifi.bandwidth = Some(WifiBandwidth::Eht80);
    s.wifi.clients = vec![
        WifiClient {
            mac: "02:aa:bb:01:23:45".into(),
            hostname: Some("MacBook-Pro".into()),
            ipv4: Some("192.168.0.102".parse().unwrap()),
            ipv6: Vec::new(),
            rssi_dbm: Some(-48),
            connected_secs: Some(5420),
        },
        WifiClient {
            mac: "02:cc:dd:09:87:65".into(),
            hostname: Some("iPhone-16".into()),
            ipv4: Some("192.168.0.105".parse().unwrap()),
            ipv6: Vec::new(),
            rssi_dbm: Some(-56),
            connected_secs: Some(1860),
        },
        WifiClient {
            mac: "02:ee:ff:11:22:33".into(),
            hostname: Some("iPad-Air".into()),
            ipv4: Some("192.168.0.108".parse().unwrap()),
            ipv6: Vec::new(),
            rssi_dbm: Some(-61),
            connected_secs: Some(640),
        },
    ];
    s.wifi.blacklist = vec!["02:de:ad:be:ef:01".into()];
    s.proxy.running = false;
    s.system.boot_mode = RunningMode::Custom;
    ui.set_online(true);
    telemetry(ui, &s);
    ui.set_clock("09:41".into());

    // Sample QR code
    wifi_credentials(
        ui,
        "MU5250_5G",
        Some("mu5250-spring"),
        WifiBand::Ghz5,
        149,
        WifiBandwidth::Eht80,
    );

    // Sample 14-day traffic history
    let daily: Vec<DailyTraffic> = [
        ("2026-12-10", 1_400_000_000u64, 210_000_000u64),
        ("2026-12-11", 2_100_000_000, 320_000_000),
        ("2026-12-12", 1_850_000_000, 290_000_000),
        ("2026-12-13", 3_200_000_000, 510_000_000),
        ("2026-12-14", 2_750_000_000, 440_000_000),
        ("2026-12-15", 1_600_000_000, 260_000_000),
        ("2026-12-16", 2_900_000_000, 480_000_000),
        ("2026-12-17", 4_100_000_000, 620_000_000),
        ("2026-12-18", 3_450_000_000, 530_000_000),
        ("2026-12-19", 2_300_000_000, 390_000_000),
        ("2026-12-20", 3_800_000_000, 610_000_000),
        ("2026-12-21", 2_600_000_000, 420_000_000),
        ("2026-12-22", 2_950_000_000, 510_000_000),
        ("2026-12-23", 1_800_000_000, 300_000_000),
    ]
    .into_iter()
    .map(|(date, rx, tx)| DailyTraffic {
        date: date.into(),
        rx_bytes: rx,
        tx_bytes: tx,
    })
    .collect();
    traffic_history(
        ui,
        &TrafficHistory {
            total_rx_bytes: 36_800_000_000,
            total_tx_bytes: 6_400_000_000,
            today_rx_bytes: 1_800_000_000,
            today_tx_bytes: 300_000_000,
            daily,
        },
        theme.accent,
    );

    // Sample Device Identity
    device_identity(
        ui,
        &DeviceIdentity {
            model: "MU5250".into(),
            product_name: "5G 移动热点".into(),
            manufacturer: "中兴通讯股份有限公司".into(),
            imei: Some("866012345674890".into()),
            serial: Some("ZTEU60PRO2026001".into()),
            iccid: Some("89860123456789080001".into()),
            wifi_mac: Some("02:aa:bb:01:23:45".into()),
            modem_firmware: Some("SDX75_B31_R01".into()),
            stock_version: Some("BD_MU5250V1.0.0B31".into()),
            os_version: "MU5250 Spring".into(),
            rated_wh: "38.32Wh".into(),
            rated_detail: "9800mAh · 3.91V".into(),
            typical_capacity: "10000mAh".into(),
        },
        false,
    );

    let mut wave = wallpaper::WaveformHistory::default();
    for v in [
        180.0, 210.0, 195.0, 240.0, 260.0, 250.0, 275.0, 290.0, 270.0, 285.0, 310.0, 295.0, 265.0,
        280.0, 305.0, 290.0, 278.0, 296.0, 315.0, 302.0, 288.0, 294.0, 298.0, 284.4,
    ] {
        wave.push(v);
    }
    ui.set_waveform(wave.render(theme.accent));

    let items: Vec<_> = ["漫游 5G", "流量副卡", "工作号码"]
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
                slot: SimSlot::Slot1,
                direction: SmsDirection::Incoming,
                number: "10010".into(),
                text: "【中国联通】您的本月剩余高速流量为 38.2 GB，请放心使用。".into(),
                timestamp_ms: Some(1_766_420_000_000),
                read: false,
            },
            SmsMessage {
                id: 1,
                slot: SimSlot::Slot1,
                direction: SmsDirection::Incoming,
                number: "10690000".into(),
                text: "验证码：839201，5分钟内有效，请勿向他人泄露。".into(),
                timestamp_ms: Some(1_766_410_000_000),
                read: true,
            },
        ],
    );
    ui.set_has_slot2(false);
    ui.set_network(0);
    ui.set_bands(0);
    ui.set_slot(1);
    ui.set_progress(80);
    ui.set_phase(0.48);
}

#[test]
fn sms_time_and_clock_follow_the_network_timezone_across_midnight() {
    let timestamp_secs = 1_704_038_400; // 2023-12-31 16:00 UTC
    let timestamp_ms = Some((timestamp_secs as u64) * 1000);
    for (zone, expected_sms, expected_hm) in [
        ("CST-8\n", "01-01 00:00", "00:00"),
        ("UTC-9", "01-01 01:00", "01:00"),
        ("UTC-5:30", "12-31 21:30", "21:30"),
        ("UTC-5:45", "12-31 21:45", "21:45"),
        ("UTC+8", "12-31 08:00", "08:00"),
        ("UTC0", "12-31 16:00", "16:00"),
    ] {
        let offset = posix_offset_seconds(zone).unwrap();
        assert_eq!(
            format_sms_time(timestamp_ms, Some(offset)).as_str(),
            expected_sms
        );
        assert_eq!(
            format_clock_hm(timestamp_secs, Some(offset)).as_str(),
            expected_hm
        );
    }
    assert_eq!(posix_offset_seconds("UTC-5:60"), None);
    assert_eq!(posix_offset_seconds("Europe/London"), None);
    assert!(format_sms_time(None, Some(0)).is_empty());
}
