use crate::{codec::TlvBuilder, Client};
use anyhow::Result;
pub type Dpm = Client<47>;
pub(crate) fn embedded(ep_iface: u32) -> Vec<u8> {
    [4u32, ep_iface]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}
impl Dpm {
    pub async fn open_port(&self, ep_iface: u32, rx_pipe: u32, tx_pipe: u32) -> Result<()> {
        // QRTR 直接承载控制面，SDX75 只接受 hardware_data_ports。
        let mut data = vec![1];
        data.extend(embedded(ep_iface));
        data.extend(rx_pipe.to_le_bytes());
        data.extend(tx_pipe.to_le_bytes());
        self.request(0x20, TlvBuilder::new().put(0x11, data))
            .await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn hardware_only() {
        let (client, mut mock) = crate::mock::Mock::pair::<47>();
        let (r, frame) = tokio::join!(
            client.open_port(1, 2, 30),
            mock.reply(0x20, TlvBuilder::new())
        );
        r.unwrap();
        assert_eq!(frame.tlvs.iter().count(), 1);
        assert_eq!(
            frame.tlvs.require(0x11).unwrap(),
            [1, 4, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 30, 0, 0, 0]
        );
    }
}
