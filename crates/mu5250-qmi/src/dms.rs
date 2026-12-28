use crate::{codec::TlvBuilder, Client};
use anyhow::{bail, Result};
use serde::Serialize;
pub type Dms = Client<2>;
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum OperatingMode {
    Online,
    LowPower,
    Offline,
    Reset,
    Unknown(u8),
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
    pub async fn msisdn(&self) -> Result<Option<String>> {
        let tlvs = self.query(0x24).await?;
        let Some(raw) = tlvs.get(1) else {
            return Ok(None);
        };
        let trimmed =
            std::str::from_utf8(raw)?.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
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
            v => OperatingMode::Unknown(v),
        })
    }
    pub async fn set_operating_mode(&self, mode: OperatingMode) -> Result<()> {
        let value = match mode {
            OperatingMode::Online => 0,
            OperatingMode::LowPower => 1,
            OperatingMode::Offline => 3,
            OperatingMode::Reset => 4,
            OperatingMode::Unknown(v) => bail!("不支持设置工作模式 {v}"),
        };
        self.request(0x2e, TlvBuilder::new().put(1, [value]))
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

#[tokio::test]
async fn unknown_mode_preserves_device_info() {
    let (dms, mut io) = crate::mock::Mock::pair::<2>();
    let (info, ()) = tokio::join!(dms.info(), async {
        for _ in 0..5 {
            let req = io.next().await;
            let tlvs = match req.msg_id {
                0x2d => TlvBuilder::new().put(1, [8]),
                0x25 => TlvBuilder::new().put(0x11, "imei"),
                _ => TlvBuilder::new().put(1, "device"),
            };
            io.ok(&req, tlvs);
        }
    });
    let info = info.unwrap();
    assert_eq!(info.imei, "imei");
    assert_eq!(info.mode, OperatingMode::Unknown(8));
}

#[tokio::test]
async fn msisdn_handles_number_empty_and_missing_tlv() {
    let (dms, mut io) = crate::mock::Mock::pair::<2>();
    let (results, ()) = tokio::join!(
        async {
            let valid = dms.msisdn().await.unwrap();
            let padded = dms.msisdn().await.unwrap();
            let empty = dms.msisdn().await.unwrap();
            let missing = dms.msisdn().await.unwrap();
            (valid, padded, empty, missing)
        },
        async {
            for tlvs in [
                TlvBuilder::new().put(1, "8617570617877"),
                TlvBuilder::new().put(1, " 8617570617877\0 "),
                TlvBuilder::new().put(1, " \0"),
                TlvBuilder::new(),
            ] {
                let req = io.next().await;
                assert_eq!(req.msg_id, 0x24);
                io.ok(&req, tlvs);
            }
        }
    );
    assert_eq!(results.0.as_deref(), Some("8617570617877"));
    assert_eq!(results.1.as_deref(), Some("8617570617877"));
    assert_eq!(results.2, None);
    assert_eq!(results.3, None);
}
