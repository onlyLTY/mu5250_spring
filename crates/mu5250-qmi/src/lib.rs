//! MU5250 QRTR/QMI。每个客户端拥有一个独立 QRTR 端口，克隆共享同一会话。
pub mod codec;
pub mod dms;
pub mod dpm;
pub mod dsd;
pub mod euicc;
pub mod nas;
pub mod qrtr;
pub mod uim;
pub mod wda;
pub mod wds;
pub mod wms;

pub use qrtr::{Client, QmiTransport};
pub const MODEM_NODE: u32 = 3;

#[cfg(any(test, feature = "mock"))]
pub mod mock;
