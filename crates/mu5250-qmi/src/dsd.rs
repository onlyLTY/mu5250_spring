use crate::Client;
use anyhow::{bail, Result};
use mu5250_proto::esim::SimSlot;
pub type Dsd = Client<42>;
impl Dsd {
    pub async fn current_dds(&self) -> Result<SimSlot> {
        match self.query(0x4f).await?.u32(0x10)? {
            1 => Ok(SimSlot::Slot1),
            2 => Ok(SimSlot::Slot2),
            v => bail!("未知 DDS {v}"),
        }
    }
}
