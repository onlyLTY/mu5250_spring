//! 短信 ID 在对应卡槽内唯一，时间为 Unix 毫秒。

use crate::esim::SimSlot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmsDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsMessage {
    pub id: u32,
    pub slot: SimSlot,
    pub direction: SmsDirection,
    pub number: String,
    pub text: String,
    pub timestamp_ms: Option<u64>,
    pub read: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendSmsRequest {
    pub slot: SimSlot,
    pub to: String,
    pub text: String,
}
