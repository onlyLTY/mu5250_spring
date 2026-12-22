//! 每个管理器独占目标卡的 ISD-R 逻辑通道。操作结束后调用 close 等待基带确认。
pub mod apdu;
pub mod ber;
pub mod es10;
pub mod es9;

use crate::uim::Uim;
use anyhow::Result;
pub use es9::{Es9Client, TrustProfile};
use mu5250_proto::esim::SimSlot;

pub struct EuiccManager {
    channel: apdu::Channel,
}
impl EuiccManager {
    pub async fn open(uim: Uim, slot: SimSlot) -> Result<Self> {
        Ok(Self {
            channel: apdu::Channel::open(uim, slot).await?,
        })
    }
    pub async fn connect(slot: SimSlot) -> Result<Self> {
        Self::open(Uim::connect().await?, slot).await
    }
    pub fn slot(&self) -> SimSlot {
        self.channel.slot()
    }
    pub async fn close(self) -> Result<()> {
        self.channel.close().await
    }
}
