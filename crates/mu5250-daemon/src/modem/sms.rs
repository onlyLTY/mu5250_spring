use super::{require_active, SimSlot, Wms};
use crate::{save_private, App, IpcEvent};
use anyhow::{Context, Result};
use mu5250_proto::sms::{SmsDirection, SmsMessage};
use mu5250_qmi::wms::SmsRecord;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, io::ErrorKind, path::PathBuf};
use tokio::sync::Mutex;

const MAX_MARKS: usize = 512;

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

pub(crate) struct Sms {
    path: PathBuf,
    read: Mutex<Vec<ReadMark>>,
    #[cfg(test)]
    mock: Option<(SimSlot, Wms)>,
}

impl Sms {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let mut read: Vec<ReadMark> = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        read.drain(..read.len().saturating_sub(MAX_MARKS));
        Ok(Self {
            path,
            read: Mutex::new(read),
            #[cfg(test)]
            mock: None,
        })
    }

    async fn connect(&self, slot: SimSlot) -> Result<Wms> {
        #[cfg(test)]
        if let Some((active, wms)) = &self.mock {
            anyhow::ensure!(slot == *active, "请先切换到目标 SIM 卡");
            return Ok(wms.clone());
        }
        require_active(slot).await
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
