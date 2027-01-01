//! 设备配置。读取部分 TOML 时按节补全默认值，保存时同目录原子替换。

use crate::{esim::SimSlot, SecretString};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{fs, io::Write, net::Ipv4Addr, path::Path};
use tempfile::NamedTempFile;
use thiserror::Error;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    pub modem: ModemConfig,
    pub wifi: WifiConfig,
    pub lan: LanConfig,
    pub power: PowerConfig,
    pub screen: ScreenConfig,
    pub proxy: ProxyConfig,
    pub esim: EsimConfig,
    pub boot: BootConfig,
    #[serde(default)]
    pub sms_forward: SmsForwardConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SmsForwardConfig {
    pub enabled: bool,
    pub sendkey: Option<SecretString>,
    pub tags: Vec<String>,
    pub noip: bool,
}

impl Default for SmsForwardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sendkey: None,
            tags: vec!["MU5250".into(), "短信".into()],
            noip: false,
        }
    }
}

pub fn parse_serverchan_max_uid(key: &str) -> Result<&str, ConfigError> {
    let invalid =
        || ConfigError::Invalid("Server酱 Max SendKey 格式须为 scx-数字UID-16至64位字母数字密钥");
    let (uid, secret) = key
        .strip_prefix("scx-")
        .and_then(|s| s.split_once('-'))
        .ok_or_else(invalid)?;
    if !(1..=20).contains(&uid.len())
        || !uid.bytes().all(|c| c.is_ascii_digit())
        || !(16..=64).contains(&secret.len())
        || !secret.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(invalid());
    }
    Ok(uid)
}

pub fn mask_serverchan_key(key: &str) -> String {
    match parse_serverchan_max_uid(key) {
        Ok(uid) => format!("scx-{uid}-****{}", &key[key.len() - 4..]),
        Err(_) => "****".into(),
    }
}

