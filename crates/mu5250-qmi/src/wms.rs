pub mod pdu;

use crate::{
    codec::{byte, counted, le32, sized, take, Frame, QmiError, TlvBuilder},
    uim::bcd,
    Client,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    esim::SimSlot,
    sms::{SendSmsRequest, SmsMessage},
};
use std::{
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

pub type Wms = Client<5>;
static REFERENCE: AtomicU8 = AtomicU8::new(1);

// 高位区分 NV 和 UIM，避免两种存储的相同下标冲突。
fn message_id(storage: u8, index: u32) -> Result<u32> {
    ensure!(storage < 2 && index < 1 << 31, "短信存储或下标无效");
    Ok((storage as u32) << 31 | index)
}
#[derive(Debug)]
pub enum Incoming {
    Stored(u32),
    Transfer {
        transaction: u32,
        ack_required: bool,
        pdu: Vec<u8>,
    },
}
impl Incoming {
    pub fn parse(frame: &Frame) -> Result<Self> {
        ensure!(frame.flags == 4 && frame.msg_id == 1, "非 WMS 事件");
        if let Some(mut v) = frame.tlvs.get(0x10) {
            return Ok(Self::Stored(message_id(byte(&mut v)?, le32(&mut v)?)?));
        }
        let mut v = frame.tlvs.require(0x11)?;
        let ack_required = byte(&mut v)? == 0;
        let transaction = le32(&mut v)?;
        ensure!(byte(&mut v)? == 6, "非 3GPP 短信");
        Ok(Self::Transfer {
            transaction,
            ack_required,
            pdu: sized(&mut v)?.to_vec(),
        })
    }
}
#[derive(Debug)]
pub struct SmsRecord {
    pub message: SmsMessage,
    pub ids: Vec<u32>,
    pub complete: bool,
    /// 未拼齐时保留当前分片的 UDH，供接收端暂存。
    pub concat: Option<pdu::Concat>,
}
#[derive(Debug)]
pub struct Part {
    pub message: SmsMessage,
    pub concat: Option<pdu::Concat>,
}
impl Part {
    pub fn from_decoded(slot: SimSlot, id: u32, d: pdu::Decoded, read: bool) -> Self {
        Self {
            concat: d.concat,
            message: SmsMessage {
                id,
                slot,
                number: d.number,
                direction: d.direction,
                text: d.text,
                timestamp_ms: d.timestamp_ms,
                read,
            },
        }
    }

    pub fn same_concat(&self, other: &Self) -> bool {
        let (Some(a), Some(b)) = (self.concat, other.concat) else {
            return false;
        };
        a.reference == b.reference
            && a.total == b.total
            && self.message.slot == other.message.slot
            && self.message.direction == other.message.direction
            && self.message.number == other.message.number
    }
}
pub fn assemble(mut parts: Vec<Part>) -> Vec<SmsRecord> {
    let mut out = vec![];
    while let Some(first) = parts.pop() {
        let mut set = vec![first];
        if let Some(key) = set[0].concat {
            for part in 1..=key.total {
                if part == key.part {
                    continue;
                }
                if let Some(i) = parts.iter().position(|p| {
                    p.concat.is_some_and(|c| c.part == part) && p.same_concat(&set[0])
                }) {
                    set.push(parts.remove(i));
                }
            }
            set.sort_by_key(|p| p.concat.unwrap().part);
            if set.len() != key.total as usize {
                for p in set {
                    out.push(SmsRecord {
                        ids: vec![p.message.id],
                        message: p.message,
                        complete: false,
                        concat: p.concat,
                    })
                }
                continue;
            }
        }
        let ids = set.iter().map(|p| p.message.id).collect();
        let mut message = set.remove(0).message;
        for part in set {
            message.text += &part.message.text;
            message.read &= part.message.read
        }
        out.push(SmsRecord {
            message,
            ids,
            complete: true,
            concat: None,
        });
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.message.timestamp_ms));
    out
}
impl Wms {
    pub async fn set_routes(&self) -> Result<()> {
        let mut routes = vec![5, 0];
        for class in 0..5 {
            routes.extend([0, class, (class != 2) as u8, 1]);
        }
        self.request(0x32, TlvBuilder::new().put(1, routes).put(0x10, [1]))
            .await?;
        Ok(())
    }
    pub async fn set_event_report(&self, enabled: bool) -> Result<()> {
        self.request(1, TlvBuilder::new().put(0x10, [enabled as u8]))
            .await?;
        Ok(())
    }
    pub async fn list_messages(&self, storage: u8) -> Result<Vec<u32>> {
        ensure!(storage <= 1, "无效短信存储");
        let r = self
            .request(0x31, TlvBuilder::new().put(1, [storage]).put(0x11, [1]))
            .await?;
        let mut v = r.require(1)?;
        let count = le32(&mut v)? as usize;
        ensure!(v.len() == count * 5, "短信索引长度错误");
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            ids.push(message_id(storage, le32(&mut v)?)?);
            byte(&mut v)?;
        }
        Ok(ids)
    }
    pub async fn raw_read(&self, id: u32) -> Result<(u8, u8, Vec<u8>)> {
        let mut req = vec![(id >> 31) as u8];
        req.extend((id & 0x7fffffff).to_le_bytes());
        let r = self
            .request(0x22, TlvBuilder::new().put(1, req).put(0x10, [1]))
            .await?;
        let mut v = r.require(1)?;
        Ok((byte(&mut v)?, byte(&mut v)?, sized(&mut v)?.to_vec()))
    }
    pub async fn mark_read(&self, id: u32) -> Result<()> {
        let mut tag = vec![(id >> 31) as u8];
        tag.extend((id & 0x7fff_ffff).to_le_bytes());
        tag.push(0x00); // MT_READ
        self.request(0x0025, TlvBuilder::new().put(0x01, tag).put(0x10, [0x01]))
            .await?;
        Ok(())
    }
    /// WMS 使用当前 GW 订阅，slot 是调用方经 UIM/DSD 核对的活动槽位。
    pub async fn list(&self, slot: SimSlot) -> Result<Vec<SmsRecord>> {
        let mut parts = vec![];
        let mut available = false;
        for storage in 0..=1 {
            let ids = match self.list_messages(storage).await {
                Ok(ids) => ids,
                Err(e) if e.is::<QmiError>() && (storage == 0 || available) => continue,
                Err(e) => return Err(e),
            };
            available = true;
            for id in ids {
                let (tag, format, data) = self.raw_read(id).await?;
                if format != 6 {
                    continue;
                }
                let Ok(d) = pdu::decode(&data) else { continue };
                parts.push(Part::from_decoded(slot, id, d, tag != 1));
            }
        }
        Ok(assemble(parts))
    }
    pub async fn delete(&self, id: u32) -> Result<()> {
        let req = TlvBuilder::new()
            .put(1, [(id >> 31) as u8])
            .put(0x10, (id & 0x7fffffff).to_le_bytes())
            .put(0x12, [1]);
        self.request(0x24, req).await?;
        Ok(())
    }
    async fn submit(&self, data: &[u8]) -> Result<u16> {
        let mut wire = vec![6];
        wire.extend(u16::try_from(data.len())?.to_le_bytes());
        wire.extend(data);
        self.request_timeout(
            0x20,
            TlvBuilder::new().put(1, wire),
            Duration::from_secs(25),
        )
        .await?
        .u16(1)
    }
    pub async fn raw_send(&self, data: &[u8]) -> Result<u16> {
        match self.submit(data).await {
            Err(e) if e.is::<QmiError>() && data.first() == Some(&0) => {
                let r = self.query(0x34).await?;
                let mut v = r.require(1)?;
                let typ = take(&mut v, 3)?;
                let address = std::str::from_utf8(counted(&mut v)?)?;
                let digits = address.strip_prefix('+').unwrap_or(address);
                ensure!((5..=28).contains(&digits.len()), "SMSC 号码无效");
                let encoded = bcd(digits)?;
                let international = address.starts_with('+') || typ == b"145";
                let mut retry = vec![
                    1 + encoded.len() as u8,
                    if international { 0x91 } else { 0x81 },
                ];
                retry.extend(encoded);
                retry.extend(&data[1..]);
                self.submit(&retry).await
            }
            r => r,
        }
    }
    pub async fn send(&self, request: &SendSmsRequest) -> Result<Vec<u16>> {
        let pdus = pdu::encode_submit(
            &request.to,
            &request.text,
            REFERENCE.fetch_add(1, Ordering::Relaxed),
        )?;
        let mut ids = vec![];
        for pdu in pdus {
            ids.push(
                self.raw_send(&pdu)
                    .await
                    .with_context(|| format!("已提交 {} 片短信", ids.len()))?,
            );
        }
        Ok(ids)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn modify_tag_encodes_storage_index_and_gw_mode() {
        let (wms, mut io) = crate::mock::Mock::pair::<5>();
        for (id, storage) in [(0x1234_5678, 0), (0x9234_5678, 1)] {
            let (result, req) =
                tokio::join!(wms.mark_read(id), io.reply(0x0025, TlvBuilder::new()));
            result.unwrap();
            assert_eq!(
                req.tlvs.require(0x01).unwrap(),
                [storage, 0x78, 0x56, 0x34, 0x12, 0]
            );
            assert_eq!(req.tlvs.require(0x10).unwrap(), [1]);
            assert_eq!(req.tlvs.iter().count(), 2);
        }
    }

    #[tokio::test]
    async fn retry_explicit_smsc() {
        let (wms, mut io) = crate::mock::Mock::pair::<5>();
        let (id, _) = tokio::join!(wms.raw_send(&[0, 1, 2]), async {
            let req = io.next().await;
            io.emit(2, req.txn_id, 0x20, TlvBuilder::new().put(2, [1, 0, 3, 0]));
            io.reply(0x34, TlvBuilder::new().put(1, b"145\x06+12345"))
                .await;
            let retry = io.reply(0x20, TlvBuilder::new().put(1, [42, 0])).await;
            assert_eq!(
                retry.tlvs.require(1).unwrap(),
                [6, 7, 0, 4, 0x91, 0x21, 0x43, 0xf5, 1, 2]
            );
        });
        assert_eq!(id.unwrap(), 42);
    }
    #[test]
    fn incoming_and_reassembly() {
        let frame = Frame::decode(
            &Frame::encode(4, 0, 1, TlvBuilder::new().put(0x10, [1, 3, 0, 0, 0])).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            Incoming::parse(&frame).unwrap(),
            Incoming::Stored(0x80000003)
        ));
        let s = "短信".repeat(100);
        let parts = |text: &str| {
            pdu::encode_submit("1234", text, 7)
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    Part::from_decoded(SimSlot::Slot1, i as u32, pdu::decode(p).unwrap(), false)
                })
                .collect::<Vec<_>>()
        };
        let single = assemble(parts("短消息"));
        assert_eq!(single.len(), 1);
        assert!(single[0].complete);
        assert_eq!(single[0].concat, None);

        let mut missing_middle = parts(&s);
        missing_middle.remove(1);
        let partial = assemble(missing_middle);
        assert_eq!(partial.len(), 2);
        for (r, part) in partial.iter().zip([1, 3]) {
            assert!(!r.complete);
            assert_eq!(r.ids, [u32::from(part) - 1]);
            assert_eq!(
                r.concat,
                Some(pdu::Concat {
                    reference: 7,
                    total: 3,
                    part
                })
            );
        }

        let result = assemble(parts(&s));
        assert_eq!(result.len(), 1);
        assert!(result[0].complete);
        assert_eq!(result[0].concat, None);
        assert_eq!(result[0].message.text, s);
        assert_eq!(result[0].ids, [0, 1, 2]);
    }
}
