use super::*;
use mu5250_proto::{
    esim::{ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::DownloadStage,
    sms::SmsMessage,
};
use mu5250_qmi::{
    codec::Frame,
    dms::Dms,
    euicc::{Es9Client, EuiccManager, TrustProfile},
    uim::Uim,
    wds::{DialOptions, PacketStatus, Settings, Wds, WdsDialer},
    wms::{pdu, Incoming, Wms},
};
use mu5250_sys::ipa;
use tokio::sync::broadcast::error::TryRecvError;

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
        let settings = dialer
            .dial(&DialOptions {
                apn: c.apn.clone(),
                subscription,
                profile: None,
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
async fn require_active(slot: SimSlot) -> Result<Wms> {
    ensure!(slot == active().await?, "请先切换到目标 SIM 卡");
    Wms::connect().await
}
pub async fn slots() -> Result<Vec<SimSlotInfo>> {
    let uim = Uim::connect().await?;
    let status = uim.card_status().await?;
    let active = status.active_slot().await?;
    let mut slots = vec![];
    for (card, slot) in status.cards.iter().zip([SimSlot::Slot1, SimSlot::Slot2]) {
        let mut eid = None;
        let mut iccid = None;
        let kind = match card.state {
            0 => SimKind::Empty,
            1 => {
                iccid = uim.iccid(slot).await.ok();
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
            active: Some(slot) == active,
            kind,
            iccid,
            eid,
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
            let records = require_active(*slot).await?.list(*slot).await?;
            return Ok(IpcResponse::SmsList {
                messages: records.into_iter().map(|r| r.message).collect(),
            });
        }
        SendSms { message } => {
            let ids = require_active(message.slot).await?.send(message).await?;
            return Ok(IpcResponse::SmsSent {
                id: ids.first().copied().map(u32::from),
            });
        }
        DeleteSms { slot, id } => {
            let wms = require_active(*slot).await?;
            let record = wms
                .list(*slot)
                .await?
                .into_iter()
                .find(|r| r.message.id == *id)
                .context("没有该短信")?;
            for part in record.ids.into_iter().rev() {
                wms.delete(part).await?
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

async fn incoming(app: &App) -> Result<()> {
    let wms = Wms::connect().await?;
    let mut events = wms.subscribe();
    if app.takeover() {
        wms.set_routes().await?
    }
    wms.set_event_report(true).await?;
    loop {
        let frame = events.recv().await?;
        let Ok(event) = Incoming::parse(&frame) else {
            continue;
        };
        let slot = active().await?;
        let message = match event {
            Incoming::Stored(id) => {
                let Some(r) = wms
                    .list(slot)
                    .await?
                    .into_iter()
                    .find(|r| r.ids.contains(&id))
                else {
                    continue;
                };
                r.message
            }
            Incoming::Transfer {
                transaction, pdu, ..
            } => {
                let p = pdu::decode(&pdu)?;
                SmsMessage {
                    slot,
                    id: transaction,
                    direction: p.direction,
                    number: p.number,
                    text: p.text,
                    timestamp_ms: p.timestamp_ms,
                    read: false,
                }
            }
        };
        app.emit(IpcEvent::SmsReceived { message })
    }
}
pub async fn sms_events(app: App) {
    loop {
        let _ = incoming(&app).await;
        tokio::time::sleep(Duration::from_secs(5)).await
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
pub async fn observe_signal(app: App) {
    loop {
        if let Ok(nas) = Nas::connect().await {
            let mut indications = nas.subscribe();
            loop {
                let (reg, signals, carriers) =
                    tokio::join!(nas.registration(), nas.signal_info(), nas.carriers());
                if reg.is_err() && signals.is_err() && carriers.is_err() {
                    break;
                }
                let mut cells = carriers.unwrap_or_default();
                for signal in signals.unwrap_or_default() {
                    if let Some(cell) = cells.iter_mut().find(|c| c.rat == signal.rat) {
                        cell.rsrp_dbm_x10 = signal.rsrp_dbm_x10;
                        cell.rsrq_db_x10 = signal.rsrq_db_x10;
                        cell.sinr_db_x10 = signal.sinr_db_x10;
                    } else {
                        cells.push(signal)
                    }
                }
                let mut cells = cells.into_iter();
                app.snapshot.send_modify(|s| {
                    s.modem.carrier = reg.ok().and_then(|r| r.name);
                    s.modem.primary = cells.next();
                    s.modem.ca = cells.collect();
                });
                if !app.takeover() {
                    let settings = async { Wds::connect().await?.current_settings().await }
                        .await
                        .ok();
                    app.snapshot.send_modify(|s| {
                        s.modem.ipv4 = settings.as_ref().and_then(|v| v.ipv4);
                        s.modem.ipv6 = settings.and_then(|v| v.ipv6.map(|v| v.0));
                        s.modem.connected = s.modem.ipv4.is_some() || s.modem.ipv6.is_some();
                    })
                }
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
