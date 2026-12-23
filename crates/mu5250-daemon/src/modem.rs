use super::*;
use mu5250_proto::{
    esim::{ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::DownloadStage,
    sms::SmsMessage,
    telemetry::{CellTelemetry, DeviceIdentity, ModemTelemetry, Rat},
};
use mu5250_qmi::{
    codec::Frame,
    dms::Dms,
    euicc::{Es9Client, EuiccManager, TrustProfile},
    nas::{self, CellLocation, NrCa, Registration},
    uim::Uim,
    wds::{DialOptions, PacketStatus, Settings, WdsDialer},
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
fn merge_radio(
    modem: &mut ModemTelemetry,
    reg: Option<Registration>,
    mut cells: Vec<CellTelemetry>,
    signals: Vec<CellTelemetry>,
    location: CellLocation,
    ca: Option<NrCa>,
) {
    let is_nr = |rat| matches!(rat, Some(Rat::NrSa | Rat::NrNsa));
    let nr = if cells
        .iter()
        .chain(&signals)
        .any(|c| matches!(c.rat, Some(Rat::Lte | Rat::NrNsa)))
        || matches!(location.rat, Some(Rat::Lte | Rat::NrNsa))
        || reg.as_ref().is_some_and(|r| r.rat == Some(Rat::NrNsa))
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
}

pub async fn observe_signal(app: App) {
    loop {
        if let Ok(nas) = Nas::connect().await {
            let mut indications = nas.subscribe();
            loop {
                let (reg, signals, carriers, location, ca) = tokio::join!(
                    nas.registration(),
                    nas.signal_info(),
                    nas.carriers(),
                    nas.cell_location(),
                    nas::nr_ca()
                );
                if reg.is_err() && signals.is_err() && carriers.is_err() {
                    break;
                }
                if let Ok(info) = &reg {
                    if app.takeover() && !app.stopping() && info.timezone_minutes.is_some() {
                        if let Err(e) = time::apply_timezone(&Linux, info.timezone_minutes) {
                            tracing::warn!("应用网络时区失败，{e:#}");
                        }
                    }
                }
                app.snapshot.send_modify(|s| {
                    merge_radio(
                        &mut s.modem,
                        reg.ok(),
                        carriers.unwrap_or_default(),
                        signals.unwrap_or_default(),
                        location.unwrap_or_default(),
                        ca.ok().flatten(),
                    );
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
        merge_radio(
            &mut m,
            Some(registration()),
            carriers,
            vec![signal],
            location,
            Some(ca),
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
            vec![],
            CellLocation::default(),
            None,
        );
        assert_eq!(m.cell_id, Some(10));
        assert_eq!(m.tac, Some(20));
        assert!(m.ca.is_empty());
        assert_eq!(m.primary.unwrap().rssi_dbm_x10, None);
    }
}
