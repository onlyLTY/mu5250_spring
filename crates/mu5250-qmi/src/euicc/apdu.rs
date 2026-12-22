use crate::{
    codec::QmiError,
    uim::{Uim, CARD_LOCK},
};
use anyhow::{bail, ensure, Result};
use mu5250_proto::esim::SimSlot;
use tokio::sync::MutexGuard;

const ISDR: [u8; 16] = [
    0xa0, 0, 0, 5, 0x59, 0x10, 0x10, 0xff, 0xff, 0xff, 0xff, 0x89, 0, 0, 1, 0,
];

#[derive(Debug, thiserror::Error)]
#[error("not_euicc：当前卡槽为普通实体 SIM 卡（未检测到 SGP.22 eUICC ISD-R 应用）")]
pub struct NotEuicc;

pub struct Channel {
    uim: Uim,
    slot: SimSlot,
    id: u8,
    lock: Option<MutexGuard<'static, ()>>,
}
impl Channel {
    pub async fn open(uim: Uim, slot: SimSlot) -> Result<Self> {
        let lock = CARD_LOCK.lock().await;
        let id = uim.open_logical_channel(slot, &ISDR).await.map_err(|err| {
            match err.downcast_ref::<QmiError>() {
                Some(QmiError::Other(0x0050 | 0x004a | 0x0010)) => err.context(NotEuicc),
                _ => err,
            }
        })?;
        Ok(Self {
            uim,
            slot,
            id,
            lock: Some(lock),
        })
    }
    pub fn slot(&self) -> SimSlot {
        self.slot
    }
    pub async fn close(mut self) -> Result<()> {
        let result = self.uim.close_logical_channel(self.slot, self.id).await;
        self.lock.take();
        result
    }
    async fn exchange(&self, mut command: Vec<u8>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut corrected = false;
        for _ in 0..1024 {
            let reply = self.uim.send_apdu(self.slot, self.id, &command).await?;
            let (data, status) = reply.split_at(reply.len() - 2);
            let (sw1, sw2) = (status[0], status[1]);
            match sw1 {
                0x6c if !corrected => {
                    if command.len() == 5 {
                        command[4] = sw2
                    } else {
                        command.push(sw2)
                    }
                    corrected = true;
                }
                0x61 => {
                    out.extend(data);
                    command = vec![0x80, 0xc0, 0, 0, sw2];
                    corrected = false;
                }
                0x90 if sw2 == 0 => {
                    out.extend(data);
                    return Ok(out);
                }
                0x91 => {
                    out.extend(data);
                    return Ok(out);
                }
                _ => bail!("eUICC APDU 失败，状态字 {sw1:02X}{sw2:02X}"),
            }
        }
        bail!("GET RESPONSE 次数超限")
    }
    pub async fn store_data(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            (1..=255 * 256).contains(&data.len()),
            "STORE DATA 分段长度越界"
        );
        let mut out = vec![];
        let chunks = data.chunks(255);
        let count = chunks.len();
        for (i, block) in chunks.enumerate() {
            let mut apdu = vec![
                0x80,
                0xe2,
                if i + 1 == count { 0x91 } else { 0x11 },
                i as u8,
                block.len() as u8,
            ];
            apdu.extend(block);
            out.extend(self.exchange(apdu).await?);
        }
        Ok(out)
    }
}
impl Drop for Channel {
    fn drop(&mut self) {
        if let (Some(lock), Ok(handle)) = (self.lock.take(), tokio::runtime::Handle::try_current())
        {
            let (uim, slot, id) = (self.uim.clone(), self.slot, self.id);
            handle.spawn(async move {
                let _ = uim.close_logical_channel(slot, id).await;
                drop(lock);
            });
        }
    }
}
#[cfg(test)]
pub(crate) async fn mock_apdu(io: &mut crate::mock::Mock, reply: &[u8]) -> Vec<u8> {
    use crate::codec::TlvBuilder;
    let mut data = (reply.len() as u16).to_le_bytes().to_vec();
    data.extend(reply);
    let frame = io.reply(0x3b, TlvBuilder::new().put(0x10, data)).await;
    frame.tlvs.require(2).unwrap()[2..].to_vec()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codec::TlvBuilder, mock::Mock};
    #[tokio::test]
    async fn isdr_open_distinguishes_physical_sim_from_other_failures() {
        for (code, not_euicc) in [(80, true), (74, true), (16, true), (3, false), (81, false)] {
            let (uim, mut io) = Mock::pair();
            let (result, ()) = tokio::join!(Channel::open(uim, SimSlot::Slot1), async {
                let req = io.next().await;
                assert_eq!(req.msg_id, 0x42);
                assert_eq!(&req.tlvs.require(0x10).unwrap()[1..], &ISDR);
                io.emit(
                    2,
                    req.txn_id,
                    0x42,
                    TlvBuilder::new().put(2, [1, 0, code, 0]),
                );
            });
            let err = result.err().unwrap();
            assert_eq!(err.is::<NotEuicc>(), not_euicc);
            assert_eq!(err.to_string().contains("not_euicc"), not_euicc);
            assert_eq!(
                err.downcast_ref::<QmiError>(),
                Some(&QmiError::from(u16::from(code)))
            );
        }
    }

    #[tokio::test]
    async fn segments_and_get_response() {
        let (uim, mut io) = Mock::pair();
        tokio::join!(
            async {
                let mut ch = Channel::open(uim, SimSlot::Slot2).await.unwrap();
                assert_eq!(ch.store_data(&[0xaa; 256]).await.unwrap(), [1, 2, 3]);
                ch.close().await.unwrap();
            },
            async {
                let open = io.reply(0x42, TlvBuilder::new().put(0x10, [3])).await;
                assert_eq!(&open.tlvs.require(0x10).unwrap()[1..], &ISDR);
                let first = mock_apdu(&mut io, &[0x90, 0]).await;
                assert_eq!(&first[..5], [0x80, 0xe2, 0x11, 0, 255]);
                assert_eq!(
                    mock_apdu(&mut io, &[1, 0x61, 0]).await,
                    [0x80, 0xe2, 0x91, 1, 1, 0xaa]
                );
                assert_eq!(mock_apdu(&mut io, &[0x6c, 2]).await, [0x80, 0xc0, 0, 0, 0]);
                assert_eq!(
                    mock_apdu(&mut io, &[2, 3, 0x90, 0]).await,
                    [0x80, 0xc0, 0, 0, 2]
                );
                let close = io.reply(0x3f, TlvBuilder::new()).await;
                assert_eq!(close.tlvs.u8(0x11).unwrap(), 3);
            }
        );
    }
    #[tokio::test]
    async fn drop_after_error_closes_channel() {
        let (uim, mut io) = Mock::pair();
        tokio::join!(
            async {
                let mut ch = Channel::open(uim, SimSlot::Slot1).await.unwrap();
                assert!(ch.store_data(&[1]).await.is_err());
            },
            async {
                io.reply(0x42, TlvBuilder::new().put(0x10, [1])).await;
                mock_apdu(&mut io, &[0x6a, 0x82]).await;
                io.reply(0x3f, TlvBuilder::new()).await;
            }
        );
    }
}
