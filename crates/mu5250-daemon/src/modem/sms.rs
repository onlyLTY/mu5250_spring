use super::{active, SimSlot, Wms};
use crate::{save_private, App, IpcEvent};
use anyhow::{Context, Result};
use mu5250_proto::sms::{SmsDirection, SmsMessage};
use mu5250_qmi::wms::SmsRecord;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{HashSet, VecDeque},
    fs,
    io::ErrorKind,
    path::PathBuf,
};
use tokio::sync::Mutex;

const MAX_MARKS: usize = 512;
const MAX_STORED_SMS: usize = 500;
const NV_ORPHAN_HIGH_WATER: usize = 40;
const NV_ORPHAN_TARGET: usize = 35;
// UIM 下标从零开始，展示在途分片时与本地 ID 分开。NV 已使用最高位。
const UIM_TEMP_ID: u32 = 1 << 30;

#[derive(Clone, Serialize, Deserialize)]
struct StoredSms {
    id: u32,
    slot: SimSlot,
    number: String,
    direction: SmsDirection,
    text: String,
    timestamp_ms: Option<i64>,
    read: bool,
    fingerprint: String,
}

impl StoredSms {
    fn fingerprint(m: &SmsMessage) -> Result<String> {
        let data = serde_json::to_vec(&(m.slot, m.direction, &m.number, m.timestamp_ms, &m.text))?;
        Ok(hex::encode(digest(&SHA256, &data)))
    }

