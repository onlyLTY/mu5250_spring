use crate::{codec::TlvBuilder, dpm::embedded, Client};
use anyhow::{ensure, Result};
use serde::Serialize;
pub type Wda = Client<26>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DataFormat {
    pub link: u32,
    pub ul: u32,
    pub dl: u32,
}
impl DataFormat {
    pub const RAW_QMAPV5: Self = Self {
        link: 2,
        ul: 9,
        dl: 9,
    };
}
impl Wda {
    pub async fn get_data_format(&self, ep_iface: u32) -> Result<DataFormat> {
        let r = self
            .request(0x21, TlvBuilder::new().put(0x10, embedded(ep_iface)))
            .await?;
        Ok(DataFormat {
            link: r.u32(0x11)?,
            ul: r.u32(0x12)?,
            dl: r.u32(0x13)?,
        })
    }
    /// 返回是否更改过数据格式。读取失败时也不能覆盖 rmnet_ipa3 的协商结果。
    pub async fn ensure_data_format(&self, ep_iface: u32) -> Result<bool> {
        if self.get_data_format(ep_iface).await? == DataFormat::RAW_QMAPV5 {
            return Ok(false);
        }
        let mut req = TlvBuilder::new().put(0x17, embedded(ep_iface));
        for (tag, v) in [
            (0x11, 2u32),
            (0x12, 9),
            (0x13, 9),
            (0x15, 30),
            (0x16, 32000),
        ] {
            req = req.put(tag, v.to_le_bytes());
        }
        self.request(0x20, req).await?;
        ensure!(
            self.get_data_format(ep_iface).await? == DataFormat::RAW_QMAPV5,
            "WDA 数据格式回读不匹配"
        );
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn preserves_kernel_coalescing() {
        let (wda, mut mock) = crate::mock::Mock::pair::<26>();
        let response = TlvBuilder::new()
            .put(0x11, 2u32.to_le_bytes())
            .put(0x12, 9u32.to_le_bytes())
            .put(0x13, 9u32.to_le_bytes())
            .put(0x1c, [1, 1]);
        let (changed, request) =
            tokio::join!(wda.ensure_data_format(7), mock.reply(0x21, response));
        assert_eq!(
            request.tlvs.require(0x10).unwrap(),
            [4, 0, 0, 0, 7, 0, 0, 0]
        );
        assert!(!changed.unwrap());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), mock.next())
                .await
                .is_err()
        );
    }
}
