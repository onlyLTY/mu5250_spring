use crate::{
    codec::{byte, counted, le16, sized, take, QmiError, TlvBuilder},
    Client,
};
use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::esim::SimSlot;
use serde::Serialize;
use std::time::Duration;
use tokio::{sync::Mutex, time::sleep};

pub type Uim = Client<11>;
const EMPTY: u16 = 0xffff;
// 一次切卡同时改变两个槽的会话，不能与 eUICC 逻辑通道交错。
pub(crate) static CARD_LOCK: Mutex<()> = Mutex::const_new(());
fn index(slot: SimSlot) -> usize {
    slot as usize - 1
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Application {
    pub index: u8,
    pub kind: u8,
    pub app_state: u8,
    pub aid: Vec<u8>,
}
impl Application {
    fn same(&self, other: Option<&Self>) -> bool {
        other.is_some_and(|a| a.index == self.index && a.kind == self.kind && a.aid == self.aid)
    }
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct Card {
    pub state: u8,
    pub applications: Vec<Application>,
}
#[derive(Debug, Clone, Serialize)]
pub struct CardStatus {
    pub gw: [u16; 2],
    pub cards: [Card; 2],
}
impl CardStatus {
    pub fn parse(mut data: &[u8]) -> Result<Self> {
        let primary = le16(&mut data)?;
        take(&mut data, 2)?;
        let secondary = le16(&mut data)?;
        take(&mut data, 2)?;
        let mut cards = [Card::default(), Card::default()];
        for i in 0..byte(&mut data)? as usize {
            let header = take(&mut data, 6)?;
            let mut card = Card {
                state: header[0],
                ..Default::default()
            };
            for index in 0..header[5] {
                let app = take(&mut data, 6)?;
                let aid = counted(&mut data)?.to_vec();
                take(&mut data, 7)?;
                card.applications.push(Application {
                    index,
                    kind: app[0],
                    app_state: app[1],
                    aid,
                });
            }
            if let Some(slot) = cards.get_mut(i) {
                *slot = card
            }
        }
        ensure!(data.is_empty(), "卡状态尾部多余字节");
        Ok(Self {
            gw: [primary, secondary],
            cards,
        })
    }
    pub fn selected(&self, i: usize) -> Option<&Application> {
        let card = self.cards.get(i)?;
        if card.state != 1 {
            return None;
        }
        let mut eligible = card.applications.iter().filter(|app| {
            (app.kind == 1 || app.kind == 2 && !app.aid.is_empty())
                && (self.gw[i] == EMPTY || self.gw[i] == ((i as u16) << 8) | app.index as u16)
        });
        let app = eligible.next()?;
        eligible.next().is_none().then_some(app)
    }
    fn check(&self) -> Result<()> {
        ensure!(
            (0..2).all(|i| self.gw[i] == EMPTY || self.selected(i).is_some()),
            "无法确认 GW 会话与应用的映射"
        );
        Ok(())
    }
    pub async fn active_slot(&self) -> Result<Option<SimSlot>> {
        self.check()?;
        Ok(match self.gw {
            [EMPTY, EMPTY] => None,
            [_, EMPTY] => Some(SimSlot::Slot1),
            [EMPTY, _] => Some(SimSlot::Slot2),
            _ => Some(crate::dsd::Dsd::connect().await?.current_dds().await?),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Ef {
    Iccid = 0x2fe2,
    Imsi = 0x6f07,
    Spn = 0x6f46,
}
pub fn decode_bcd(bytes: &[u8]) -> Result<String> {
    let mut out = String::new();
    let mut pad = false;
    for n in bytes.iter().flat_map(|&b| [b & 15, b >> 4]) {
        if n == 15 {
            pad = true;
            continue;
        }
        ensure!(!pad && n < 10, "BCD 数字无效");
        out.push((b'0' + n) as char);
    }
    Ok(out)
}
pub(crate) fn bcd(s: &str) -> Result<Vec<u8>> {
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "BCD 需要十进制数字"
    );
    Ok(s.as_bytes()
        .chunks(2)
        .map(|p| (p[0] - b'0') | (p.get(1).map_or(15, |v| v - b'0') << 4))
        .collect())
}
impl Uim {
    pub async fn card_status(&self) -> Result<CardStatus> {
        CardStatus::parse(self.query(0x2f).await?.require(0x10)?)
    }
    pub async fn read_transparent(&self, slot: SimSlot, file: Ef) -> Result<Vec<u8>> {
        let mut path = (file as u16).to_le_bytes().to_vec();
        path.extend(if file == Ef::Iccid {
            &[2, 0, 0x3f][..]
        } else {
            &[4, 0, 0x3f, 0xff, 0x7f][..]
        });
        let req = TlvBuilder::new()
            .put(1, [index(slot) as u8 * 2, 0])
            .put(2, path)
            .put(3, [0; 4]);
        let r = self.request(0x20, req).await?;
        let mut v = r.require(0x11)?;
        let raw = sized(&mut v)?;
        ensure!(v.is_empty() && !raw.is_empty(), "EF 数据长度错误");
        Ok(raw.to_vec())
    }
    pub async fn iccid(&self, slot: SimSlot) -> Result<String> {
        decode_bcd(&self.read_transparent(slot, Ef::Iccid).await?)
    }
    pub async fn imsi(&self, slot: SimSlot) -> Result<String> {
        let raw = self.read_transparent(slot, Ef::Imsi).await?;
        let mut data = counted(&mut raw.as_slice())?.to_vec();
        ensure!(!data.is_empty(), "IMSI 为空");
        data[0] &= 0xf0;
        Ok(decode_bcd(&data)?[1..].to_owned())
    }
    pub async fn spn(&self, slot: SimSlot) -> Result<String> {
        let raw = self.read_transparent(slot, Ef::Spn).await?;
        let mut v = &raw[1..];
        while v.last() == Some(&255) {
            v = &v[..v.len() - 1]
        }
        if let Some(text) = v.strip_prefix(&[0x80]) {
            crate::wms::pdu::utf16(text, true)
        } else {
            crate::wms::pdu::gsm_text(v)
        }
    }
    async fn change(&self, i: usize, app: Option<&Application>) -> Result<()> {
        let mut req = TlvBuilder::new().put(1, [i as u8 * 2, app.is_some() as u8]);
        if let Some(a) = app {
            let mut v = vec![i as u8 + 1, a.aid.len() as u8];
            v.extend(&a.aid);
            req = req.put(0x10, v);
        }
        self.request(0x38, req).await?;
        Ok(())
    }
    async fn observe(&self, i: usize, gw: u16) -> Result<CardStatus> {
        for n in 0..8 {
            if n > 0 {
                sleep(Duration::from_millis(250)).await
            }
            let status = self.card_status().await?;
            status.check()?;
            if status.gw[i] == gw {
                return Ok(status);
            }
        }
        bail!("UIM 未确认槽位 {} 会话状态 {gw:#06x}", i + 1)
    }
    async fn restore(&self, old: usize, before: &CardStatus) -> Result<()> {
        if before.gw[old] == EMPTY {
            return Ok(());
        }
        let previous = before.selected(old).context("原卡应用不存在")?;
        let live = self.card_status().await?;
        ensure!(
            live.gw == [EMPTY; 2] && previous.same(live.selected(old)),
            "会话或原卡已变化，停止回滚"
        );
        self.change(old, Some(previous)).await?;
        let restored = self.observe(old, before.gw[old]).await?;
        ensure!(
            restored.gw == before.gw && previous.same(restored.selected(old)),
            "回滚核对失败"
        );
        Ok(())
    }
    pub async fn switch_slot(&self, slot: SimSlot) -> Result<CardStatus> {
        let _lock = CARD_LOCK.lock().await;
        let target = index(slot);
        let old = 1 - target;
        let before = self.card_status().await?;
        before.check()?;
        let wanted = before
            .selected(target)
            .context("目标卡无唯一 SIM/USIM 应用")?;
        let mut live = before.clone();
        if before.gw[old] != EMPTY {
            self.change(old, None).await?;
            live = self.observe(old, EMPTY).await?;
        }
        if !wanted.same(live.selected(target)) {
            self.restore(old, &before).await?;
            bail!("目标卡应用已变化")
        }
        let gw = ((target as u16) << 8) | wanted.index as u16;
        if live.gw[target] == EMPTY {
            if let Err(err) = self.change(target, Some(wanted)).await {
                // 超时后激活仍可能完成，仅收到明确拒绝才能回滚。
                if err.is::<QmiError>() {
                    self.restore(old, &before)
                        .await
                        .with_context(|| format!("激活失败 ({err:#})，回滚失败"))?;
                }
                return Err(err);
            }
            live = self.observe(target, gw).await?;
        }
        ensure!(
            live.gw[target] == gw && live.gw[old] == EMPTY && wanted.same(live.selected(target)),
            "切卡回读不一致"
        );
        Ok(live)
    }
    pub async fn open_logical_channel(&self, slot: SimSlot, aid: &[u8]) -> Result<u8> {
        ensure!((1..=32).contains(&aid.len()), "AID 长度错误");
        let mut v = vec![aid.len() as u8];
        v.extend(aid);
        let ch = self
            .request(0x42, TlvBuilder::new().put(1, [slot as u8]).put(0x10, v))
            .await?
            .u8(0x10)?;
        ensure!((1..=19).contains(&ch), "逻辑通道无效");
        Ok(ch)
    }
    pub async fn send_apdu(&self, slot: SimSlot, ch: u8, apdu: &[u8]) -> Result<Vec<u8>> {
        let mut v = u16::try_from(apdu.len())?.to_le_bytes().to_vec();
        v.extend(apdu);
        let req = TlvBuilder::new()
            .put(1, [slot as u8])
            .put(2, v)
            .put(0x10, [ch]);
        let r = self
            .request_timeout(0x3b, req, Duration::from_secs(30))
            .await?;
        let mut v = r.require(0x10)?;
        let data = sized(&mut v)?;
        ensure!(v.is_empty() && data.len() >= 2, "APDU 响应长度错误");
        Ok(data.to_vec())
    }
    pub async fn close_logical_channel(&self, slot: SimSlot, ch: u8) -> Result<()> {
        self.request(0x3f, TlvBuilder::new().put(1, [slot as u8]).put(0x11, [ch]))
            .await?;
        Ok(())
    }
    pub async fn power_down(&self, slot: SimSlot) -> Result<()> {
        self.request(0x0030, TlvBuilder::new().put(1, [slot as u8]))
            .await?;
        Ok(())
    }
    pub async fn power_up(&self, slot: SimSlot) -> Result<()> {
        self.request(0x0031, TlvBuilder::new().put(1, [slot as u8]))
            .await?;
        Ok(())
    }
    pub async fn refresh(&self, slot: SimSlot) -> Result<()> {
        let _lock = CARD_LOCK.lock().await;
        self.power_down(slot).await?;
        sleep(Duration::from_millis(300)).await;
        self.power_up(slot).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn card_power_message_ids() {
        let (uim, mut io) = crate::mock::Mock::pair::<11>();
        let (res, frame) = tokio::join!(
            uim.power_down(SimSlot::Slot2),
            io.reply(0x30, TlvBuilder::new())
        );
        res.unwrap();
        assert_eq!(frame.tlvs.u8(1).unwrap(), 2);
        let (res, frame) = tokio::join!(
            uim.power_up(SimSlot::Slot1),
            io.reply(0x31, TlvBuilder::new())
        );
        res.unwrap();
        assert_eq!(frame.tlvs.u8(1).unwrap(), 1);
    }
    fn status(gw: u16) -> Vec<u8> {
        let mut v = gw.to_le_bytes().to_vec();
        v.extend([255, 255, 255, 255, 255, 255, 2]);
        for aid in [10, 20] {
            v.extend([1, 0, 0, 0, 0, 1, 2, 7, 0, 0, 0, 0, 1, aid]);
            v.extend([0; 7]);
        }
        v
    }
    #[test]
    fn parse_status() {
        let bytes = status(0);
        let s = CardStatus::parse(&bytes).unwrap();
        assert_eq!(s.gw, [0, EMPTY]);
        let app = s.selected(1).unwrap();
        assert_eq!(app.aid, [20]);
        assert_eq!(app.app_state, 7);
        for i in 0..bytes.len() {
            assert!(CardStatus::parse(&bytes[..i]).is_err())
        }
        assert_eq!(decode_bcd(&[0x98, 0x10, 0xf2]).unwrap(), "89012");
        assert!(decode_bcd(&[0xf1, 0x32]).is_err());
    }
    #[tokio::test]
    async fn rollback_rejected_activation() {
        let (client, mut modem) = crate::mock::Mock::pair::<11>();
        let read = |gw| TlvBuilder::new().put(0x10, status(gw));
        let (result, _) = tokio::join!(client.switch_slot(SimSlot::Slot2), async {
            modem.reply(0x2f, read(0)).await;
            let off = modem.reply(0x38, TlvBuilder::new()).await;
            assert_eq!(off.tlvs.require(1).unwrap(), [0, 0]);
            modem.reply(0x2f, read(EMPTY)).await;
            let on = modem.next().await;
            assert_eq!(on.tlvs.require(0x10).unwrap(), [2, 1, 20]);
            modem.emit(2, on.txn_id, 0x38, TlvBuilder::new().put(2, [1, 0, 3, 0]));
            modem.reply(0x2f, read(EMPTY)).await;
            let restore = modem.reply(0x38, TlvBuilder::new()).await;
            assert_eq!(restore.tlvs.require(0x10).unwrap(), [1, 1, 10]);
            modem.reply(0x2f, read(0)).await;
        });
        assert!(result.unwrap_err().is::<QmiError>());
    }
}