    fn message(&self) -> SmsMessage {
        SmsMessage {
            id: self.id,
            slot: self.slot,
            number: self.number.clone(),
            direction: self.direction,
            text: self.text.clone(),
            timestamp_ms: self.timestamp_ms.and_then(|ms| ms.try_into().ok()),
            read: self.read,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SmsStore {
    next_id: u32,
    messages: Vec<StoredSms>,
}

impl Default for SmsStore {
    fn default() -> Self {
        Self {
            next_id: 1,
            messages: Vec::new(),
        }
    }
}

impl SmsStore {
    fn merge(&mut self, mut m: SmsMessage, read: &[ReadMark]) -> Result<&StoredSms> {
        let fingerprint = StoredSms::fingerprint(&m)?;
        if let Some(i) = self
            .messages
            .iter()
            .position(|old| old.fingerprint == fingerprint)
        {
            self.messages[i].read |= m.read;
            return Ok(&self.messages[i]);
        }
        if !m.read && m.direction == SmsDirection::Incoming && !read.is_empty() {
            let mark = ReadMark::new(&m)?;
            m.read = read
                .iter()
                .any(|r| r.slot == m.slot && r.fingerprint == mark.fingerprint);
        }
        anyhow::ensure!(
            (1..UIM_TEMP_ID).contains(&self.next_id),
            "本地短信 ID 已耗尽"
        );
        self.messages.push(StoredSms {
            id: self.next_id,
            slot: m.slot,
            number: m.number,
            direction: m.direction,
            text: m.text,
            timestamp_ms: m.timestamp_ms.map(i64::try_from).transpose()?,
            read: m.read,
            fingerprint,
        });
        self.next_id += 1;
        Ok(self.messages.last().unwrap())
    }

    fn trim(&mut self) {
        self.messages
            .sort_unstable_by_key(|m| Reverse((m.timestamp_ms, m.id)));
        self.messages.truncate(MAX_STORED_SMS);
    }
}

fn nv_parts(r: &SmsRecord) -> usize {
    r.ids.iter().filter(|id| *id >> 31 == 1).count()
}

fn select_records(records: Vec<SmsRecord>) -> (Vec<SmsRecord>, Vec<SmsMessage>) {
    let (mut ready, mut partial): (Vec<_>, Vec<_>) = records.into_iter().partition(|r| r.complete);
    let mut nv: usize = partial.iter().map(nv_parts).sum();
    let mut pending = Vec::new();
    let overflow = nv >= NV_ORPHAN_HIGH_WATER;
    partial.sort_unstable_by_key(|r| (r.message.timestamp_ms, r.message.id));
    for mut record in partial {
        let count = nv_parts(&record);
        if overflow && nv > NV_ORPHAN_TARGET && count > 0 {
            nv -= count;
            ready.push(record);
        } else {
            if record.message.id < UIM_TEMP_ID {
                record.message.id |= UIM_TEMP_ID;
            }
            pending.push(record.message);
        }
    }
    (ready, pending)
}

async fn drain_parts(wms: &Wms, ids: Vec<u32>) {
    for id in ids {
        if let Err(e) = wms.delete(id).await {
            tracing::warn!(id, "短信已落盘，清理基带分片失败，{e:#}");
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReadMark {
    slot: SimSlot,
    id: u32,
    fingerprint: String,
}

impl ReadMark {
    fn new(message: &SmsMessage) -> Result<Self> {
        // 存储下标会复用。用摘要区分同一位置的新短信，状态文件不保存号码和正文。
        let data = serde_json::to_vec(&(&message.number, message.timestamp_ms, &message.text))?;
        Ok(Self {
            slot: message.slot,
            id: message.id,
            fingerprint: hex::encode(digest(&SHA256, &data)),
        })
    }
}

#[derive(Default)]
struct Delivery {
    reported: VecDeque<u32>,
    transfers: VecDeque<SmsMessage>,
}

pub(crate) struct Sms {
    path: PathBuf,
    read: Mutex<Vec<ReadMark>>,
    store_path: PathBuf,
    store: Mutex<SmsStore>,
    sync_lock: Mutex<()>,
    delivery: std::sync::Mutex<Delivery>,
    #[cfg(test)]
    mock: Option<(SimSlot, Wms)>,
}

impl Sms {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let mut sms = Self::open_monitor(path)?;
        match fs::read(&sms.store_path) {
            Ok(bytes) => *sms.store.get_mut() = serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(sms)
    }

    pub(crate) fn open_monitor(path: PathBuf) -> Result<Self> {
        let mut read: Vec<ReadMark> = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        read.drain(..read.len().saturating_sub(MAX_MARKS));
        Ok(Self {
            store_path: path.with_file_name("sms_store.json"),
            store: Mutex::default(),
            sync_lock: Mutex::new(()),
            delivery: std::sync::Mutex::default(),
            path,
            read: Mutex::new(read),
            #[cfg(test)]
            mock: None,
        })
    }

    // 所有写入均先取 sync_lock。只在复制和发布快照时持有 store 锁。
    async fn commit(&self, mut next: SmsStore) -> Result<()> {
        next.trim();
        save_private(&self.store_path, &serde_json::to_vec(&next)?)?;
        *self.store.lock().await = next;
        Ok(())
    }

    async fn local_messages(&self, slot: SimSlot) -> Vec<SmsMessage> {
        self.store
            .lock()
            .await
            .messages
            .iter()
            .filter(|m| m.slot == slot)
            .map(StoredSms::message)
            .collect()
    }

    async fn sync_from_modem(
        &self,
        wms: &Wms,
        slot: SimSlot,
        drain: bool,
    ) -> Result<Vec<SmsMessage>> {
        let _sync = self.sync_lock.lock().await;
        let (ready, pending) = select_records(wms.list(slot).await?);
        if !ready.is_empty() {
            let mut next = self.store.lock().await.clone();
            let mut ids = Vec::new();
            {
                let read = self.read.lock().await;
                for r in ready {
                    next.merge(r.message, &read)?;
                    ids.extend(r.ids);
                }
            }
            self.commit(next).await?;
            if drain {
                drain_parts(wms, ids).await;
            }
        }
        Ok(pending)
    }

    pub(super) async fn sync_slot_with_wms(
        &self,
        wms: &Wms,
        slot: SimSlot,
        drain: bool,
    ) -> Result<Vec<SmsMessage>> {
        let mut messages = self.sync_from_modem(wms, slot, drain).await?;
        messages.extend(self.local_messages(slot).await);
        messages.sort_unstable_by_key(|m| Reverse((m.timestamp_ms, m.id)));
        Ok(messages)
    }

    pub(super) async fn list_stored(&self, slot: SimSlot) -> Vec<SmsMessage> {
        if let Ok(wms) = self.connect(slot).await {
            match self.sync_slot_with_wms(&wms, slot, true).await {
                Ok(messages) => return messages,
                Err(e) => tracing::warn!("同步基带短信失败，使用本地记录，{e:#}"),
            }
        }
        self.local_messages(slot).await
    }

    pub(super) async fn ingest_incoming(
        &self,
        wms: &Wms,
        message: SmsMessage,
        modem_ids: Vec<u32>,
    ) -> Result<SmsMessage> {
        let _sync = self.sync_lock.lock().await;
        let persisted = self.save_message(message).await?;
        drain_parts(wms, modem_ids).await;
        Ok(persisted)
    }

    pub(super) async fn store_local(&self, message: SmsMessage) -> Result<SmsMessage> {
        let _sync = self.sync_lock.lock().await;
        self.save_message(message).await
    }

    async fn save_message(&self, message: SmsMessage) -> Result<SmsMessage> {
        let mut next = self.store.lock().await.clone();
        let persisted = next.merge(message, &self.read.lock().await)?.message();
        self.commit(next).await?;
        Ok(persisted)
    }

    async fn mark_stored(
        &self,
        slot: SimSlot,
        ids: &[u32],
        forwarded: Option<&SmsMessage>,
    ) -> Result<Vec<u32>> {
        let _sync = self.sync_lock.lock().await;
        let mut next = self.store.lock().await.clone();
        let mut ids = ids.to_vec();
        if let Some(m) = forwarded {
            let fp = StoredSms::fingerprint(m)?;
            if let Some(found) = next.messages.iter().find(|r| r.fingerprint == fp) {
                ids = vec![found.id];
            } else {
                // 转发期间短信可能已被用户删除。不要重新插入或标记同号的另一条短信。
                return Ok(ids);
            }
        }
        let mut changed = false;
        for m in &mut next.messages {
            if m.slot == slot
                && m.direction == SmsDirection::Incoming
                && !m.read
                && (ids.is_empty() || ids.contains(&m.id))
            {
                m.read = true;
                changed = true;
            }
        }
        if changed {
            self.commit(next).await?;
        }
        Ok(ids)
    }

    pub(super) async fn delete_stored(&self, slot: SimSlot, id: u32) -> Result<()> {
        let _sync = self.sync_lock.lock().await;
        let mut next = self.store.lock().await.clone();
        if let Some(i) = next
            .messages
            .iter()
            .position(|m| m.slot == slot && m.id == id)
        {
            next.messages.remove(i);
            return self.commit(next).await;
        }
        anyhow::ensure!(self.active_slot().await? == slot, "没有该短信");
        let wms = self.wms().await?;
        let raw_id = if id >> 30 == 1 { id & !UIM_TEMP_ID } else { id };
        let record = wms
            .list(slot)
            .await?
            .into_iter()
            .find(|r| r.message.id == raw_id)
            .context("没有该短信")?;
        for part in record.ids.into_iter().rev() {
            wms.delete(part).await?;
        }
        Ok(())
    }

    pub(super) async fn active_slot(&self) -> Result<SimSlot> {
        #[cfg(test)]
        if let Some((slot, _)) = &self.mock {
            return Ok(*slot);
        }
        active().await
    }

    async fn wms(&self) -> Result<Wms> {
        #[cfg(test)]
        if let Some((_, wms)) = &self.mock {
            return Ok(wms.clone());
        }
        Wms::connect().await
    }

    pub(super) async fn connect(&self, slot: SimSlot) -> Result<Wms> {
        anyhow::ensure!(slot == self.active_slot().await?, "请先切换到目标 SIM 卡");
        self.wms().await
    }

    async fn update(&self, edit: impl FnOnce(&mut Vec<ReadMark>)) -> Result<()> {
        let mut read = self.read.lock().await;
        let mut next = read.clone();
        edit(&mut next);
        next.drain(..next.len().saturating_sub(MAX_MARKS));
        if next != *read {
            save_private(&self.path, &serde_json::to_vec(&next)?)?;
            *read = next;
        }
        Ok(())
    }

    pub(super) async fn list_sms(&self, slot: SimSlot) -> Result<(Wms, Vec<SmsRecord>)> {
        let wms = self.connect(slot).await?;
        let mut records = wms.list(slot).await?;
        let read = self.read.lock().await;
        for record in &mut records {
            let msg = &mut record.message;
            if !msg.read && msg.direction == SmsDirection::Incoming && !read.is_empty() {
                msg.read = read.contains(&ReadMark::new(msg)?);
            }
        }
        Ok((wms, records))
    }

    async fn sync_forwarded_tags(&self, mark: &ReadMark) -> Result<()> {
        let wms = self.connect(mark.slot).await?;
        for record in wms.list(mark.slot).await? {
            let msg = &record.message;
            // 直传事务号可能与存储下标重合，推送期间下标也可能被复用。
            if msg.id == mark.id
                && msg.direction == SmsDirection::Incoming
                && ReadMark::new(msg)? == *mark
            {
                write_read_tags(&wms, record.ids).await;
                break;
            }
        }
        Ok(())
    }

    pub(super) async fn delete_sms(&self, slot: SimSlot, id: u32) -> Result<()> {
        let (wms, records) = self.list_sms(slot).await?;
        let record = records
            .into_iter()
            .find(|r| r.message.id == id)
            .context("没有该短信")?;
        for part in record.ids.into_iter().rev() {
            wms.delete(part).await?;
        }
        self.update(|read| read.retain(|mark| mark.slot != slot || mark.id != id))
            .await
    }
}

async fn write_read_tags(wms: &Wms, ids: Vec<u32>) {
    for raw_id in ids {
        if let Err(e) = wms.mark_read(raw_id).await {
            tracing::warn!(raw_id, "短信标签写入失败，使用本地已读状态，{e:#}");
        }
    }
}

impl App {
    pub(super) fn report_stored(&self, message: SmsMessage) {
        let mut delivery = self.sms.delivery.lock().unwrap();
        if delivery.reported.contains(&message.id) {
            return;
        }
        delivery.reported.push_back(message.id);
        if delivery.reported.len() > MAX_STORED_SMS {
            delivery.reported.pop_front();
        }
        drop(delivery);
        self.received_sms(message);
    }

    // 直传短信没有可供重读的基带副本。磁盘暂时不可写时，由一个任务按到达顺序重试。
    pub(super) fn retry_transfer(&self, message: SmsMessage) {
        let mut delivery = self.sms.delivery.lock().unwrap();
        delivery.transfers.push_back(message);
        if delivery.transfers.len() > 1 {
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            let mut delay = 1;
            loop {
                if delay > 0 {
                    tokio::select! {
                        _ = app.stopped() => return,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(delay)) => {}
                    }
                }
                let next = app.sms.delivery.lock().unwrap().transfers.front().cloned();
                let Some(message) = next else { return };
                match app.sms.store_local(message).await {
                    Ok(stored) => {
                        app.report_stored(stored);
                        let mut delivery = app.sms.delivery.lock().unwrap();
                        delivery.transfers.pop_front();
                        if delivery.transfers.is_empty() {
                            return;
                        }
                        delay = 0;
                    }
                    Err(e) => {
                        tracing::warn!("重试保存直传短信失败，{e:#}");
                        delay = (delay * 2).clamp(1, 60);
                    }
                }
            }
        });
    }

    async fn mark_sms_read(
        &self,
        slot: SimSlot,
        ids: Vec<u32>,
        marks: Vec<ReadMark>,
    ) -> Result<()> {
        self.sms
            .update(|read| {
                for mark in marks {
                    read.retain(|old| old != &mark);
                    read.push(mark);
                }
            })
            .await?;
        self.emit(IpcEvent::SmsRead { slot, ids });
        Ok(())
    }

    pub(super) async fn mark_inbox_read(&self, slot: SimSlot, ids: &[u32]) -> Result<()> {
        if self.takeover() {
            let ids = self.sms.mark_stored(slot, ids, None).await?;
            self.emit(IpcEvent::SmsRead { slot, ids });
            return Ok(());
        }
        let (wms, records) = self.sms.list_sms(slot).await?;
        let selected: HashSet<_> = ids.iter().copied().collect();
        let mut marks = Vec::new();
        // WMS 按时间倒序返回，先插入较旧的记录，超限时保留最新的已读标记。
        for record in records.into_iter().rev() {
            let msg = &record.message;
            if msg.read
                || msg.direction != SmsDirection::Incoming
                || (!selected.is_empty() && !selected.contains(&msg.id))
            {
                continue;
            }
            write_read_tags(&wms, record.ids).await;
            marks.push(ReadMark::new(msg)?);
        }
        self.mark_sms_read(slot, ids.to_vec(), marks).await
    }

    pub(crate) async fn mark_forwarded_sms_read(&self, message: &SmsMessage) -> Result<()> {
        if self.takeover() {
            let slot = message.slot;
            let ids = self
                .sms
                .mark_stored(slot, &[message.id], Some(message))
                .await?;
            self.emit(IpcEvent::SmsRead { slot, ids });
            return Ok(());
        }
        // 直传短信可能没有存储记录，先按转发的原文持久化并通知订阅端。
        let mark = ReadMark::new(message)?;
        self.mark_sms_read(message.slot, vec![message.id], vec![mark.clone()])
            .await?;

        // 与切卡、删除等设备操作串行。
        let _state = self.state.lock().await;
        if let Err(e) = self.sms.sync_forwarded_tags(&mark).await {
            tracing::warn!("无法查询转发短信的存储记录，使用本地已读状态，{e:#}");
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
