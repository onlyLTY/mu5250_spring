//! Unix Domain Socket 上的 NDJSON 协议。客户端按 id 匹配响应，事件可穿插在响应之间。

use crate::config::{
    valid_apn, valid_apn_id, valid_mac, ApnProfile, BandSelection, ChargePolicy, HighSpeedRailMode,
    NetworkMode, ProxyEngine, ProxyMode, UsbMode, WifiBand, WifiBandwidth, WifiConfig,
};
use crate::esim::{ActivationCode, EsimNotification, EsimProfile, EuiccInfo, SimSlot, SimSlotInfo};
use crate::sms::{SendSmsRequest, SmsMessage};
use crate::telemetry::{DeviceIdentity, TelemetrySnapshot, TrafficHistory};
use crate::SecretString;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read};
use thiserror::Error;

pub const SOCKET_PATH: &str = "/var/run/mu5250d.sock";
/// 含行尾的单帧上限。超限后接收方应关闭该连接。
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcMessage {
    Request { id: u64, data: IpcRequest },
    Response { id: u64, data: IpcResponse },
    Event { data: IpcEvent },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcRequest {
    GetStatus,
    GetTrafficHistory,
    GetDeviceIdentity,
    /// 仅用于本机 Unix 套接字上的屏幕配网。
    GetWifiCredentials,
    BlockWifiClient {
        mac: String,
    },
    UnblockWifiClient {
        mac: String,
    },
    /// 独立于遥测的屏幕控制订阅，连接关闭时自动释放。
    RegisterScreen,
    Subscribe {
        interval_ms: u32,
    },
    Unsubscribe,
    Redial,
    SetDataRoaming {
        enabled: bool,
    },
    SetHighSpeedRail {
        mode: HighSpeedRailMode,
    },
    SetApn {
        apn: Option<String>,
    },
    UpsertApnProfile {
        profile: ApnProfile,
        #[serde(default)]
        activate: bool,
        #[serde(default)]
        preserve_password: bool,
    },
    DeleteApnProfile {
        id: String,
    },
    SelectApnProfile {
        id: Option<String>,
    },
    SetNetworkMode {
        mode: NetworkMode,
    },
    LockBands {
        bands: BandSelection,
    },
    UnlockBands,
    SetWifiEnabled {
        enabled: bool,
    },
    SetWifiConfig {
        config: WifiConfig,
    },
    SetChargePolicy {
        policy: ChargePolicy,
    },
    SwapTypecPowerRole {
        to_source: bool,
    },
    SetPowerbankEnabled {
        enabled: bool,
    },
    SetUsbMode {
        mode: UsbMode,
    },
    StartProxy {
        engine: ProxyEngine,
    },
    StopProxy,
    SetProxyMode {
        mode: ProxyMode,
    },
    ListProxyGroups,
    SelectProxyNode {
        group: String,
        node: String,
    },
    MeasureProxyGroupDelay {
        group: String,
    },
    GetSmsForward,
    SetSmsForward {
        enabled: bool,
        sendkey: Option<SecretString>,
        clear_sendkey: bool,
        tags: Vec<String>,
        noip: bool,
    },
    TestSmsForward,
    ListSms {
        slot: SimSlot,
    },
    /// ids 为空时将该卡槽的全部未读收件短信标为已读。
    MarkSmsRead {
        slot: SimSlot,
        ids: Vec<u32>,
    },
    SendSms {
        message: SendSmsRequest,
    },
    DeleteSms {
        slot: SimSlot,
        id: u32,
    },
    ListSimSlots,
    SwitchSimSlot {
        slot: SimSlot,
    },
    GetEuiccInfo {
        slot: SimSlot,
    },
    ListEsimProfiles {
        slot: SimSlot,
    },
    EnableEsimProfile {
        slot: SimSlot,
        iccid: String,
    },
    DisableEsimProfile {
        slot: SimSlot,
        iccid: String,
    },
    RenameEsimProfile {
        slot: SimSlot,
        iccid: String,
        nickname: String,
    },
    DeleteEsimProfile {
        slot: SimSlot,
        iccid: String,
    },
    DownloadAndInstallEsimProfile {
        slot: SimSlot,
        activation_code: ActivationCode,
        confirmation_code: Option<SecretString>,
    },
    ListEsimNotifications {
        slot: SimSlot,
    },
    ReportEsimNotification {
        slot: SimSlot,
        sequence: u32,
    },
    SwitchToStock,
    Reboot,
    Shutdown,
    SetBrightness {
        percent: u8,
    },
    SetScreenPower {
        on: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Unsupported,
    NotEuicc,
    QmiError,
    Busy,
    NotFound,
    Timeout,
    PermissionDenied,
    Device,
    Network,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyNodeItem {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub delay_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyGroupInfo {
    pub name: String,
    pub kind: String,
    pub selectable: bool,
    pub now: Option<String>,
    pub nodes: Vec<ProxyNodeItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsForwardStatus {
    pub enabled: bool,
    pub sendkey_configured: bool,
    pub uid: Option<String>,
    pub sendkey_masked: Option<String>,
    pub tags: Vec<String>,
    pub noip: bool,
    pub last_ok: Option<bool>,
    pub last_pushid: Option<String>,
    pub last_request_id: Option<String>,
    pub last_error: Option<String>,
    pub last_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok,
    Error {
        code: ErrorCode,
        message: String,
    },
    Status {
        snapshot: Box<TelemetrySnapshot>,
    },
    WifiCredentials {
        ssid: String,
        passphrase: Option<String>,
        band: WifiBand,
        channel: u16,
        bandwidth: WifiBandwidth,
        enabled: bool,
    },
    TrafficHistory {
        history: TrafficHistory,
    },
    DeviceIdentity {
        identity: DeviceIdentity,
    },
    SmsList {
        messages: Vec<SmsMessage>,
    },
    SmsSent {
        id: Option<u32>,
    },
    SmsForward {
        status: SmsForwardStatus,
    },
    SmsForwardTested {
        pushid: String,
        message_id: String,
        request_id: Option<String>,
    },
    SimSlots {
        slots: Vec<SimSlotInfo>,
    },
    EuiccInfo {
        info: EuiccInfo,
    },
    EsimProfiles {
        slot: SimSlot,
        profiles: Vec<EsimProfile>,
    },
    EsimInstalled {
        slot: SimSlot,
        iccid: String,
    },
    EsimNotifications {
        slot: SimSlot,
        notifications: Vec<EsimNotification>,
    },
    ProxyGroups {
        groups: Vec<ProxyGroupInfo>,
    },
    ProxyGroupDelays {
        group: String,
        delays: Vec<(String, u32)>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStage {
    Authenticating,
    Preparing,
    Downloading,
    Installing,
    Reporting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum IpcEvent {
    ScreenControl {
        brightness_percent: Option<u8>,
        power_on: Option<bool>,
    },
    Telemetry {
        snapshot: Box<TelemetrySnapshot>,
    },
    SmsReceived {
        message: SmsMessage,
    },
    /// ids 为空表示该卡槽的全部收件短信已读。
    SmsRead {
        slot: SimSlot,
        ids: Vec<u32>,
    },
    SimSlotsChanged {
        slots: Vec<SimSlotInfo>,
    },
    EsimProfilesChanged {
        slot: SimSlot,
    },
    EsimNotificationPending {
        slot: SimSlot,
        notification: EsimNotification,
    },
    EsimDownloadProgress {
        request_id: u64,
        slot: SimSlot,
        stage: DownloadStage,
    },
    StockFallback {
        reason: String,
    },
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC 读取失败：{0}")]
    Io(#[from] io::Error),
    #[error("JSON 编解码失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("NDJSON 帧须为一行，以 LF 或 CRLF 结束")]
    Framing,
    #[error("NDJSON 帧超过 {MAX_FRAME_BYTES} 字节")]
    TooLarge,
    #[error("无效请求：{0}")]
    Invalid(&'static str),
}

impl IpcRequest {
    pub fn validate(&self) -> Result<(), IpcError> {
        use IpcRequest::*;
        let reason = match self {
            Subscribe { interval_ms: 0 } => "订阅间隔必须大于零",
            SetApn { apn: Some(s) } if !valid_apn(s) => {
                "APN 须为 1 至 64 个可打印的非空白 ASCII 字符"
            }
            UpsertApnProfile { profile, .. } if profile.validate().is_err() => "APN 配置无效",
            DeleteApnProfile { id } | SelectApnProfile { id: Some(id) } if !valid_apn_id(id) => {
                "APN 配置 ID 无效"
            }
            LockBands { bands }
                if (bands.lte.is_empty() && bands.nr.is_empty())
                    || bands.lte.contains(&0)
                    || bands.nr.contains(&0) =>
            {
                "锁频需要至少一个有效频段"
            }
            SetWifiConfig { config } if config.validate().is_err() => "Wi-Fi 配置无效",
            SetSmsForward {
                sendkey: Some(key), ..
            } if !key.expose().is_empty()
                && crate::config::parse_serverchan_max_uid(key.expose()).is_err() =>
            {
                "Server酱 Max SendKey 格式无效"
            }
            BlockWifiClient { mac } | UnblockWifiClient { mac } if !valid_mac(mac) => {
                "无效的 Wi-Fi 客户端 MAC 地址"
            }
            SendSms { message } if message.to.trim().is_empty() || message.text.is_empty() => {
                "收件人和短信内容不能为空"
            }
            EnableEsimProfile { iccid, .. }
            | DisableEsimProfile { iccid, .. }
            | RenameEsimProfile { iccid, .. }
            | DeleteEsimProfile { iccid, .. }
                if iccid.trim().is_empty() =>
            {
                "ICCID 不能为空"
            }
            DownloadAndInstallEsimProfile {
                activation_code,
                confirmation_code,
                ..
            } if activation_code.confirmation_required()
                && confirmation_code
                    .as_ref()
                    .is_none_or(|v| v.expose().is_empty()) =>
            {
                "激活码要求提供确认码"
            }
            SetBrightness { percent } if *percent > 100 => "亮度百分比超出 0 至 100",
            SelectProxyNode { group, node }
                if matches!(group.as_str(), "" | "." | "..")
                    || matches!(node.as_str(), "" | "." | "..") =>
            {
                "策略组与节点名称无效"
            }
            MeasureProxyGroupDelay { group } if matches!(group.as_str(), "" | "." | "..") => {
                "策略组名称无效"
            }
            _ => return Ok(()),
        };
        Err(IpcError::Invalid(reason))
    }
}

impl IpcMessage {
    fn validate(&self) -> Result<(), IpcError> {
        if let Self::Request { data, .. } = self {
            data.validate()?;
        }
        Ok(())
    }

    /// 返回可直接写入 UnixStream 的 UTF-8 字节，字符串里的换行会被转义。
    pub fn encode_line(&self) -> Result<Vec<u8>, IpcError> {
        self.validate()?;
        let mut bytes = serde_json::to_vec(self)?;
        if bytes.len() >= MAX_FRAME_BYTES {
            return Err(IpcError::TooLarge);
        }
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub fn decode_line(line: &[u8]) -> Result<Self, IpcError> {
        if line.len() > MAX_FRAME_BYTES {
            return Err(IpcError::TooLarge);
        }
        let json = line.strip_suffix(b"\n").ok_or(IpcError::Framing)?;
        let json = json.strip_suffix(b"\r").unwrap_or(json);
        if json.is_empty() || json.iter().any(|b| matches!(b, b'\r' | b'\n')) {
            return Err(IpcError::Framing);
        }
        let message: Self = serde_json::from_slice(json)?;
        message.validate()?;
        Ok(message)
    }

    /// 使用同一个 BufReader 连续读帧。只有在完整帧边界遇到 EOF 才返回 None。
    pub fn read_from(reader: &mut impl BufRead) -> Result<Option<Self>, IpcError> {
        let mut bytes = Vec::new();
        let n = reader
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut bytes)?;
        if n == 0 {
            return Ok(None);
        }
        Self::decode_line(&bytes).map(Some)
    }
}

#[cfg(test)]
mod tests;
