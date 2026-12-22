use crate::{codec::TlvBuilder, Client};
use anyhow::{bail, Result};
use serde::Serialize;
pub type Dms = Client<2>;
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[repr(u8)]
pub enum OperatingMode {
    Online = 0,
    LowPower = 1,
    Offline = 3,
    Reset = 4,
}
#[derive(Debug, Serialize)]
pub struct DeviceInfo {
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
    pub imei: String,
    pub mode: OperatingMode,
}
impl Dms {
    pub async fn manufacturer(&self) -> Result<String> {
        self.query(0x21).await?.string(1)
    }
    pub async fn model(&self) -> Result<String> {
        self.query(0x22).await?.string(1)
    }
    pub async fn firmware(&self) -> Result<String> {
        self.query(0x23).await?.string(1)
    }
    pub async fn imei(&self) -> Result<String> {
        self.query(0x25).await?.string(0x11)
    }
    pub async fn operating_mode(&self) -> Result<OperatingMode> {
        Ok(match self.query(0x2d).await?.u8(1)? {
            0 => OperatingMode::Online,
            1 => OperatingMode::LowPower,
            3 => OperatingMode::Offline,
            4 => OperatingMode::Reset,
            v => bail!("未知 DMS 工作模式 {v}"),
        })
    }
    pub async fn set_operating_mode(&self, mode: OperatingMode) -> Result<()> {
        self.request(0x2e, TlvBuilder::new().put(1, [mode as u8]))
            .await?;
        Ok(())
    }
    pub async fn info(&self) -> Result<DeviceInfo> {
        let (manufacturer, model, firmware, imei, mode) = tokio::try_join!(
            self.manufacturer(),
            self.model(),
            self.firmware(),
            self.imei(),
            self.operating_mode()
        )?;
        Ok(DeviceInfo {
            manufacturer,
            model,
            firmware,
            imei,
            mode,
        })
    }
}
