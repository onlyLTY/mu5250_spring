use super::*;
use mu5250_proto::{
    esim::{ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::DownloadStage,
    sms::{SmsDirection, SmsMessage},
    telemetry::{CellTelemetry, DeviceIdentity, ModemTelemetry, Rat},
};
use mu5250_qmi::{
    codec::Frame,
    dms::Dms,
    euicc::{Es9Client, EuiccManager, TrustProfile},
    nas::{self, CellLocation, HstInfo, NrCa, QosInfo, Registration},
    uim::Uim,
    wds::{PacketStatus, ProfileDialOptions, Settings, WdsDialer},
    wms::{assemble, pdu, Incoming, Part, SmsRecord, Wms},
};
use mu5250_sys::ipa;
use std::collections::VecDeque;
use tokio::{sync::broadcast::error::TryRecvError, time::Instant};

mod sms;
#[cfg(test)]
pub(crate) use sms::tests as sms_tests;
pub(super) use sms::Sms;

pub(super) fn dial_options(c: &ModemConfig) -> ProfileDialOptions {
    let mut opt = ProfileDialOptions {
        apn: c.effective_apn().map(str::to_owned),
        ..Default::default()
    };
    if let Some(profile) = c.active_apn_profile() {
        opt.username.clone_from(&profile.username);
        opt.password = profile.password.as_ref().map(|p| p.expose().to_owned());
        opt.auth = profile.auth;
        opt.ip_type = profile.ip_type;
    }
    opt
}

pub struct Link {
    dialer: WdsDialer,
    events: [broadcast::Receiver<Frame>; 2],
    pub settings: [Settings; 2],
}
impl Link {
    pub async fn dial(c: &ModemConfig) -> Result<Self> {
        let (ep, rx, tx) = ipa::init_rmnet()?;
        let mut dialer = WdsDialer::connect(ep, rx, tx).await?;
        let subscription = active().await.ok();
        if let Err(e) = nas::enable_qos_log().await {
            tracing::debug!("开启基带 QoS 日志缓存失败，{e:#}");
        }
        let settings = dialer
            .dial(ProfileDialOptions {
                subscription,
                ..dial_options(c)
            })
            .await?;
        let events = dialer.subscribe();
        Ok(Self {
            dialer,
            events,
            settings: [
                settings.ipv4.unwrap_or_default(),
                settings.ipv6.unwrap_or_default(),
            ],
        })
    }
    pub fn lost(&mut self) -> bool {
        let active = [
            self.settings[0].ipv4.is_some(),
            self.settings[1].ipv6.is_some(),
        ];
        for (stream, active) in self.events.iter_mut().zip(active) {
            if !active {
                continue;
            }
            loop {
                match stream.try_recv() {
                    Ok(frame) => {
                        if PacketStatus::parse(&frame)
                            .is_ok_and(|st| st.status == 1 || st.reconfigure)
                        {
                            return true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(_) => return true,
                }
            }
        }
        false
    }
    pub async fn stop(&mut self) -> Result<()> {
        self.dialer.stop().await
    }
}
async fn active() -> Result<SimSlot> {
    Uim::connect()
        .await?
        .card_status()
        .await?
        .active_slot()
        .await?
        .context("没有活动 SIM 卡")
}

fn identity_from_files(d: &dyn Device) -> DeviceIdentity {
    let read = |path: &str| {
        d.read(path)
            .map(|v| v.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let wifi_mac = ["wlan2", "wlan0"].into_iter().find_map(|name| {
        read(&format!("/sys/class/net/{name}/address")).filter(|mac| valid_mac(mac))
    });
    let stock_version = read("/etc/config/zwrt_zte_dm").and_then(|config| {
        config.lines().find_map(|line| {
            let (kind, rest) = line.trim().split_once(char::is_whitespace)?;
            let (key, value) = rest.trim_start().split_once(char::is_whitespace)?;
            let value = value.trim().trim_matches(['\'', '"']);
            (kind == "option" && key == "oldversion" && !value.is_empty()).then(|| value.to_owned())
        })
    });
    DeviceIdentity {
        model: "MU5250".into(),
        product_name: "MU5250 (U60 Pro) 5G 移动热点".into(),
        manufacturer: "中兴通讯股份有限公司".into(),
        serial: read("/sys/kernel/config/usb_gadget/g1/strings/0x409/serialnumber"),
        wifi_mac,
        stock_version,
        os_version: concat!("MU5250 Spring ", env!("CARGO_PKG_VERSION")).into(),
        rated_wh: "38.32Wh".into(),
        rated_detail: "38.32Wh (9800mAh · 3.91V)".into(),
        typical_capacity: "10000mAh".into(),
        ..Default::default()
    }
}

pub async fn device_identity(d: &dyn Device) -> DeviceIdentity {
    let mut identity = identity_from_files(d);
    let info = async { Dms::connect().await?.info().await };
    let sim = async {
        let uim = Uim::connect().await?;
        let slot = uim
            .card_status()
            .await?
            .active_slot()
            .await?
            .context("没有活动 SIM 卡")?;
        uim.iccid(slot).await
    };
    let wait = Duration::from_secs(4);
    let (info, sim) = tokio::join!(
        tokio::time::timeout(wait, info),
        tokio::time::timeout(wait, sim)
    );
    if let Ok(Ok(info)) = info {
        identity.imei = Some(info.imei);
        identity.modem_firmware = Some(info.firmware);
    }
    identity.iccid = sim.ok().and_then(Result::ok);
    identity
}
pub async fn slots() -> Result<Vec<SimSlotInfo>> {
    let uim = Uim::connect().await?;
    let status = uim.card_status().await?;
    let active = status.active_slot().await?;
    let mut slots = vec![];
    for (card, slot) in status.cards.iter().zip([SimSlot::Slot1, SimSlot::Slot2]) {
        let mut eid = None;
        let mut iccid = None;
        let mut msisdn = None;
        let is_active = Some(slot) == active;
        let kind = match card.state {
            0 => SimKind::Empty,
            1 => {
                iccid = uim.iccid(slot).await.ok();
                if is_active {
                    msisdn = tokio::time::timeout(Duration::from_secs(2), async {
                        Dms::connect().await?.msisdn().await
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten();
                }
                if let Ok(mut m) = EuiccManager::open(uim.clone(), slot).await {
                    eid = m.get_eid().await.ok();
                    m.close().await?;
                }
                match (slot, eid.is_some(), iccid.is_some()) {
                    (SimSlot::Slot1, true, _) => SimKind::RemovableEuicc,
                    (SimSlot::Slot2, true, _) => SimKind::EmbeddedEuicc,
                    (_, false, true) => SimKind::Uicc,
                    _ => SimKind::Unknown,
                }
            }
            _ => SimKind::Unknown,
        };
        slots.push(SimSlotInfo {
            slot,
            active: is_active,
            kind,
            iccid,
            eid,
            msisdn,
        })
    }
    Ok(slots)
}
pub async fn switch(slot: SimSlot) -> Result<()> {
    let status = Uim::connect().await?.switch_slot(slot).await?;
    ensure!(
        status.active_slot().await? == Some(slot),
        "切卡后活动卡槽不匹配"
    );
    Ok(())
}

pub async fn command(app: &App, id: u64, req: IpcRequest) -> Result<IpcResponse> {
    use IpcRequest::*;
    let slot = match &req {
        ListSms { slot } => {
            let messages = if app.takeover() {
                app.sms.list_stored(*slot).await
            } else {
                let (_, records) = app.sms.list_sms(*slot).await?;
                records.into_iter().map(|r| r.message).collect()
            };
            return Ok(IpcResponse::SmsList { messages });
        }
        MarkSmsRead { slot, ids } => {
            app.mark_inbox_read(*slot, ids).await?;
            return Ok(IpcResponse::Ok);
        }
        SendSms { message } => {
            let wms = app.sms.connect(message.slot).await?;
            let ids = wms.send(message).await?;
            if app.takeover() {
                let sent = SmsMessage {
                    id: 0,
                    slot: message.slot,
                    direction: SmsDirection::Outgoing,
                    number: message.to.clone(),
                    text: message.text.clone(),
                    timestamp_ms: Some(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64,
                    ),
                    read: true,
                };
                if let Err(e) = app.sms.store_local(sent).await {
                    tracing::warn!("短信已发送，保存发件记录失败，{e:#}");
                }
            }
            return Ok(IpcResponse::SmsSent {
                id: ids.first().copied().map(u32::from),
            });
        }
        DeleteSms { slot, id } => {
            if app.takeover() {
                app.sms.delete_stored(*slot, *id).await?;
            } else {
                app.sms.delete_sms(*slot, *id).await?;
            }
            return Ok(IpcResponse::Ok);
        }
        ListSimSlots => {
            return Ok(IpcResponse::SimSlots {
                slots: slots().await?,
            })
        }
        GetEuiccInfo { slot }
        | ListEsimProfiles { slot }
        | EnableEsimProfile { slot, .. }
        | DisableEsimProfile { slot, .. }
        | RenameEsimProfile { slot, .. }
        | DeleteEsimProfile { slot, .. }
        | DownloadAndInstallEsimProfile { slot, .. }
        | ListEsimNotifications { slot }
        | ReportEsimNotification { slot, .. } => *slot,
        _ => anyhow::bail!("不支持的卡操作"),
    };
    let mut m = EuiccManager::connect(slot).await?;
    let result: Result<IpcResponse> = async {
        match req {
            GetEuiccInfo { .. } => {
                return Ok(IpcResponse::EuiccInfo {
                    info: m.info().await?,
                })
            }
            ListEsimProfiles { .. } => {
                return Ok(IpcResponse::EsimProfiles {
                    slot,
                    profiles: m.get_profiles_info().await?,
                })
            }
            ListEsimNotifications { .. } => {
                return Ok(IpcResponse::EsimNotifications {
                    slot,
                    notifications: m.list_notifications().await?,
                })
            }
            ReportEsimNotification { sequence, .. } => {
                m.report_notification(&Es9Client::new(TrustProfile::default())?, sequence)
                    .await?;
                return Ok(IpcResponse::Ok);
            }
            EnableEsimProfile { iccid, .. } => m.enable_profile(&iccid).await?,
            DisableEsimProfile { iccid, .. } => m.disable_profile(&iccid).await?,
            DeleteEsimProfile { iccid, .. } => m.delete_profile(&iccid).await?,
            RenameEsimProfile {
                iccid, nickname, ..
            } => m.set_nickname(&iccid, &nickname).await?,
            DownloadAndInstallEsimProfile {
                activation_code,
                confirmation_code,
                ..
            } => {
                let client = Es9Client::new(TrustProfile::default())?;
                let imei = Dms::connect().await?.imei().await?;
                app.emit(IpcEvent::EsimDownloadProgress {
                    slot,
                    request_id: id,
                    stage: DownloadStage::Authenticating,
                });
                let installed = m
                    .download_and_install(
                        &client,
                        &activation_code,
                        confirmation_code.as_ref(),
                        &imei,
                    )
                    .await?;
                app.emit(IpcEvent::EsimProfilesChanged { slot });
                if let Some(n) = installed.pending_notification {
                    if let Ok(list) = m.list_notifications().await {
                        if let Some(notification) = list.into_iter().find(|p| p.sequence == n) {
                            app.emit(IpcEvent::EsimNotificationPending { slot, notification })
                        }
                    }
                }
                return Ok(IpcResponse::EsimInstalled {
                    slot,
                    iccid: installed.iccid,
                });
            }
            _ => unreachable!(),
        }
        app.emit(IpcEvent::EsimProfilesChanged { slot });
        if app.config().esim.auto_report_notifications {
            if let (Ok(client), Ok(list)) = (
                Es9Client::new(TrustProfile::default()),
                m.list_notifications().await,
            ) {
                for notification in list {
                    if m.report_notification(&client, notification.sequence)
                        .await
                        .is_err()
                    {
                        app.emit(IpcEvent::EsimNotificationPending { slot, notification });
                    }
                }
            }
        }
        Ok(IpcResponse::Ok)
    }
    .await;
    let closed = m.close().await;
    let value = result?;
    closed?;
    Ok(value)
}

const CONCAT_WAIT: Duration = Duration::from_secs(5);

enum SmsArrival {
    Stored(SmsRecord),
    Transfer(Part),
}

struct CompletedSms {
    message: SmsMessage,
    modem_ids: Vec<u32>,
}

impl CompletedSms {
    fn single(message: SmsMessage, stored: bool) -> Self {
        let modem_ids = if stored { vec![message.id] } else { vec![] };
        Self { message, modem_ids }
    }
}

struct PendingConcat {
    deadline: Instant,
    stored: bool,
    parts: Vec<Part>,
}

#[derive(Default)]
struct PendingSms {
    groups: VecDeque<PendingConcat>,
    // 同一批 Stored 通知可能在第一次 list 时就都已入库。
    recent: VecDeque<(Instant, SmsRecord)>,
}

impl PendingSms {
    fn complete_stored(&mut self, r: SmsRecord) -> Option<CompletedSms> {
        if r.ids.len() == 1 {
            return Some(CompletedSms {
                message: r.message,
                modem_ids: r.ids,
            });
        }
        self.groups.retain(|group| {
            !group.stored
                || group.parts[0].message.slot != r.message.slot
                || !group.parts.iter().any(|p| r.ids.contains(&p.message.id))
        });
        let now = Instant::now();
        if self.recent.iter().any(|(until, prev)| {
            *until > now
                && prev.ids == r.ids
                && prev.message.slot == r.message.slot
                && prev.message.number == r.message.number
                && prev.message.timestamp_ms == r.message.timestamp_ms
                && prev.message.text == r.message.text
        }) {
            return None;
        }
        let completed = CompletedSms {
            message: r.message.clone(),
            modem_ids: r.ids.clone(),
        };
        self.recent.push_back((now + CONCAT_WAIT, r));
        Some(completed)
    }

    fn push(&mut self, arrival: SmsArrival) -> Option<CompletedSms> {
        let stored = matches!(arrival, SmsArrival::Stored(_));
        let part = match arrival {
            SmsArrival::Stored(r) if r.complete => return self.complete_stored(r),
            SmsArrival::Stored(r) => Part {
                message: r.message,
                concat: r.concat,
            },
            SmsArrival::Transfer(p) => p,
        };
        let Some(concat) = part.concat.filter(|c| c.total > 1) else {
            return Some(CompletedSms::single(part.message, stored));
        };
        let Some(index) = self
            .groups
            .iter()
            .position(|g| g.stored == stored && g.parts[0].same_concat(&part))
        else {
            self.groups.push_back(PendingConcat {
                deadline: Instant::now() + CONCAT_WAIT,
                stored,
                parts: vec![part],
            });
            return None;
        };
        let parts = &mut self.groups[index].parts;
        if parts.iter().any(|p| p.concat == part.concat) {
            return None;
        }
        parts.push(part);
        if parts.len() != usize::from(concat.total) {
            return None;
        }
        let group = self.groups.remove(index).unwrap();
        assemble(group.parts).pop().map(|r| CompletedSms {
            message: r.message,
            modem_ids: if stored { r.ids } else { vec![] },
        })
    }

    // 等待 QMI 和重连时继续处理超时，避免取消正在进行的读取或丢弃暂存分片。
    async fn wait_for<T, F: std::future::Future<Output = ()>>(
        &mut self,
        future: impl std::future::Future<Output = T>,
        mut emit: impl FnMut(CompletedSms) -> F,
    ) -> T {
        tokio::pin!(future);
        while let Some(deadline) = self
            .groups
            .front()
            .map(|g| g.deadline)
            .into_iter()
            .chain(self.recent.front().map(|(until, _)| *until))
            .min()
        {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {}
                result = &mut future => return result,
            }
            if self
                .recent
                .front()
                .is_some_and(|(until, _)| *until == deadline)
            {
                self.recent.pop_front();
                continue;
            }
            let mut group = self.groups.pop_front().unwrap();
            group.parts.sort_by_key(|p| p.concat.unwrap().part);
            for part in group.parts {
                emit(CompletedSms::single(part.message, group.stored)).await;
            }
        }
        future.await
    }
}

async fn next_sms(events: &mut broadcast::Receiver<Frame>) -> Result<Incoming> {
    loop {
        if let Ok(event) = Incoming::parse(&events.recv().await?) {
            return Ok(event);
        }
    }
}

async fn deliver_sms(app: &App, wms: &Wms, completed: CompletedSms) -> Result<()> {
    if !app.takeover() {
        app.received_sms(completed.message);
        return Ok(());
    }
    let transfer = completed
        .modem_ids
        .is_empty()
        .then(|| completed.message.clone());
    match app
        .sms
        .ingest_incoming(wms, completed.message, completed.modem_ids)
        .await
    {
        Ok(persisted) => app.report_stored(persisted),
        Err(e) => {
            if let Some(message) = transfer {
                app.retry_transfer(message);
            }
            return Err(e);
        }
    }
    Ok(())
}

async fn expire_sms(app: &App, wms: &Wms, completed: CompletedSms) -> Result<()> {
    if !app.takeover() || completed.modem_ids.is_empty() {
        return deliver_sms(app, wms, completed).await;
    }
    // 等待期间可能已切卡、手动删除、同步腾槽或拼齐。只处理仍在原位的残片。
    let _state = app.state.lock().await;
    let slot = completed.message.slot;
    if app.sms.active_slot().await? == slot
        && wms
            .list(slot)
            .await?
            .iter()
            .any(|r| !r.complete && r.ids == completed.modem_ids && r.message == completed.message)
    {
        deliver_sms(app, wms, completed).await?;
    }
    Ok(())
}

async fn incoming(app: &App, pending: &mut PendingSms) -> Result<()> {
    let wms = Wms::connect().await?;
    let mut events = wms.subscribe();
    if app.takeover() {
        wms.set_routes().await?
    }
    wms.set_event_report(true).await?;
    if app.takeover() {
        let _state = app.state.lock().await;
        let sync = async {
            let slot = active().await?;
            app.sms.sync_slot_with_wms(&wms, slot, true).await
        };
        if let Err(e) = sync.await {
            tracing::warn!("启动同步基带短信失败，{e:#}");
        }
    }
    loop {
        let event = pending
            .wait_for(next_sms(&mut events), |completed| {
                let wms = &wms;
                async move {
                    if let Err(e) = expire_sms(app, wms, completed).await {
                        tracing::warn!("处理超时短信分片失败，{e:#}");
                    }
                }
            })
            .await?;
        // 与 IPC 的切卡和 ListSms 串行，避免读完 Stored 到腾槽之间下标被复用。
        let _state = if app.takeover() {
            Some(app.state.lock().await)
        } else {
            None
        };
        let slot = active().await?;
        let arrival = match event {
            Incoming::Stored(id) => {
                let Some(r) = wms
                    .list(slot)
                    .await?
                    .into_iter()
                    .find(|r| r.ids.contains(&id))
                else {
                    continue;
                };
                SmsArrival::Stored(r)
            }
            Incoming::Transfer {
                transaction, pdu, ..
            } => SmsArrival::Transfer(Part::from_decoded(
                slot,
                transaction,
                pdu::decode(&pdu)?,
                false,
            )),
        };
        if let Some(completed) = pending.push(arrival) {
            if let Err(e) = deliver_sms(app, &wms, completed).await {
                tracing::warn!("短信入库失败，{e:#}");
            }
        }
    }
}
pub async fn sms_events(app: App) {
    let mut pending = PendingSms::default();
    loop {
        if let Err(e) = incoming(&app, &mut pending).await {
            tracing::warn!("WMS 短信监听重连，{e:#}");
        }
        if app.takeover() {
            // 保留暂存分片，重连后在新的 WMS 会话中处理超时。
            tokio::time::sleep(CONCAT_WAIT).await;
        } else {
            pending
                .wait_for(tokio::time::sleep(CONCAT_WAIT), |m| {
                    app.received_sms(m.message);
                    std::future::ready(())
                })
                .await;
        }
    }
}

pub async fn observe_cards(app: App) {
    let mut previous = vec![];
    let mut known = [None, None];
    loop {
        if let Ok(list) = slots().await {
            let selected = list.iter().find(|s| s.active).map(|s| s.slot);
            app.snapshot.send_modify(|s| {
                if s.modem.sim_slot != selected || !list.iter().any(|i| i.active && i.eid.is_some())
                {
                    s.modem.active_esim_profile = None;
                }
                s.modem.sim_slot = selected;
            });
            if previous != list {
                app.emit(IpcEvent::SimSlotsChanged {
                    slots: list.clone(),
                });
                previous.clone_from(&list);
            }
            for (i, info) in list.into_iter().enumerate() {
                if info.eid.is_none() {
                    known[i] = None;
                    continue;
                }
                let Ok(mut m) = EuiccManager::connect(info.slot).await else {
                    continue;
                };
                let result = m.get_profiles_info().await;
                let _ = m.close().await;
                if let Ok(profiles) = result {
                    if known[i].as_ref().is_some_and(|p| p != &profiles) {
                        app.emit(IpcEvent::EsimProfilesChanged { slot: info.slot })
                    }
                    if info.active {
                        let name = profiles
                            .iter()
                            .find(|p| p.state == ProfileState::Enabled)
                            .map(|p| p.nickname.clone().unwrap_or_else(|| p.name.clone()));
                        app.snapshot
                            .send_modify(|s| s.modem.active_esim_profile = name);
                    }
                    known[i] = Some(profiles)
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}
fn merge_cells(
    reg: Option<&Registration>,
    mut cells: Vec<CellTelemetry>,
    signals: Vec<CellTelemetry>,
    location: &CellLocation,
    ca: Option<NrCa>,
) -> Vec<CellTelemetry> {
    let is_nr = |rat| matches!(rat, Some(Rat::NrSa | Rat::NrNsa));
    let nr = if cells
        .iter()
        .chain(&signals)
        .any(|c| matches!(c.rat, Some(Rat::Lte | Rat::NrNsa)))
        || matches!(location.rat, Some(Rat::Lte | Rat::NrNsa))
        || reg.is_some_and(|r| r.rat == Some(Rat::NrNsa))
    {
        Some(Rat::NrNsa)
    } else {
        Some(Rat::NrSa)
    };
    for cell in &mut cells {
        if is_nr(cell.rat) {
            cell.rat = nr;
        }
    }
    for mut signal in signals {
        if is_nr(signal.rat) {
            signal.rat = nr;
        }
        if let Some(cell) = cells.iter_mut().find(|c| c.rat == signal.rat) {
            cell.rsrp_dbm_x10 = signal.rsrp_dbm_x10;
            cell.rsrq_db_x10 = signal.rsrq_db_x10;
            cell.sinr_db_x10 = signal.sinr_db_x10;
            cell.rssi_dbm_x10 = signal.rssi_dbm_x10;
        } else {
            cells.push(signal)
        }
    }
    if let Some(NrCa { mut pcc, scells }) = ca {
        if let Some(cell) = cells.iter_mut().find(|c| c.rat == nr) {
            cell.band = cell.band.or(pcc.band);
            cell.arfcn = cell.arfcn.or(pcc.arfcn);
            cell.rssi_dbm_x10 = pcc.rssi_dbm_x10;
            cell.rsrp_dbm_x10 = cell.rsrp_dbm_x10.or(pcc.rsrp_dbm_x10);
            cell.rsrq_db_x10 = cell.rsrq_db_x10.or(pcc.rsrq_db_x10);
            cell.sinr_db_x10 = cell.sinr_db_x10.or(pcc.sinr_db_x10);
        } else if pcc.band.is_some() {
            pcc.rat = nr;
            cells.push(pcc);
        }
        for mut scell in scells {
            scell.rat = nr;
            let matching = cells.iter_mut().filter(|c| c.rat == nr).skip(1).find(|c| {
                c.arfcn.is_some()
                    && c.arfcn == scell.arfcn
                    && (c.pci.is_none() || c.pci == scell.pci)
            });
            if let Some(existing) = matching {
                scell.bandwidth_khz = scell.bandwidth_khz.or(existing.bandwidth_khz);
                *existing = scell;
            } else {
                cells.push(scell);
            }
        }
    }
    if let Some(rat) = location.rat {
        let target = if is_nr(Some(rat)) { nr } else { Some(rat) };
        // PCI 与小区识别码必须对应同一主载波，NSA 下其余 LTE 载波仍保留。
        if let Some(i) = cells.iter().position(|c| c.rat == target) {
            cells[..=i].rotate_right(1);
            cells[0].pci = location.pci.or(cells[0].pci);
        } else if location.pci.is_some() {
            cells.insert(
                0,
                CellTelemetry {
                    rat: target,
                    pci: location.pci,
                    ..Default::default()
                },
            );
        }
    }
    cells
}

fn merge_radio(
    modem: &mut ModemTelemetry,
    reg: Option<Registration>,
    cells: Vec<CellTelemetry>,
    location: CellLocation,
    qos: Result<Option<QosInfo>>,
    hst: Result<HstInfo>,
) {
    if let Some(r) = &reg {
        modem.roaming = r.roaming;
    }
    modem.cell_id = location
        .cell_id
        .or_else(|| reg.as_ref()?.cell_id.map(u64::from));
    modem.tac = location.tac.or_else(|| reg.as_ref()?.tac);
    modem.plmn = location.plmn.or_else(|| {
        let r = reg.as_ref()?;
        let mcc = r.mcc.as_deref()?;
        let mnc = r.mnc.as_deref()?;
        (mcc.len() == 3 && matches!(mnc.len(), 2 | 3)).then(|| format!("{mcc}-{mnc}"))
    });
    modem.carrier = reg.and_then(|r| r.name);
    let mut cells = cells.into_iter();
    modem.primary = cells.next();
    modem.ca = cells.collect();
    let no_service = modem.primary.is_none() && !modem.connected;
    if no_service {
        modem.hst_detected = false;
    } else if let Ok(info) = hst {
        modem.hst_detected = info.active();
    }
    // 有效的空回复会清掉旧制式的值。传输失败时只在仍联网时保留上一帧。
    let info = match qos {
        _ if no_service => None,
        Ok(info) => info,
        Err(_) if modem.connected => return,
        Err(_) => None,
    }
    .unwrap_or_default();
    modem.qos_5qi = info.qos_5qi;
    modem.ambr_dl_kbps = info.ambr_dl_kbps;
    modem.ambr_ul_kbps = info.ambr_ul_kbps;
}

async fn sample_nr_ca(
    zte: &mut Option<nas::Zte>,
    takeover: bool,
    connect: impl std::future::Future<Output = Result<nas::Zte>>,
) -> Result<Option<NrCa>> {
    let client = if let Some(client) = zte {
        client
    } else {
        let client = tokio::time::timeout(Duration::from_millis(300), connect).await??;
        if takeover {
            if let Err(e) = client.enable_qos_log().await {
                tracing::debug!("开启基带 QoS 日志缓存失败，{e:#}");
            }
        }
        zte.insert(client)
    };
    client.nr_ca().await
}

pub async fn observe_signal(app: App) {
    let mut zte = None;
    loop {
        if let Ok(nas) = Nas::connect().await {
            let mut indications = nas.subscribe();
            loop {
                let (reg, signals, carriers, location, hst, ca) = tokio::join!(
                    nas.registration(),
                    nas.signal_info(),
                    nas.carriers(),
                    nas.cell_location(),
                    nas.hst_info(),
                    sample_nr_ca(&mut zte, app.takeover(), nas::Zte::connect())
                );
                if reg.is_err() && signals.is_err() && carriers.is_err() {
                    if ca.is_err() {
                        zte = None;
                    }
                    break;
                }
                // NR-CA 和 QoS 使用不同的厂商消息，先尝试读取缓存再决定是否重连。
                let ca_failed = ca.is_err();
                if let Ok(info) = &reg {
                    if app.takeover() && !app.stopping() && info.timezone_minutes.is_some() {
                        if let Err(e) = time::apply_timezone(&Linux, info.timezone_minutes) {
                            tracing::warn!("应用网络时区失败，{e:#}");
                        }
                    }
                }
                let reg = reg.ok();
                let location = location.unwrap_or_default();
                let cells = merge_cells(
                    reg.as_ref(),
                    carriers.unwrap_or_default(),
                    signals.unwrap_or_default(),
                    &location,
                    ca.ok().flatten(),
                );
                let rat = cells
                    .first()
                    .and_then(|cell| cell.rat)
                    .or_else(|| reg.as_ref()?.rat);
                let qos = match &zte {
                    Some(client) => client.qos_info(rat).await,
                    None => Err(anyhow::anyhow!("ZTE 服务不可用")),
                };
                if ca_failed || qos.is_err() {
                    zte = None;
                }
                app.snapshot.send_modify(|s| {
                    merge_radio(&mut s.modem, reg, cells, location, qos, hst);
                });
                if let Ok(Err(_)) =
                    tokio::time::timeout(Duration::from_secs(3), indications.recv()).await
                {
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 用 SMS-DELIVER 的号码和时间戳替换 SUBMIT 头，保留编码器生成的 UDH 和正文。
    fn delivery(text: &str, reference: u8) -> Vec<Vec<u8>> {
        pdu::encode_submit("12", text, reference)
            .unwrap()
            .into_iter()
            .map(|submit| {
                let mut data = hex::decode("0000028121000842101000000023").unwrap();
                data[1] = submit[1] & 0x40;
                data.extend_from_slice(&submit[8..]);
                data
            })
            .collect()
    }

    fn arrival(stored: bool, pdus: &[Vec<u8>], order: &[usize]) -> SmsArrival {
        let part = |i: usize| {
            Part::from_decoded(
                SimSlot::Slot1,
                0x8000_0004 + i as u32,
                pdu::decode(&pdus[i]).unwrap(),
                false,
            )
        };
        let latest = part(*order.last().unwrap());
        if !stored {
            return SmsArrival::Transfer(latest);
        }
        let records = assemble(order.iter().copied().map(part).collect());
        SmsArrival::Stored(
            records
                .into_iter()
                .find(|r| r.ids.contains(&latest.message.id))
                .unwrap(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn single_sms_is_immediate_even_while_waiting_for_another() {
        for stored in [true, false] {
            let mut pending = PendingSms::default();
            let long = delivery(&"甲".repeat(72), 7);
            assert!(pending.push(arrival(stored, &long, &[0])).is_none());
            let single = delivery("验证码", 8);
            let start = Instant::now();
            let ready = pending
                .wait_for(async { arrival(stored, &single, &[0]) }, async |_| panic!())
                .await;
            assert_eq!(pending.push(ready).unwrap().message.text, "验证码");
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert_eq!(
                pending
                    .push(arrival(stored, &long, &[0, 1]))
                    .unwrap()
                    .message
                    .text,
                "甲".repeat(72)
            );
            pending
                .wait_for(tokio::time::sleep(CONCAT_WAIT), async |_| panic!())
                .await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn multipart_sms_emits_once_on_the_last_part() {
        for stored in [true, false] {
            for (text, order) in [
                ("甲".repeat(67) + "最后五个字", &[0, 1][..]),
                ("甲".repeat(67) + &"乙".repeat(67) + "丙", &[2, 0, 1][..]),
            ] {
                let mut pending = PendingSms::default();
                let pdus = delivery(&text, 42);
                assert_eq!(pdus.len(), order.len());
                for n in 1..order.len() {
                    assert!(pending.push(arrival(stored, &pdus, &order[..n])).is_none());
                    tokio::time::advance(Duration::from_millis(500)).await;
                }
                let completed = pending.push(arrival(stored, &pdus, order)).unwrap();
                assert_eq!(
                    completed.modem_ids.len(),
                    if stored { order.len() } else { 0 }
                );
                let message = completed.message;
                assert_eq!(message.text, text);
                assert_eq!(message.id, 2147483652);
                if stored {
                    // 多个 Stored 通知读到相同的完整列表。
                    assert!(pending.push(arrival(true, &pdus, order)).is_none());
                }
                pending
                    .wait_for(tokio::time::sleep(CONCAT_WAIT * 2), async |_| panic!())
                    .await;
                assert!(pending.recent.is_empty());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_sms_expires_once_five_seconds_after_first_part() {
        for stored in [true, false] {
            let mut pending = PendingSms::default();
            let pdus = delivery(&"甲".repeat(72), 9);
            let start = Instant::now();
            assert!(pending.push(arrival(stored, &pdus, &[0])).is_none());
            pending
                .wait_for(
                    tokio::time::sleep(Duration::from_millis(4999)),
                    async |_| panic!(),
                )
                .await;
            assert!(pending.push(arrival(stored, &pdus, &[0])).is_none());
            let mut sent = Vec::new();
            pending
                .wait_for(tokio::time::sleep(CONCAT_WAIT), |m| {
                    assert_eq!(m.modem_ids.len(), usize::from(stored));
                    sent.push((start.elapsed(), m.message.text));
                    std::future::ready(())
                })
                .await;
            assert_eq!(sent, [(Duration::from_secs(5), "甲".repeat(67))]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interleaved_transfers_keep_separate_deadlines_and_references() {
        let mut pending = PendingSms::default();
        let a = delivery(&("甲".repeat(134) + "尾"), 10);
        let b = delivery(&("乙".repeat(134) + "结尾部分"), 11);
        assert!(pending.push(arrival(false, &a, &[2])).is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(pending.push(arrival(false, &b, &[0])).is_none());
        assert!(pending.push(arrival(false, &b, &[2])).is_none());
        assert!(pending.push(arrival(false, &a, &[0])).is_none());
        let mut sent = Vec::new();
        pending
            .wait_for(tokio::time::sleep(Duration::from_millis(4500)), |m| {
                sent.push(m.message.text);
                std::future::ready(())
            })
            .await;
        assert_eq!(sent, ["甲".repeat(67), "尾".into()]);
        assert_eq!(
            pending.push(arrival(false, &b, &[1])).unwrap().message.text,
            "乙".repeat(134) + "结尾部分"
        );
        pending
            .wait_for(tokio::time::sleep(CONCAT_WAIT), async |_| panic!())
            .await;
    }

    #[test]
    fn identity_uses_trimmed_usb_serial_and_falls_back_to_wlan0() {
        struct Files(&'static str);
        impl Device for Files {
            fn read(&self, path: &str) -> Option<String> {
                Some(
                    match path {
                        "/sys/class/net/wlan2/address" => self.0,
                        "/sys/class/net/wlan0/address" => "02:0a:01:02:03:04\n",
                        "/sys/kernel/config/usb_gadget/g1/strings/0x409/serialnumber" => "ABC123\n",
                        "/etc/config/zwrt_zte_dm" => {
                            "config dm\n\toption version 'B32'\n\toption oldversion 'MU5250 B31'\n"
                        }
                        _ => return None,
                    }
                    .to_owned(),
                )
            }
        }
        let id = identity_from_files(&Files("00:00:00:00:00:00"));
        assert_eq!(id.serial.as_deref(), Some("ABC123"));
        assert_eq!(id.wifi_mac.as_deref(), Some("02:0a:01:02:03:04"));
        assert_eq!(id.stock_version.as_deref(), Some("MU5250 B31"));
        assert_eq!(id.rated_detail, "38.32Wh (9800mAh · 3.91V)");
        let id = identity_from_files(&Files("02:aa:bb:cc:dd:ee\n"));
        assert_eq!(id.wifi_mac.as_deref(), Some("02:aa:bb:cc:dd:ee"));
    }

    #[tokio::test]
    async fn zte_sampling_reuses_connection_and_enables_logs_once_only_in_takeover() {
        use mu5250_qmi::{codec::TlvBuilder, mock::Mock};

        for takeover in [false, true] {
            let (client, mut io) = Mock::pair::<256>();
            let mut zte = None;
            tokio::join!(
                async {
                    sample_nr_ca(&mut zte, takeover, async { Ok(client) })
                        .await
                        .unwrap();
                    sample_nr_ca(&mut zte, takeover, async { panic!("重复连接 ZTE") })
                        .await
                        .unwrap();
                    assert_eq!(
                        zte.as_ref()
                            .unwrap()
                            .qos_info(Some(Rat::Lte))
                            .await
                            .unwrap(),
                        None
                    );
                },
                async {
                    if takeover {
                        let req = io.reply(0x000d, TlvBuilder::new()).await;
                        assert_eq!(req.tlvs.u32(1).unwrap(), 0x12);
                    }
                    for _ in 0..2 {
                        io.reply(0x000b, TlvBuilder::new()).await;
                    }
                    let req = io.reply(0x000d, TlvBuilder::new()).await;
                    assert_eq!(req.tlvs.u32(1).unwrap(), 0x13);
                }
            );
        }
    }

    #[tokio::test]
    async fn rejected_log_enable_still_reads_cached_nr_qos() {
        use mu5250_qmi::{codec::TlvBuilder, mock::Mock};

        let (client, mut io) = Mock::pair::<256>();
        let mut zte = None;
        let (info, ()) = tokio::join!(
            async {
                sample_nr_ca(&mut zte, true, async { Ok(client) })
                    .await
                    .unwrap();
                zte.unwrap()
                    .qos_info(Some(Rat::NrSa))
                    .await
                    .unwrap()
                    .unwrap()
            },
            async {
                let enable = io
                    .reply(0x000d, TlvBuilder::new().put(4, [1, 0, 3, 0]))
                    .await;
                assert_eq!(enable.tlvs.u32(1).unwrap(), 0x12);
                io.reply(0x000b, TlvBuilder::new()).await;
                io.reply(0x000d, TlvBuilder::new()).await;
                let req = io.next().await;
                assert_eq!(req.msg_id, 0x000d);
                assert_eq!(req.tlvs.u32(1).unwrap(), 0x13);
                assert_eq!(&req.tlvs.get(3).unwrap()[..3], &[0, 0xb8, 2]);
                let mut packet = vec![0; 0x13];
                packet.extend(
                    hex::decode("2e020ac213000901000631200101ff01060601f4060064790006012041010108")
                        .unwrap(),
                );
                let reply = TlvBuilder::new()
                    .put(2, (packet.len() as u32).to_le_bytes())
                    .put(3, packet);
                io.emit(2, req.txn_id, req.msg_id, reply);
            }
        );
        assert_eq!(info.qos_5qi, Some(8));
        assert_eq!(info.ambr_dl_kbps, Some(500_000));
        assert_eq!(info.ambr_ul_kbps, Some(100_000));
    }

    #[test]
    fn hst_tracks_service_despite_transient_query_failures() {
        let mut modem = ModemTelemetry::default();
        let mut sample = |connected, cells, hst| {
            modem.connected = connected;
            merge_radio(
                &mut modem,
                None,
                cells,
                CellLocation::default(),
                Err(anyhow::anyhow!("QoS 不可用")),
                hst,
            );
            modem.hst_detected
        };
        let detected = || {
            Ok(HstInfo {
                lte: false,
                nr5g: true,
            })
        };
        let failed = || Err(anyhow::anyhow!("HST 请求超时"));
        assert!(sample(false, vec![CellTelemetry::default()], detected()));
        assert!(sample(true, vec![], failed()));
        assert!(!sample(true, vec![], Ok(HstInfo::default())));
        assert!(sample(true, vec![], detected()));
        assert!(!sample(false, vec![], failed()));
        assert!(!sample(false, vec![], detected()));
    }

    #[test]
    fn qos_updates_atomically_and_clears_stale_sessions() {
        let sample = |modem: &mut ModemTelemetry, rat: Option<Rat>, qos| {
            let cells = rat
                .into_iter()
                .map(|rat| CellTelemetry {
                    rat: Some(rat),
                    ..Default::default()
                })
                .collect();
            merge_radio(
                modem,
                None,
                cells,
                CellLocation::default(),
                qos,
                Ok(HstInfo::default()),
            );
        };
        let data = || {
            Ok(Some(QosInfo {
                qos_5qi: Some(8),
                ambr_dl_kbps: Some(500_000),
                ambr_ul_kbps: Some(100_000),
                dnn: Some("cmnet".into()),
            }))
        };
        let values = |m: &ModemTelemetry| (m.qos_5qi, m.ambr_dl_kbps, m.ambr_ul_kbps);
        let mut modem = ModemTelemetry {
            connected: true,
            ..Default::default()
        };
        sample(&mut modem, Some(Rat::NrSa), data());
        assert_eq!(values(&modem), (Some(8), Some(500_000), Some(100_000)));
        sample(
            &mut modem,
            Some(Rat::NrSa),
            Err(anyhow::anyhow!("QRTR 已断开")),
        );
        assert_eq!(values(&modem), (Some(8), Some(500_000), Some(100_000)));
        sample(&mut modem, Some(Rat::Lte), Ok(None));
        assert_eq!(values(&modem), (None, None, None));

        sample(&mut modem, Some(Rat::NrNsa), data());
        modem.connected = false;
        sample(&mut modem, None, data());
        assert_eq!(values(&modem), (None, None, None));
        sample(&mut modem, Some(Rat::Lte), data());
        sample(
            &mut modem,
            Some(Rat::Lte),
            Err(anyhow::anyhow!("QRTR 已断开")),
        );
        assert_eq!(values(&modem), (None, None, None));
    }

    #[test]
    fn modem_deserializes_snapshots_before_qos() {
        let modem: ModemTelemetry =
            serde_json::from_str(r#"{"connected":true,"ca":[],"apn":"cmnet"}"#).unwrap();
        assert!(modem.connected);
        assert_eq!(modem.apn.as_deref(), Some("cmnet"));
        assert_eq!(
            (modem.qos_5qi, modem.ambr_dl_kbps, modem.ambr_ul_kbps),
            (None, None, None)
        );
    }

    #[test]
    fn nsa_keeps_lte_ca_and_merges_matching_nr_scell() {
        let mut m = ModemTelemetry::default();
        let cell = |rat, arfcn| CellTelemetry {
            rat: Some(rat),
            arfcn: Some(arfcn),
            ..Default::default()
        };
        let carriers = vec![
            cell(Rat::Lte, 123),
            cell(Rat::Lte, 444),
            cell(Rat::NrNsa, 500000),
            cell(Rat::NrNsa, 620000),
        ];
        let location = CellLocation {
            rat: Some(Rat::NrNsa),
            pci: Some(989),
            cell_id: Some(0xabcdef123),
            tac: Some(0x112233),
            ..Default::default()
        };
        let ca = NrCa {
            pcc: CellTelemetry {
                band: Some(41),
                rssi_dbm_x10: Some(-752),
                ..cell(Rat::NrSa, 500000)
            },
            scells: vec![
                CellTelemetry {
                    pci: Some(7),
                    ..cell(Rat::NrSa, 620000)
                },
                cell(Rat::NrSa, 637000),
            ],
        };
        let registration = || Registration {
            mcc: Some("460".into()),
            mnc: Some("00".into()),
            cell_id: Some(10),
            tac: Some(20),
            ..Default::default()
        };
        let signal = CellTelemetry {
            rat: Some(Rat::NrSa),
            rsrp_dbm_x10: Some(-821),
            ..Default::default()
        };
        let cells = merge_cells(
            Some(&registration()),
            carriers,
            vec![signal],
            &location,
            Some(ca),
        );
        merge_radio(
            &mut m,
            Some(registration()),
            cells,
            location,
            Ok(None),
            Ok(HstInfo::default()),
        );
        let primary = m.primary.as_ref().unwrap();
        assert_eq!(primary.pci, Some(989));
        assert_eq!(primary.rssi_dbm_x10, Some(-752));
        assert_eq!(primary.rsrp_dbm_x10, Some(-821));
        assert_eq!(m.plmn.as_deref(), Some("460-00"));
        assert_eq!(m.cell_id, Some(0xabcdef123));
        assert_eq!(m.tac, Some(0x112233));
        assert_eq!(m.ca.len(), 4);
        assert_eq!(m.ca[1].rat, Some(Rat::Lte));
        assert_eq!(m.ca[2].pci, Some(7));
        assert_eq!(m.ca[3].rat, Some(Rat::NrNsa));
        merge_radio(
            &mut m,
            Some(registration()),
            vec![cell(Rat::Lte, 123)],
            CellLocation::default(),
            Ok(None),
            Ok(HstInfo::default()),
        );
        assert_eq!(m.cell_id, Some(10));
        assert_eq!(m.tac, Some(20));
        assert!(m.ca.is_empty());
        assert_eq!(m.primary.unwrap().rssi_dbm_x10, None);
    }
}
