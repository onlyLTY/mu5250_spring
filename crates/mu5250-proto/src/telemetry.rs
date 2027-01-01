//! 快照使用整数和显式单位，缺失的硬件测量为 None。

use crate::config::{
    ChargePolicy, HighSpeedRailMode, ProxyEngine, ProxyMode, UsbMode, WifiBand, WifiBandwidth,
};
use crate::esim::SimSlot;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub timestamp_ms: u64,
    pub modem: ModemTelemetry,
    pub traffic: TrafficTelemetry,
    pub wifi: WifiTelemetry,
    pub battery: BatteryTelemetry,
    pub thermal: ThermalTelemetry,
    pub proxy: ProxyTelemetry,
    pub system: SystemTelemetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rat {
    Lte,
    NrSa,
    NrNsa,
}

/// 主载波和各聚合载波使用相同的字段。信号值的单位为 0.1 dB 或 0.1 dBm。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellTelemetry {
    pub rat: Option<Rat>,
    pub band: Option<u16>,
    pub bandwidth_khz: Option<u32>,
    pub pci: Option<u16>,
    pub arfcn: Option<u32>,
    pub rsrp_dbm_x10: Option<i16>,
    pub rsrq_db_x10: Option<i16>,
    pub sinr_db_x10: Option<i16>,
    #[serde(default)]
    pub rssi_dbm_x10: Option<i16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApnProfileSummary {
    pub id: String,
    pub name: String,
    pub apn: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModemTelemetry {
    pub connected: bool,
    /// 高铁模式配置档位（off / auto / on）。
    #[serde(default)]
    pub high_speed_rail_mode: HighSpeedRailMode,
    /// 高铁模式当前是否生效。
    #[serde(default)]
    pub high_speed_rail: bool,
    /// 基带检测到 LTE 或 NR 高铁专网小区。
    #[serde(default)]
    pub hst_detected: bool,
    /// 已配置的 APN，None 表示由基带自动选择。
    #[serde(default)]
    pub apn: Option<String>,
    #[serde(default)]
    pub active_apn_id: Option<String>,
    #[serde(default)]
    pub active_apn_name: Option<String>,
    #[serde(default)]
    pub apn_profiles: Vec<ApnProfileSummary>,
    /// 运营商下发的 5G 5QI 或 LTE QCI（如 8 / 9），未获取到时为 None。
    #[serde(default)]
    pub qos_5qi: Option<u8>,
    /// 运营商下发的签约下行峰值速率（5G Session-AMBR / LTE APN-AMBR，单位 kbps）。
    #[serde(default)]
    pub ambr_dl_kbps: Option<u64>,
    /// 运营商下发的签约上行峰值速率（5G Session-AMBR / LTE APN-AMBR，单位 kbps）。
    #[serde(default)]
    pub ambr_ul_kbps: Option<u64>,
    /// 允许在漫游网络上使用蜂窝数据。
    #[serde(default)]
    pub roaming_enabled: bool,
    /// 当前网络的漫游指示，未上报时为 None。
    #[serde(default)]
    pub roaming: Option<bool>,
    pub primary: Option<CellTelemetry>,
    pub ca: Vec<CellTelemetry>,
    pub carrier: Option<String>,
    #[serde(default)]
    pub plmn: Option<String>,
    #[serde(default)]
    pub cell_id: Option<u64>,
    #[serde(default)]
    pub tac: Option<u32>,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub sim_slot: Option<SimSlot>,
    pub active_esim_profile: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficTelemetry {
    pub uplink_bps: u64,
    pub downlink_bps: u64,
    pub uplink_bytes: u64,
    pub downlink_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyTraffic {
    /// 本地日期，格式为 YYYY-MM-DD。
    pub date: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficHistory {
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub today_rx_bytes: u64,
    pub today_tx_bytes: u64,
    pub daily: Vec<DailyTraffic>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub model: String,
    pub product_name: String,
    pub manufacturer: String,
    pub imei: Option<String>,
    pub serial: Option<String>,
    pub iccid: Option<String>,
    pub wifi_mac: Option<String>,
    pub modem_firmware: Option<String>,
    pub stock_version: Option<String>,
    pub os_version: String,
    pub rated_wh: String,
    pub rated_detail: String,
    pub typical_capacity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiClient {
    pub mac: String,
    pub hostname: Option<String>,
    pub ipv4: Option<Ipv4Addr>,
    #[serde(default)]
    pub ipv6: Vec<String>,
    pub rssi_dbm: Option<i16>,
    pub connected_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiTelemetry {
    pub enabled: bool,
    pub ssid: Option<String>,
    pub band: Option<WifiBand>,
    pub channel: Option<u16>,
    pub bandwidth: Option<WifiBandwidth>,
    pub clients: Vec<WifiClient>,
    #[serde(default)]
    pub blacklist: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypecPowerRole {
    #[default]
    None,
    Sink,
    Source,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryTelemetry {
    pub level_percent: Option<u8>,
    pub voltage_mv: Option<u32>,
    /// 充入电池为正，放电为负。功率采用相同符号。
    pub current_ma: Option<i32>,
    pub power_mw: Option<i32>,
    pub temperature_mc: Option<i32>,
    pub soh_percent: Option<u8>,
    pub policy: Option<ChargePolicy>,
    #[serde(default)]
    pub cycle_count: Option<u32>,
    #[serde(default)]
    pub typec_attached: bool,
    #[serde(default)]
    pub typec_power_role: TypecPowerRole,
    #[serde(default)]
    pub powerbank_enabled: bool,
    #[serde(default)]
    pub usb_attached: bool,
    #[serde(default)]
    pub usb_mode: Option<UsbMode>,
}

/// 毫摄氏度。各组温区过滤无效样本之后取最高值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThermalTelemetry {
    pub cpu_mc: Option<i32>,
    pub modem_mc: Option<i32>,
    pub pmic_mc: Option<i32>,
    pub battery_mc: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyTelemetry {
    pub running: bool,
    #[serde(default)]
    pub configured: bool,
    pub engine: Option<ProxyEngine>,
    pub mode: Option<ProxyMode>,
    pub current_node: Option<String>,
}

/// once 是启动指令，成功进入接管后报告 custom。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunningMode {
    #[default]
    Stock,
    Custom,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemTelemetry {
    #[serde(default)]
    pub cpu_usage_percent: Option<u8>,
    #[serde(default)]
    pub cpu_freq_khz: Option<u32>,
    #[serde(default)]
    pub cpu_governor: Option<String>,
    #[serde(default)]
    pub data_total_bytes: Option<u64>,
    #[serde(default)]
    pub data_used_bytes: Option<u64>,
    /// 1、5、15 分钟平均负载乘 1000。
    pub load_avg_x1000: Option<[u32; 3]>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub uptime_secs: u64,
    pub boot_mode: RunningMode,
}