impl SmsForwardConfig {
    pub fn key(&self) -> Option<&str> {
        self.sendkey
            .as_ref()
            .map(SecretString::expose)
            .filter(|key| !key.is_empty())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(key) = self.key() {
            parse_serverchan_max_uid(key)?;
            if self.tags.iter().any(|tag| tag.contains(key)) {
                return Err(ConfigError::Invalid("转发标签不能包含 SendKey"));
            }
        } else if self.enabled {
            return Err(ConfigError::Invalid(
                "启用短信转发需要配置 Server酱 Max SendKey",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    Auto,
    #[serde(rename = "4g")]
    LteOnly,
    #[serde(rename = "5g")]
    NrOnly,
    #[serde(rename = "prefer_5g")]
    Prefer5g,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighSpeedRailMode {
    #[default]
    Off,
    Auto,
    On,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BandSelection {
    /// 每种制式的空列表代表该制式不限频段。
    pub lte: Vec<u16>,
    pub nr: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApnAuth {
    #[default]
    None,
    Pap,
    Chap,
    Both,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApnIpType {
    #[default]
    Ipv4v6,
    Ipv4,
    Ipv6,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApnProfile {
    pub id: String,
    pub name: String,
    pub apn: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<SecretString>,
    #[serde(default)]
    pub auth: ApnAuth,
    #[serde(default)]
    pub ip_type: ApnIpType,
}

pub(crate) fn valid_apn(apn: &str) -> bool {
    (1..=64).contains(&apn.len()) && apn.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn valid_apn_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn valid_apn_credential(value: &str) -> bool {
    (1..=64).contains(&value.len()) && value.bytes().all(|b| (b' '..=b'~').contains(&b))
}

impl ApnProfile {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !valid_apn_id(&self.id) {
            return Err(ConfigError::Invalid("APN 配置 ID 无效"));
        }
        if self.name.trim().is_empty()
            || self.name.chars().count() > 48
            || self.name.contains(char::is_control)
        {
            return Err(ConfigError::Invalid("APN 配置名称无效"));
        }
        if !valid_apn(&self.apn) {
            return Err(ConfigError::Invalid(
                "APN 须为 1 至 64 个可打印的非空白 ASCII 字符",
            ));
        }
        if self
            .username
            .as_deref()
            .is_some_and(|u| !valid_apn_credential(u))
            || self
                .password
                .as_ref()
                .is_some_and(|p| !valid_apn_credential(p.expose()))
        {
            return Err(ConfigError::Invalid(
                "APN 用户名和密码须为 1 至 64 个可打印 ASCII 字符",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModemConfig {
    pub network_mode: NetworkMode,
    pub apn: Option<String>,
    #[serde(default)]
    pub active_apn_id: Option<String>,
    #[serde(default)]
    pub apn_profiles: Vec<ApnProfile>,
    pub bands: BandSelection,
    pub roaming: bool,
    #[serde(default)]
    pub high_speed_rail: HighSpeedRailMode,
}

impl ModemConfig {
    pub const MAX_APN_PROFILES: usize = 32;

    pub fn active_apn_profile(&self) -> Option<&ApnProfile> {
        let id = self.active_apn_id.as_deref()?;
        self.apn_profiles.iter().find(|p| p.id == id)
    }

    pub fn effective_apn(&self) -> Option<&str> {
        self.active_apn_profile()
            .map(|p| p.apn.as_str())
            .or(self.apn.as_deref())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.apn.as_deref().is_some_and(|s| !valid_apn(s)) {
            return Err(ConfigError::Invalid(
                "APN 须为 1 至 64 个可打印的非空白 ASCII 字符",
            ));
        }
        if self.apn_profiles.len() > Self::MAX_APN_PROFILES {
            return Err(ConfigError::Invalid("最多保存 32 条 APN 配置"));
        }
        for (i, profile) in self.apn_profiles.iter().enumerate() {
            profile.validate()?;
            if self.apn_profiles[..i].iter().any(|p| p.id == profile.id) {
                return Err(ConfigError::Invalid("APN 配置 ID 重复"));
            }
        }
        if self.active_apn_id.is_some() && self.active_apn_profile().is_none() {
            return Err(ConfigError::Invalid("未找到该 APN 配置"));
        }
        if self.bands.lte.contains(&0) || self.bands.nr.contains(&0) {
            return Err(ConfigError::Invalid("频段编号须大于零"));
        }
        Ok(())
    }

    pub const HSR_LTE_BANDS: &'static [u16] = &[1, 3, 8, 28];
    pub const HSR_NR_BANDS: &'static [u16] = &[1, 3, 8, 28];

    pub fn effective_network_mode(&self, hsr_active: bool) -> NetworkMode {
        if hsr_active {
            NetworkMode::Auto
        } else {
            self.network_mode
        }
    }

    pub fn effective_bands(&self, hsr_active: bool) -> BandSelection {
        if hsr_active {
            BandSelection {
                lte: Self::HSR_LTE_BANDS.to_vec(),
                nr: Self::HSR_NR_BANDS.to_vec(),
            }
        } else {
            self.bands.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WifiBand {
    #[serde(rename = "2.4ghz")]
    Ghz2_4,
    #[serde(rename = "5ghz")]
    Ghz5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WifiBandwidth {
    Eht20,
    Eht40,
    Eht80,
    Eht160,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WifiConfig {
    pub enabled: bool,
    pub ssid: String,
    /// 未指定时沿用设备已有凭据。
    pub passphrase: Option<SecretString>,
    pub band: WifiBand,
    pub channel: u16,
    pub bandwidth: WifiBandwidth,
    #[serde(default)]
    pub blacklist: Vec<String>,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ssid: "MU5250".into(),
            passphrase: None,
            band: WifiBand::Ghz5,
            channel: 149,
            bandwidth: WifiBandwidth::Eht80,
            blacklist: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanConfig {
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub dhcp_enabled: bool,
}

impl Default for LanConfig {
    fn default() -> Self {
        Self {
            address: Ipv4Addr::new(192, 168, 0, 1),
            prefix_len: 24,
            dhcp_enabled: true,
        }
    }
}

/// IPC 与 TOML 的策略编号。sys 层负责转换成对应固件的 sysfs 写入顺序。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum ChargePolicy {
    #[default]
    Normal = 0,
    Limited = 1,
    Bypass = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbMode {
    Auto,
    Rndis,
    Charging,
    Debug,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PowerConfig {
    pub policy: ChargePolicy,
    #[serde(default)]
    pub powerbank_enabled: bool,
    /// 未指定时保留开机时的 USB Gadget。
    #[serde(default)]
    pub usb_mode: Option<UsbMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenConfig {
    pub brightness_percent: u8,
    pub timeout_secs: u32,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        Self {
            brightness_percent: 60,
            timeout_secs: 30,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyEngine {
    #[default]
    Mihomo,
    SingBox,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    Direct,
    #[default]
    Rule,
    Global,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub engine: ProxyEngine,
    pub mode: ProxyMode,
    pub config_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_url: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_updated_at: Option<u64>,
}

pub fn mask_subscription_url(url: &str) -> String {
    let url = url.split('#').next().unwrap_or_default();
    let (base, query) = url
        .split_once('?')
        .map_or((url, ""), |(base, _)| (base, "?***"));
    let Some((scheme, rest)) = base.split_once("://") else {
        return "***".into();
    };
    let mut segments = rest.split('/');
    let host = segments
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    let mut masked = format!("{scheme}://{host}");
    for segment in segments {
        masked.push('/');
        if segment.chars().nth(16).is_some() {
            masked.extend(segment.chars().take(8));
            masked.push_str("***");
        } else {
            masked.push_str(segment);
        }
    }
    masked.push_str(query);
    masked
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EsimConfig {
    pub preferred_slot: SimSlot,
    pub auto_report_notifications: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    #[default]
    Stock,
    Once,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BootConfig {
    pub mode: BootMode,
    pub watchdog_secs: u16,
    pub strike_limit: u8,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            mode: BootMode::Stock,
            watchdog_secs: 90,
            strike_limit: 2,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("读写配置失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("TOML 解析失败：{0}")]
    Decode(#[from] toml::de::Error),
    #[error("TOML 解析失败，请检查第 {0} 行")]
    DecodePrivate(usize),
    #[error("TOML 编码失败：{0}")]
    Encode(#[from] toml::ser::Error),
    #[error("配置值无效：{0}")]
    Invalid(&'static str),
}

pub fn valid_mac(mac: &str) -> bool {
    mac.len() == 17
        && mac != "00:00:00:00:00:00"
        && mac
            .split(':')
            .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl WifiConfig {
    pub fn set_blocked(&mut self, mac: &str, blocked: bool) -> Result<(), ConfigError> {
        if !valid_mac(mac) {
            return Err(ConfigError::Invalid("无效的 Wi-Fi 客户端 MAC 地址"));
        }
        if blocked {
            if !self.blacklist.iter().any(|m| m.eq_ignore_ascii_case(mac)) {
                self.blacklist.push(mac.to_ascii_lowercase());
            }
        } else {
            self.blacklist.retain(|m| !m.eq_ignore_ascii_case(mac));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.blacklist.iter().any(|mac| !valid_mac(mac)) {
            return Err(ConfigError::Invalid("Wi-Fi 黑名单中存在无效 MAC 地址"));
        }
        if !(1..=32).contains(&self.ssid.len()) || self.ssid.contains(['\0', '\r', '\n']) {
            return Err(ConfigError::Invalid(
                "SSID 须为 1 至 32 字节且不含 NUL 或换行",
            ));
        }
        if let Some(secret) = &self.passphrase {
            let key = secret.expose();
            if !(8..=63).contains(&key.len()) || key.contains(['\0', '\r', '\n']) {
                return Err(ConfigError::Invalid(
                    "Wi-Fi 口令须为 8 至 63 字节且不含 NUL 或换行",
                ));
            }
        }
        let valid = match self.band {
            WifiBand::Ghz2_4 => {
                (1..=14).contains(&self.channel)
                    && matches!(self.bandwidth, WifiBandwidth::Eht20 | WifiBandwidth::Eht40)
            }
            WifiBand::Ghz5 => (32..=177).contains(&self.channel),
        };
        if !valid {
            return Err(ConfigError::Invalid("Wi-Fi 信道或带宽与频段不匹配"));
        }
        Ok(())
    }
}

impl AppConfig {
    pub fn redacted(&self) -> Self {
        let mut config = self.clone();
        for profile in &mut config.modem.apn_profiles {
            profile.password = None;
        }
        config.wifi.passphrase = None;
        config.sms_forward.sendkey = None;
        config.proxy.subscription_url = None;
        config
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.modem.validate()?;
        self.wifi.validate()?;
        self.sms_forward.validate()?;
        let lan = &self.lan;
        if !(1..=30).contains(&lan.prefix_len) {
            return Err(ConfigError::Invalid("LAN 前缀长度须为 1 至 30"));
        }
        let ip = lan.address;
        let host_mask = u32::MAX >> lan.prefix_len;
        let host = u32::from(ip) & host_mask;
        if ip.is_loopback()
            || ip.is_multicast()
            || ip.is_unspecified()
            || ip.is_broadcast()
            || host == 0
            || host == host_mask
        {
            return Err(ConfigError::Invalid("LAN 地址须为子网内有效单播主机地址"));
        }
        if self.screen.brightness_percent > 100 {
            return Err(ConfigError::Invalid("亮度百分比超出 0 至 100"));
        }
        if self.boot.watchdog_secs == 0 || self.boot.strike_limit == 0 {
            return Err(ConfigError::Invalid("看门狗超时和熔断次数须大于零"));
        }
        Ok(())
    }

    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        // TOML 错误及其 Debug 表示可包含源文本，带密钥的配置只报告行号。
        let config: Self = toml::from_str(input).map_err(|error: toml::de::Error| {
            if input.contains("sendkey")
                || input.contains("scx-")
                || input.contains("subscription_url")
                || input.contains("password")
            {
                let start = error.span().map_or(0, |s| s.start);
                ConfigError::DecodePrivate(
                    input.bytes().take(start).filter(|&b| b == b'\n').count() + 1,
                )
            } else {
                ConfigError::Decode(error)
            }
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        self.validate()?;
        Ok(toml::to_string_pretty(self)?)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::from_toml(&fs::read_to_string(path)?)
    }

    /// 先同步临时文件，再原子替换目标并同步父目录，供 once 消费流程使用。
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let text = self.to_toml()?;
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(text.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|err| err.error)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn apn_profiles_roundtrip_and_legacy_defaults() {
        let mut c = AppConfig::from_toml("[modem]\napn = 'legacy'").unwrap();
        assert_eq!(c.modem.effective_apn(), Some("legacy"));
        assert!(c.modem.active_apn_id.is_none() && c.modem.apn_profiles.is_empty());
        let mut profile: ApnProfile = toml::from_str("id='sim-1'\nname='旅行'\napn='net'").unwrap();
        assert_eq!(
            (profile.auth, profile.ip_type),
            (ApnAuth::None, ApnIpType::Ipv4v6)
        );
        profile.username = Some("network user".into());
        profile.password = Some("private pass".into());
        profile.auth = ApnAuth::Both;
        profile.ip_type = ApnIpType::Ipv6;
        c.modem.active_apn_id = Some(profile.id.clone());
        c.modem.apn_profiles.push(profile);
        assert_eq!(c.modem.effective_apn(), Some("net"));
        let saved = c.to_toml().unwrap();
        assert_eq!(AppConfig::from_toml(&saved).unwrap(), c);
        assert!(!c.redacted().to_toml().unwrap().contains("private pass"));
        assert!(
            !format!("{:?}", AppConfig::from_toml(&(saved + "bad=")).unwrap_err())
                .contains("private pass")
        );
    }

    #[test]
    fn apn_validation_rejects_invalid_profiles_and_references() {
        let p = ApnProfile {
            id: "a_B-123".into(),
            name: "移动".repeat(24),
            apn: "a".repeat(64),
            ..Default::default()
        };
        p.validate().unwrap();
        for id in ["", "a.b", "空", &"1".repeat(49)] {
            assert!(ApnProfile {
                id: id.into(),
                ..p.clone()
            }
            .validate()
            .is_err());
        }
        for name in [" ", "bad\n", &"字".repeat(49)] {
            assert!(ApnProfile {
                name: name.into(),
                ..p.clone()
            }
            .validate()
            .is_err());
        }
        for text in ["", "a\0", "a\t", "中文", &"a".repeat(65)] {
            assert!(ApnProfile {
                username: Some(text.into()),
                ..p.clone()
            }
            .validate()
            .is_err());
            assert!(ApnProfile {
                password: Some(text.into()),
                ..p.clone()
            }
            .validate()
            .is_err());
        }
        let mut c = AppConfig::default();
        c.modem.apn = Some("bad apn".into());
        assert!(c.validate().is_err());
        c.modem.apn = None;
        c.modem.active_apn_id = Some(p.id.clone());
        assert!(c.validate().is_err());
        c.modem.apn_profiles = vec![p.clone(), p.clone()];
        assert!(c.validate().is_err());
        c.modem.apn_profiles.pop();
        for i in 1..32 {
            c.modem.apn_profiles.push(ApnProfile {
                id: i.to_string(),
                ..p.clone()
            });
        }
        c.validate().unwrap();
        c.modem.apn_profiles.push(ApnProfile {
            id: "extra".into(),
            ..p
        });
        assert!(c.validate().is_err());
    }

    #[test]
    fn high_speed_rail_preserves_saved_radio_preferences() {
        let mut modem: ModemConfig = toml::from_str(
            r#"network_mode = "5g"
               bands = { lte = [3], nr = [41, 78] }"#,
        )
        .unwrap();
        let saved = modem.clone();
        assert_eq!(modem.high_speed_rail, HighSpeedRailMode::Off);
        for mode in [
            HighSpeedRailMode::Off,
            HighSpeedRailMode::Auto,
            HighSpeedRailMode::On,
        ] {
            modem.high_speed_rail = mode;
            modem = toml::from_str(&toml::to_string(&modem).unwrap()).unwrap();
            assert_eq!(modem.high_speed_rail, mode);
            assert_eq!(modem.effective_network_mode(true), NetworkMode::Auto);
            assert_eq!(modem.effective_bands(true).lte, [1, 3, 8, 28]);
            assert_eq!(modem.effective_bands(true).nr, [1, 3, 8, 28]);
            assert_eq!(modem.effective_network_mode(false), saved.network_mode);
            assert_eq!(modem.effective_bands(false), saved.bands);
        }
    }

    #[test]
    fn lan_requires_usable_unicast_host() {
        let mut c = AppConfig::default();
        for prefix in [0, 31, 32, 33, 255] {
            c.lan.prefix_len = prefix;
            assert!(c.validate().is_err());
        }
        c.lan.prefix_len = 24;
        for addr in [
            "0.0.0.0",
            "127.5.4.1",
            "224.0.0.1",
            "239.255.255.1",
            "255.255.255.255",
            "192.168.1.0",
            "192.168.1.255",
        ] {
            c.lan.address = addr.parse().unwrap();
            assert!(c.validate().is_err(), "{addr}");
        }
        c.lan.address = "10.0.0.1".parse().unwrap();
        for prefix in [1, 30] {
            c.lan.prefix_len = prefix;
            c.validate().unwrap();
        }
    }
    use super::*;

    #[test]
    fn subscription_url_masks_credentials_and_long_path_segments() {
        for (url, expected) in [
            (
                "https://example.com/sub?token=abc&v=1",
                "https://example.com/sub?***",
            ),
            (
                "https://user:key@example.com:443/a#secret",
                "https://example.com:443/a",
            ),
            (
                "https://example.com/api/12345678901234567/sub",
                "https://example.com/api/12345678***/sub",
            ),
            (
                "https://example.com/一二三四五六七八九01234567",
                "https://example.com/一二三四五六七八***",
            ),
            (
                "https://example.com/1234567890123456",
                "https://example.com/1234567890123456",
            ),
            ("https://example.com/sub", "https://example.com/sub"),
        ] {
            assert_eq!(mask_subscription_url(url), expected);
        }
    }

    #[test]
    fn subscription_url_is_private_and_roundtrips() {
        let mut c = AppConfig::default();
        let url = "https://example.com/sub?token=private";
        c.proxy.subscription_url = Some(url.into());
        c.proxy.config_updated_at = Some(123);
        let text = c.to_toml().unwrap();
        assert_eq!(AppConfig::from_toml(&text).unwrap(), c);
        assert!(!format!("{c:?}").contains(url));
        assert!(!serde_json::to_string(&c.redacted())
            .unwrap()
            .contains("subscription_url"));
        let err = AppConfig::from_toml(&format!("{text}\ntypo='{url}'")).unwrap_err();
        assert!(!format!("{err:?} {err}").contains(url));
    }

    #[test]
    fn serverchan_keys_are_strict_and_private() {
        let key = "scx-1234-0123456789ABabcd";
        assert_eq!(parse_serverchan_max_uid(key).unwrap(), "1234");
        assert_eq!(mask_serverchan_key(key), "scx-1234-****abcd");
        let max = format!("scx-{}-{}", "0".repeat(20), "A".repeat(64));
        assert!(parse_serverchan_max_uid(&max).is_ok());
        for invalid in [
            "SCX-1234-0123456789ABabcd",
            "scx--0123456789ABabcd",
            "scx-２-0123456789ABabcd",
            "scx-123456789012345678901-0123456789ABabcd",
            "scx-1-0123456789ABabc",
            "scx-1-0123456789ABabc_",
            "scx-1-0123456789ABabc你",
            &format!("{max}A"),
            &format!("{key}\n"),
        ] {
            let err = parse_serverchan_max_uid(invalid).unwrap_err();
            assert!(!format!("{err:?} {err}").contains(invalid));
            assert_eq!(mask_serverchan_key(invalid), "****");
            let mut c = AppConfig::default();
            c.sms_forward.sendkey = Some(invalid.into());
            assert!(c.validate().is_err());
        }
        let mut c = AppConfig::default();
        c.sms_forward.enabled = true;
        assert!(c.validate().is_err());
        c.sms_forward.sendkey = Some("".into());
        assert!(c.validate().is_err());
        c.sms_forward.sendkey = Some(key.into());
        let text = c.to_toml().unwrap();
        assert_eq!(AppConfig::from_toml(&text).unwrap(), c);
        assert!(!format!("{c:?}").contains(key));
        assert!(!serde_json::to_string(&c.redacted()).unwrap().contains(key));
        let err = AppConfig::from_toml(&format!("{text}\ntypo='{key}'")).unwrap_err();
        assert!(!format!("{err:?} {err}").contains(key));
    }

    #[test]
    fn example_and_empty_file_use_safe_defaults() {
        let defaults = AppConfig::default();
        assert_eq!(AppConfig::from_toml("").unwrap(), defaults);
        assert_eq!(
            AppConfig::from_toml(include_str!("../../../config.example.toml")).unwrap(),
            defaults
        );
        assert_eq!(defaults.lan.address, Ipv4Addr::new(192, 168, 0, 1));
        assert_eq!(defaults.lan.prefix_len, 24);
        assert_eq!(defaults.wifi.band, WifiBand::Ghz5);
        assert_eq!(defaults.wifi.channel, 149);
        assert_eq!(defaults.wifi.bandwidth, WifiBandwidth::Eht80);
        assert!(!defaults.proxy.enabled);
        assert_eq!(defaults.boot.mode, BootMode::Stock);
        assert_eq!(defaults.boot.watchdog_secs, 90);
        assert_eq!(defaults.boot.strike_limit, 2);
        assert_eq!(
            AppConfig::from_toml(&defaults.to_toml().unwrap()).unwrap(),
            defaults
        );
    }

    #[test]
    fn partial_config_merges_and_roundtrips() {
        let config = AppConfig::from_toml(
            r#"
            [modem]
            network_mode = "5g"
            apn = "example"
            [modem.bands]
            nr = [41, 78]
            [wifi]
            ssid = "移动热点"
            passphrase = "example-key"
            blacklist = ["02:AA:bb:01:23:45"]
            [power]
            policy = 2
            [proxy]
            enabled = true
            engine = "sing-box"
            mode = "global"
            [esim]
            preferred_slot = 2
            [boot]
            mode = "once"
        "#,
        )
        .unwrap();
        assert_eq!(config.modem.network_mode, NetworkMode::NrOnly);
        assert!(config.modem.bands.lte.is_empty());
        assert_eq!(config.modem.bands.nr, [41, 78]);
        assert_eq!(config.wifi.channel, 149);
        assert_eq!(config.wifi.blacklist, ["02:AA:bb:01:23:45"]);
        assert_eq!(config.power.policy, ChargePolicy::Bypass);
        assert!(!config.power.powerbank_enabled);
        assert_eq!(config.power.usb_mode, None);
        assert_eq!(config.proxy.engine, ProxyEngine::SingBox);
        assert_eq!(config.esim.preferred_slot, SimSlot::Slot2);
        assert_eq!(config.boot.mode, BootMode::Once);
        assert!(!format!("{config:?}").contains("example-key"));
        assert_eq!(
            AppConfig::from_toml(&config.to_toml().unwrap()).unwrap(),
            config
        );
        let json = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<AppConfig>(&json).unwrap(), config);
    }

    #[test]
    fn invalid_configurations_fail_closed() {
        for input in [
            "[wifi",
            "typo = 1",
            "[wifi]\nunknown = 1",
            "[wifi]\nssid = ''",
            "[wifi]\nchannel = 1",
            "[wifi]\npassphrase = 'short'",
            "[wifi]\nblacklist = ['00:00:00:00:00:00']",
            "[wifi]\nblacklist = ['ab:cd:ef:01:23:45', 'bad']",
            "[lan]\nprefix_len = 33",
            "[screen]\nbrightness_percent = 101",
            "[power]\npolicy = 3",
            "[modem.bands]\n nr = [0]",
            "[esim]\npreferred_slot = 0",
            "[boot]\nmode = 'test'",
            "[boot]\nwatchdog_secs = 0",
            "[boot]\nstrike_limit = 0",
            "[proxy]\nengine = 'other'",
        ] {
            assert!(AppConfig::from_toml(input).is_err(), "{input}");
        }
    }

    #[test]
    fn file_roundtrip_replaces_once_and_preserves_last_valid_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(matches!(AppConfig::load(&path), Err(ConfigError::Io(_))));
        let mut config = AppConfig::default();
        config.boot.mode = BootMode::Once;
        config.save(&path).unwrap();
        assert_eq!(AppConfig::load(&path).unwrap(), config);
        config.boot.mode = BootMode::Stock;
        config.save(&path).unwrap();
        config.screen.brightness_percent = 200;
        assert!(matches!(config.save(&path), Err(ConfigError::Invalid(_))));
        assert_eq!(AppConfig::load(&path).unwrap(), AppConfig::default());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
