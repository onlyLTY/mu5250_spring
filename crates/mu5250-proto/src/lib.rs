//! MU5250 进程间共享的数据契约。

pub mod config;
pub mod esim;
pub mod ipc;
pub mod sms;
pub mod telemetry;

use serde::{Deserialize, Serialize};
use std::fmt;

/// 为避免调试输出泄露口令，调用方需要显式取值。传输和落盘仍是原文。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

pub use config::AppConfig;
pub use ipc::{IpcEvent, IpcMessage, IpcRequest, IpcResponse};
pub use telemetry::TelemetrySnapshot;
