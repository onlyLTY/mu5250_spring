use crate::{
    ipc_client::{initial_requests, Update},
    model,
    wallpaper::{self, WaveformHistory, WALLPAPER_COUNT},
    Action, MainWindow,
};
use mu5250_proto::{
    config::{
        BandSelection, ChargePolicy, NetworkMode, ProxyMode, UsbMode, WifiBand, WifiBandwidth,
        WifiConfig,
    },
    esim::{EsimProfile, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::{SmsDirection, SmsMessage},
    telemetry::{DeviceIdentity, TrafficHistory, WifiClient},
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::Model;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const SECRET_REVEAL_SECS: u64 = 15;

pub struct Controller {
    slot: SimSlot,
    slots: Vec<SimSlotInfo>,
    profiles: Vec<EsimProfile>,
    sms_messages: Vec<SmsMessage>,
    carrier: Option<String>,
    active_esim_profile: Option<String>,
    wifi_clients: Vec<WifiClient>,
    wifi_blacklist: Vec<String>,
    wifi_enabled: bool,
    wifi_ssid: String,
    wifi_band: WifiBand,
    wifi_channel: u16,
    wifi_bandwidth: WifiBandwidth,
    traffic_history: Option<TrafficHistory>,
    last_traffic_bytes: Option<(u64, u64)>,
    device_identity: Option<DeviceIdentity>,
    refresh_pending: bool,
    sms_refresh_pending: bool,
    traffic_refresh_pending: bool,
    sms_event_seen: bool,
    in_sms_inbox: bool,
    sms_read_ids: HashSet<u32>,
    sleeping: bool,
    wallpaper_id: usize,
    waveform: WaveformHistory,
    pub toast_expiry: Option<Instant>,
    pub qr_pass_expiry: Option<Instant>,
    pub identity_reveal_expiry: Option<Instant>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            slot: SimSlot::default(),
            slots: Vec::new(),
            profiles: Vec::new(),
            sms_messages: Vec::new(),
            carrier: None,
            active_esim_profile: None,
            wifi_clients: Vec::new(),
            wifi_blacklist: Vec::new(),
            wifi_enabled: true,
            wifi_ssid: "MU5250".into(),
            wifi_band: WifiBand::Ghz5,
            wifi_channel: 149,
            wifi_bandwidth: WifiBandwidth::Eht80,
            traffic_history: None,
            last_traffic_bytes: None,
            device_identity: None,
            refresh_pending: false,
            sms_refresh_pending: false,
            traffic_refresh_pending: false,
            sms_event_seen: false,
            in_sms_inbox: false,
            sms_read_ids: HashSet::new(),
            sleeping: false,
            wallpaper_id: 0,
            waveform: WaveformHistory::default(),
            toast_expiry: None,
            qr_pass_expiry: None,
            identity_reveal_expiry: None,
        }
    }
}

const NETWORKS: [NetworkMode; 4] = [
    NetworkMode::Auto,
    NetworkMode::Prefer5g,
    NetworkMode::NrOnly,
    NetworkMode::LteOnly,
];
const PROXIES: [ProxyMode; 3] = [ProxyMode::Direct, ProxyMode::Rule, ProxyMode::Global];
const CHARGES: [ChargePolicy; 3] = [
    ChargePolicy::Normal,
    ChargePolicy::Limited,
    ChargePolicy::Bypass,
];
const USB_MODES: [UsbMode; 4] = [
    UsbMode::Auto,
    UsbMode::Rndis,
    UsbMode::Charging,
    UsbMode::Debug,
];
// B31 DEFAULT_NR in mu5250-qmi/nas.rs, excluding n1. Empty LTE means all bands.
const AVOID_N1: &[u16] = &[
    2, 3, 5, 7, 8, 18, 20, 26, 28, 29, 38, 40, 41, 48, 66, 71, 75, 77, 78, 79,
];

fn sort_sms(messages: &mut [SmsMessage]) {
    messages.sort_by_key(|m| std::cmp::Reverse((m.timestamp_ms.unwrap_or(0), m.id)));
}

impl Controller {
    pub fn toast(&mut self, ui: &MainWindow, text: &str, failed: bool) {
        ui.set_toast(text.into());
        ui.set_failed(failed);
        self.toast_expiry = Some(Instant::now() + Duration::from_secs(2));
    }

    fn hide_secrets(&mut self, ui: &MainWindow) {
        self.qr_pass_expiry = None;
        self.identity_reveal_expiry = None;
        ui.set_qr_pass_revealed(false);
        ui.set_qr_pass_countdown(0);
        ui.set_identity_revealed(false);
        ui.set_identity_countdown(0);
        if let Some(id) = &self.device_identity {
            model::device_identity(ui, id, false);
        }
    }

    /// Advances toast and 15-second secret reveal timers, returning the delay until the next tick.
    pub fn tick(&mut self, ui: &MainWindow, now: Instant) -> Option<Duration> {
        let mut next: Option<Duration> = None;
        let mut schedule = |d: Duration| {
            next = Some(next.map_or(d, |cur| cur.min(d)));
        };

        if let Some(end) = self.toast_expiry {
            if now >= end {
                ui.set_toast("".into());
                self.toast_expiry = None;
            } else {
                schedule(end - now);
            }
        }

        if let Some(end) = self.qr_pass_expiry {
            if now >= end {
                self.qr_pass_expiry = None;
                ui.set_qr_pass_revealed(false);
                ui.set_qr_pass_countdown(0);
            } else {
                let rem = end.saturating_duration_since(now);
                let secs = rem.as_secs().saturating_add(u64::from(rem.subsec_nanos() > 0));
                ui.set_qr_pass_countdown(secs.clamp(1, SECRET_REVEAL_SECS) as i32);
                schedule(rem.min(Duration::from_millis(500)));
            }
        }

        if let Some(end) = self.identity_reveal_expiry {
            if now >= end {
                self.identity_reveal_expiry = None;
                ui.set_identity_revealed(false);
                ui.set_identity_countdown(0);
                if let Some(id) = &self.device_identity {
                    model::device_identity(ui, id, false);
                }
            } else {
                let rem = end.saturating_duration_since(now);
                let secs = rem.as_secs().saturating_add(u64::from(rem.subsec_nanos() > 0));
                ui.set_identity_countdown(secs.clamp(1, SECRET_REVEAL_SECS) as i32);
                schedule(rem.min(Duration::from_millis(500)));
            }
        }

        next
    }

    pub fn action(&mut self, ui: &MainWindow, action: Action, value: i32) -> Option<IpcRequest> {
        use IpcRequest::*;
        let index = value as usize;
        match action {
            Action::Timeout => {
                ui.set_timeout(value);
                self.toast(ui, "息屏时间已更新", false);
                return None;
            }
            Action::Wallpaper => {
                let id = value.rem_euclid(WALLPAPER_COUNT as i32) as usize;
                self.wallpaper_id = id;
                let theme = wallpaper::apply(ui, id);
                ui.set_waveform(self.waveform.render(theme.accent));
                if let Some(history) = &self.traffic_history {
                    model::traffic_history(ui, history, theme.accent);
                }
                self.toast(ui, &format!("壁纸已切换 · {}", theme.label), false);
                return None;
            }
            Action::Back => {
                self.in_sms_inbox = false;
                self.hide_secrets(ui);
                return None;
            }
            Action::OpenSubpage => {
                self.in_sms_inbox = value == 8;
                if value != 1 {
                    self.qr_pass_expiry = None;
                    ui.set_qr_pass_revealed(false);
                    ui.set_qr_pass_countdown(0);
                }
                if value != 11 {
                    self.identity_reveal_expiry = None;
                    ui.set_identity_revealed(false);
                    ui.set_identity_countdown(0);
                    if let Some(id) = &self.device_identity {
                        model::device_identity(ui, id, false);
                    }
                }
                if value == 8 {
                    return self.mark_unread_sms_read(ui);
                }
                if !ui.get_online() {
                    return None;
                }
                return match value {
                    1 => Some(GetWifiCredentials),
                    4 => Some(GetTrafficHistory),
                    9..=11 => Some(GetDeviceIdentity),
                    _ => None,
                };
            }
            Action::ReadSms => {
                return self.mark_sms_index_read(ui, index);
            }
            Action::ToggleQrPass => {
                if ui.get_qr_pass_revealed() {
                    self.qr_pass_expiry = None;
                    ui.set_qr_pass_revealed(false);
                    ui.set_qr_pass_countdown(0);
                } else {
                    self.qr_pass_expiry = Some(Instant::now() + Duration::from_secs(SECRET_REVEAL_SECS));
                    ui.set_qr_pass_revealed(true);
                    ui.set_qr_pass_countdown(SECRET_REVEAL_SECS as i32);
                }
                return None;
            }
            Action::ToggleIdentity => {
                if value == 0 {
                    self.identity_reveal_expiry = None;
                    ui.set_identity_revealed(false);
                    ui.set_identity_countdown(0);
                    if let Some(id) = &self.device_identity {
                        model::device_identity(ui, id, false);
                    }
                } else {
                    self.identity_reveal_expiry =
                        Some(Instant::now() + Duration::from_secs(SECRET_REVEAL_SECS));
                    ui.set_identity_revealed(true);
                    ui.set_identity_countdown(SECRET_REVEAL_SECS as i32);
                    if let Some(id) = &self.device_identity {
                        model::device_identity(ui, id, true);
                    }
                }
                return None;
            }
            Action::Brightness => {
                ui.set_brightness((ui.get_brightness() + value).clamp(10, 100));
            }
            _ => {}
        }

        if !ui.get_online() {
            self.toast(ui, "设备服务离线", true);
            return None;
        }
        let slot = self.slot;
        let req = match action {
            Action::Redial => Redial,
            Action::Network => SetNetworkMode {
                mode: *NETWORKS.get(index)?,
            },
            Action::Bands if value == 0 => UnlockBands,
            Action::Bands => LockBands {
                bands: BandSelection {
                    lte: vec![],
                    nr: if value == 1 {
                        vec![78, 41]
                    } else {
                        AVOID_N1.to_vec()
                    },
                },
            },
            Action::Roaming => SetDataRoaming {
                enabled: value != 0,
            },
            Action::Apn => {
                let apn = if value <= 0 {
                    None
                } else {
                    Some(ui.get_apn_options().row_data(index)?.to_string())
                };
                SetApn { apn }
            }
            Action::Wifi => SetWifiEnabled {
                enabled: value != 0,
            },
            Action::WifiBandwidth => {
                let bandwidth = match value {
                    20 => WifiBandwidth::Eht20,
                    40 => WifiBandwidth::Eht40,
                    80 => WifiBandwidth::Eht80,
                    160 => WifiBandwidth::Eht160,
                    _ => return None,
                };
                let (band, channel) = if matches!(bandwidth, WifiBandwidth::Eht80 | WifiBandwidth::Eht160)
                    && self.wifi_band == WifiBand::Ghz2_4
                {
                    (WifiBand::Ghz5, 149)
                } else {
                    (self.wifi_band, self.wifi_channel)
                };
                SetWifiConfig {
                    config: WifiConfig {
                        enabled: self.wifi_enabled,
                        ssid: self.wifi_ssid.clone(),
                        passphrase: None,
                        band,
                        channel,
                        bandwidth,
                        blacklist: self.wifi_blacklist.clone(),
                    },
                }
            }
            Action::WifiChannel => {
                let ch = u16::try_from(value).ok()?;
                let band = if ch >= 32 {
                    WifiBand::Ghz5
                } else {
                    WifiBand::Ghz2_4
                };
                let bandwidth = if band == WifiBand::Ghz2_4
                    && matches!(
                        self.wifi_bandwidth,
                        WifiBandwidth::Eht80 | WifiBandwidth::Eht160
                    ) {
                    WifiBandwidth::Eht40
                } else {
                    self.wifi_bandwidth
                };
                SetWifiConfig {
                    config: WifiConfig {
                        enabled: self.wifi_enabled,
                        ssid: self.wifi_ssid.clone(),
                        passphrase: None,
                        band,
                        channel: ch,
                        bandwidth,
                        blacklist: self.wifi_blacklist.clone(),
                    },
                }
            }
            Action::BlockClient => {
                let mac = self.wifi_clients.get(index)?.mac.clone();
                BlockWifiClient { mac }
            }
            Action::UnblockClient => {
                let mac = self.wifi_blacklist.get(index)?.clone();
                UnblockWifiClient { mac }
            }
            Action::Proxy => SetProxyMode {
                mode: *PROXIES.get(index)?,
            },
            Action::Charge => SetChargePolicy {
                policy: *CHARGES.get(index)?,
            },
            Action::SwapTypecRole => SwapTypecPowerRole {
                to_source: value != 0,
            },
            Action::Powerbank => SetPowerbankEnabled {
                enabled: value != 0,
            },
            Action::UsbMode => SetUsbMode {
                mode: *USB_MODES.get(index)?,
            },
            Action::Slot => SwitchSimSlot {
                slot: if value == 1 {
                    SimSlot::Slot1
                } else {
                    SimSlot::Slot2
                },
            },
            Action::Refresh => {
                self.refresh_pending = true;
                ListEsimProfiles { slot }
            }
            Action::RefreshSms => {
                self.sms_refresh_pending = true;
                ListSms { slot }
            }
            Action::RefreshTraffic => {
                self.traffic_refresh_pending = true;
                GetTrafficHistory
            }
            Action::Enable => EnableEsimProfile {
                slot,
                iccid: self.profiles.get(index)?.iccid.clone(),
            },
            Action::Brightness => SetBrightness {
                percent: ui.get_brightness() as u8,
            },
            Action::Stock => SwitchToStock,
            Action::Reboot => Reboot,
            Action::Poweroff => Shutdown,
            Action::Timeout
            | Action::Wallpaper
            | Action::OpenSubpage
            | Action::Back
            | Action::ReadSms
            | Action::ToggleQrPass
            | Action::ToggleIdentity => unreachable!(),
        };
        self.toast(ui, "正在发送请求...", false);
        Some(req)
    }

    fn sync_sim_state(&self, ui: &MainWindow) {
        let has_slot2 = self.slots.iter().any(|s| {
            s.slot == SimSlot::Slot2
                && (s.active
                    || s.iccid.is_some()
                    || s.eid.is_some()
                    || matches!(
                        s.kind,
                        SimKind::Uicc | SimKind::RemovableEuicc | SimKind::EmbeddedEuicc
                    ))
        });
        ui.set_has_slot2(has_slot2);

        let active_slot = self
            .slots
            .iter()
            .find(|s| s.active)
            .or_else(|| self.slots.iter().find(|s| s.slot == self.slot));
        let slot_is_euicc = active_slot.is_some_and(|s| {
            matches!(s.kind, SimKind::RemovableEuicc | SimKind::EmbeddedEuicc) || s.eid.is_some()
        });
        let has_esim = slot_is_euicc
            || !self.profiles.is_empty()
            || self
                .active_esim_profile
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        ui.set_has_esim(has_esim);
        if !has_esim {
            ui.set_sim_subtab(0);
        }

        let iccid = active_slot.and_then(|s| s.iccid.as_deref());
        ui.set_sim_summary(model::sim_summary(
            self.slot,
            self.carrier.as_deref(),
            iccid,
        ));
    }

    fn clear_profiles(&mut self, ui: &MainWindow) {
        self.profiles.clear();
        model::profiles(ui, &[]);
        self.sync_sim_state(ui);
    }

    fn mark_unread_sms_read(&mut self, ui: &MainWindow) -> Option<IpcRequest> {
        let mut ids = Vec::new();
        for msg in &mut self.sms_messages {
            if msg.direction == SmsDirection::Incoming && !msg.read {
                msg.read = true;
                self.sms_read_ids.insert(msg.id);
                ids.push(msg.id);
            }
        }
        if ids.is_empty() {
            return None;
        }
        model::sms_list(ui, &self.sms_messages);
        ui.get_online().then_some(IpcRequest::MarkSmsRead {
            slot: self.slot,
            ids,
        })
    }

    fn mark_sms_index_read(&mut self, ui: &MainWindow, index: usize) -> Option<IpcRequest> {
        let msg = self.sms_messages.get_mut(index)?;
        if msg.direction != SmsDirection::Incoming || msg.read {
            return None;
        }
        msg.read = true;
        let id = msg.id;
        self.sms_read_ids.insert(id);
        model::sms_list(ui, &self.sms_messages);
        ui.get_online().then_some(IpcRequest::MarkSmsRead {
            slot: self.slot,
            ids: vec![id],
        })
    }

    fn clear_slot(&mut self, ui: &MainWindow) {
        self.sms_event_seen = false;
        self.refresh_pending = false;
        self.sms_refresh_pending = false;
        self.sms_read_ids.clear();
        self.sms_messages.clear();
        ui.set_sms_open(-1);
        model::sms_list(ui, &[]);
        self.clear_profiles(ui);
    }

    fn select(&mut self, ui: &MainWindow, slot: SimSlot) -> Vec<IpcRequest> {
        ui.set_slot(slot as i32);
        if self.slot == slot {
            self.sync_sim_state(ui);
            return vec![];
        }
        self.slot = slot;
        self.clear_slot(ui);
        vec![
            IpcRequest::ListEsimProfiles { slot },
            IpcRequest::ListSms { slot },
        ]
    }

    fn slots(&mut self, ui: &MainWindow, slots: &[SimSlotInfo]) -> Vec<IpcRequest> {
        self.slots = slots.to_vec();
        if let Some(active) = slots.iter().find(|s| s.active) {
            let mut requests = self.select(ui, active.slot);
            if active.kind == SimKind::Uicc {
                self.clear_profiles(ui);
                requests.retain(|req| !matches!(req, IpcRequest::ListEsimProfiles { .. }));
            } else {
                self.sync_sim_state(ui);
            }
            requests
        } else {
            ui.set_slot(0);
            self.sync_sim_state(ui);
            vec![]
        }
    }

    pub fn sleep(&mut self, ui: &MainWindow, sleeping: bool) -> Vec<IpcRequest> {
        self.sleeping = sleeping;
        if sleeping {
            self.hide_secrets(ui);
            self.last_traffic_bytes = None;
        }
        if !ui.get_online() {
            return vec![];
        }
        if sleeping {
            vec![IpcRequest::Unsubscribe]
        } else {
            self.sms_event_seen = false;
            self.last_traffic_bytes = None;
            let mut requests: Vec<IpcRequest> = initial_requests(self.slot).into();
            requests.push(IpcRequest::GetTrafficHistory);
            requests
        }
    }

    fn push_live_sms(&mut self, ui: &MainWindow, sms: SmsMessage) {
        let open_id = usize::try_from(ui.get_sms_open())
            .ok()
            .and_then(|i| self.sms_messages.get(i))
            .map(|m| m.id);
        self.sms_messages.retain(|m| m.id != sms.id);
        self.sms_messages.insert(0, sms);
        if self.sms_messages[0].timestamp_ms.is_some() {
            sort_sms(&mut self.sms_messages);
        }
        model::sms_list(ui, &self.sms_messages);
        if let Some(id) = open_id {
            if let Some(pos) = self.sms_messages.iter().position(|m| m.id == id) {
                ui.set_sms_open(pos as i32);
            } else {
                ui.set_sms_open(-1);
            }
        }
    }

    #[cfg(test)]
    pub fn waveform_len(&self) -> usize {
        self.waveform.len()
    }

    pub fn update(&mut self, ui: &MainWindow, update: Update) -> Vec<IpcRequest> {
        use IpcRequest::*;
        use Update::*;
        match update {
            Connected(online) => {
                ui.set_online(online);
                if !online {
                    self.last_traffic_bytes = None;
                    ui.set_confirm(-1);
                    ui.set_powerbank_confirm(false);
                    ui.set_apn_picker(false);
                    ui.set_block_confirm_index(-1);
                    self.hide_secrets(ui);
                    model::sync_status_title(ui);
                    self.toast(ui, "设备服务已断开", true);
                } else {
                    self.slot = SimSlot::default();
                    self.slots.clear();
                    self.carrier = None;
                    self.active_esim_profile = None;
                    self.wifi_clients.clear();
                    self.wifi_blacklist.clear();
                    self.traffic_history = None;
                    self.last_traffic_bytes = None;
                    self.waveform.clear();
                    let accent = wallpaper::theme(self.wallpaper_id).accent;
                    ui.set_waveform(self.waveform.render(accent));
                    self.clear_slot(ui);
                    ui.set_slot(0);
                    ui.set_bands(-1);
                    ui.set_network(-1);
                    ui.set_has_proxy(false);
                    model::sync_status_title(ui);
                    if self.sleeping {
                        return vec![Unsubscribe];
                    }
                    return vec![GetTrafficHistory];
                }
            }
            Event(IpcEvent::ScreenControl {
                brightness_percent: Some(level),
                ..
            }) => {
                ui.set_brightness(level.min(100).into());
            }
            Event(IpcEvent::Telemetry { snapshot })
            | Reply(_, IpcResponse::Status { snapshot }) => {
                self.carrier = snapshot.modem.carrier.clone();
                self.active_esim_profile = snapshot.modem.active_esim_profile.clone();
                self.wifi_enabled = snapshot.wifi.enabled;
                if let Some(ssid) = &snapshot.wifi.ssid {
                    if !ssid.is_empty() {
                        self.wifi_ssid = ssid.clone();
                    }
                }
                if let Some(band) = snapshot.wifi.band {
                    self.wifi_band = band;
                }
                if let Some(ch) = snapshot.wifi.channel {
                    self.wifi_channel = ch;
                }
                if let Some(bw) = snapshot.wifi.bandwidth {
                    self.wifi_bandwidth = bw;
                }
                self.wifi_clients = snapshot.wifi.clients.clone();
                self.wifi_blacklist = snapshot.wifi.blacklist.clone();

                self.waveform
                    .push((snapshot.traffic.downlink_bps as f64 / 1e6) as f32);
                let accent = wallpaper::theme(self.wallpaper_id).accent;
                ui.set_waveform(self.waveform.render(accent));
                model::telemetry_with_history_flag(ui, &snapshot, self.traffic_history.is_some());
                let cur = (
                    snapshot.traffic.downlink_bytes,
                    snapshot.traffic.uplink_bytes,
                );
                if let Some((prev_rx, prev_tx)) = self.last_traffic_bytes {
                    let drx = cur.0.saturating_sub(prev_rx);
                    let dtx = cur.1.saturating_sub(prev_tx);
                    if let Some(ref mut history) = self.traffic_history {
                        if drx > 0 || dtx > 0 {
                            history.total_rx_bytes = history.total_rx_bytes.saturating_add(drx);
                            history.total_tx_bytes = history.total_tx_bytes.saturating_add(dtx);
                            history.today_rx_bytes = history.today_rx_bytes.saturating_add(drx);
                            history.today_tx_bytes = history.today_tx_bytes.saturating_add(dtx);
                            model::traffic_totals(ui, history);
                        }
                    }
                }
                self.last_traffic_bytes = Some(cur);
                if let Some(slot) = snapshot.modem.sim_slot {
                    let requests = self.select(ui, slot);
                    self.sync_sim_state(ui);
                    return requests;
                }
                self.sync_sim_state(ui);
            }
            Reply(
                _,
                IpcResponse::WifiCredentials {
                    ssid,
                    passphrase,
                    band,
                    channel,
                    bandwidth,
                    enabled,
                },
            ) => {
                self.wifi_enabled = enabled;
                if !ssid.is_empty() {
                    self.wifi_ssid = ssid.clone();
                }
                self.wifi_band = band;
                self.wifi_channel = channel;
                self.wifi_bandwidth = bandwidth;
                ui.set_wifi(enabled);
                model::wifi_credentials(
                    ui,
                    &ssid,
                    passphrase.as_deref(),
                    band,
                    channel,
                    bandwidth,
                );
            }
            Reply(_, IpcResponse::TrafficHistory { history }) => {
                let accent = wallpaper::theme(self.wallpaper_id).accent;
                model::traffic_history(ui, &history, accent);
                self.traffic_history = Some(history);
                if std::mem::take(&mut self.traffic_refresh_pending) {
                    self.toast(ui, "流量账本已刷新", false);
                }
            }
            Reply(_, IpcResponse::DeviceIdentity { identity }) => {
                model::device_identity(ui, &identity, ui.get_identity_revealed());
                self.device_identity = Some(identity);
            }
            Event(IpcEvent::SimSlotsChanged { slots })
            | Reply(_, IpcResponse::SimSlots { slots }) => return self.slots(ui, &slots),
            Event(IpcEvent::EsimProfilesChanged { slot }) if slot == self.slot => {
                return vec![ListEsimProfiles { slot }]
            }
            Event(IpcEvent::SmsReceived { message }) if message.slot == self.slot => {
                if !message.read {
                    self.sms_read_ids.remove(&message.id);
                }
                self.sms_event_seen = true;
                self.push_live_sms(ui, message);
            }
            Event(IpcEvent::SmsRead { slot, ids }) if slot == self.slot => {
                if ids.is_empty() {
                    for msg in &mut self.sms_messages {
                        if msg.direction == SmsDirection::Incoming {
                            msg.read = true;
                            self.sms_read_ids.insert(msg.id);
                        }
                    }
                } else {
                    let id_set: HashSet<u32> = ids.into_iter().collect();
                    self.sms_read_ids.extend(id_set.iter().copied());
                    for msg in &mut self.sms_messages {
                        if id_set.contains(&msg.id) {
                            msg.read = true;
                        }
                    }
                }
                model::sms_list(ui, &self.sms_messages);
            }
            Event(IpcEvent::StockFallback { .. }) => self.toast(ui, "正在切回原厂", false),
            Reply(_, IpcResponse::EsimProfiles { slot, profiles }) if slot == self.slot => {
                self.profiles = profiles;
                model::profiles(ui, &self.profiles);
                self.sync_sim_state(ui);
                if std::mem::take(&mut self.refresh_pending) {
                    self.toast(ui, "配置已刷新", false);
                }
            }
            Reply(ListSms { slot }, IpcResponse::SmsList { messages }) if slot == self.slot => {
                let manual = std::mem::take(&mut self.sms_refresh_pending);
                let mut incoming: Vec<SmsMessage> = messages
                    .into_iter()
                    .filter(|m| m.slot == slot)
                    .map(|mut m| {
                        if m.direction == SmsDirection::Incoming
                            && self.sms_read_ids.contains(&m.id)
                        {
                            m.read = true;
                        }
                        m
                    })
                    .collect();
                if !manual && self.sms_event_seen {
                    for msg in incoming {
                        if let Some(existing) = self.sms_messages.iter_mut().find(|m| m.id == msg.id)
                        {
                            if msg.timestamp_ms.unwrap_or(0) > existing.timestamp_ms.unwrap_or(0) {
                                *existing = msg;
                            }
                        } else {
                            self.sms_messages.push(msg);
                        }
                    }
                    sort_sms(&mut self.sms_messages);
                } else {
                    sort_sms(&mut incoming);
                    self.sms_messages = incoming;
                    ui.set_sms_open(-1);
                }
                let mark_req = if self.in_sms_inbox || ui.get_subpage() == 8 {
                    self.mark_unread_sms_read(ui)
                } else {
                    None
                };
                model::sms_list(ui, &self.sms_messages);
                if manual {
                    self.toast(ui, "短信已刷新", false);
                }
                if let Some(req) = mark_req {
                    return vec![req];
                }
            }
            Reply(
                RegisterScreen | Subscribe { .. } | Unsubscribe | MarkSmsRead { .. },
                IpcResponse::Ok,
            ) => {}
            Reply(req, IpcResponse::Ok) => {
                self.toast(ui, "操作完成", false);
                match req {
                    SetNetworkMode { mode } => {
                        ui.set_network(NETWORKS.iter().position(|&v| v == mode).unwrap() as i32)
                    }
                    LockBands { bands } => ui.set_bands(if bands.nr == [78, 41] { 1 } else { 2 }),
                    UnlockBands => ui.set_bands(0),
                    SetDataRoaming { enabled } => ui.set_roaming_enabled(enabled),
                    SetApn { apn } => model::set_apn(ui, apn.as_deref()),
                    SetChargePolicy { policy } => ui.set_charge(policy as i32),
                    SwapTypecPowerRole { to_source } => {
                        ui.set_typec_attached(true);
                        ui.set_typec_role(if to_source { 2 } else { 1 });
                        return vec![GetStatus];
                    }
                    SetPowerbankEnabled { enabled } => {
                        ui.set_powerbank_enabled(enabled);
                        return vec![GetStatus];
                    }
                    SetUsbMode { mode } => {
                        ui.set_usb_mode(USB_MODES.iter().position(|&v| v == mode).unwrap() as i32);
                        return vec![GetStatus];
                    }
                    SetWifiEnabled { enabled } => {
                        self.wifi_enabled = enabled;
                        ui.set_wifi(enabled);
                    }
                    SetWifiConfig { config } => {
                        self.wifi_enabled = config.enabled;
                        self.wifi_ssid = config.ssid;
                        self.wifi_band = config.band;
                        self.wifi_channel = config.channel;
                        self.wifi_bandwidth = config.bandwidth;
                        ui.set_wifi_channel(config.channel as i32);
                        ui.set_wifi_bw_mhz(match config.bandwidth {
                            WifiBandwidth::Eht20 => 20,
                            WifiBandwidth::Eht40 => 40,
                            WifiBandwidth::Eht80 => 80,
                            WifiBandwidth::Eht160 => 160,
                        });
                        self.toast(ui, "Wi-Fi 设置已更新", false);
                        return vec![GetStatus];
                    }
                    BlockWifiClient { .. } => {
                        self.toast(ui, "已拉黑并断开设备", false);
                        return vec![GetStatus];
                    }
                    UnblockWifiClient { .. } => {
                        self.toast(ui, "已解除黑名单", false);
                        return vec![GetStatus];
                    }
                    SetProxyMode { mode } => {
                        ui.set_has_proxy(true);
                        ui.set_proxy(mode as i32);
                    }
                    SwitchSimSlot { slot } => {
                        let mut requests = self.select(ui, slot);
                        requests.push(ListSimSlots);
                        return requests;
                    }
                    EnableEsimProfile { slot, .. } => {
                        return vec![ListEsimProfiles { slot }, GetStatus]
                    }
                    _ => {}
                }
            }
            Reply(req, IpcResponse::Error { code, message }) => {
                if let ListEsimProfiles { slot } = req {
                    if slot != self.slot {
                        return vec![];
                    }
                    let manual = std::mem::take(&mut self.refresh_pending);
                    if code == ErrorCode::NotEuicc || (!manual && code == ErrorCode::Unsupported) {
                        self.clear_profiles(ui);
                        if manual {
                            self.toast(ui, "普通 SIM 卡（无 eUICC）", false);
                        }
                        return vec![];
                    }
                }
                if let ListSms { slot } = req {
                    if slot == self.slot {
                        self.sms_refresh_pending = false;
                    }
                }
                if matches!(req, MarkSmsRead { .. }) {
                    return vec![];
                }
                if matches!(req, GetTrafficHistory) {
                    let manual = std::mem::take(&mut self.traffic_refresh_pending);
                    if !manual && code == ErrorCode::Unsupported {
                        return vec![];
                    }
                }
                self.toast(
                    ui,
                    &model::readable(&message, &format!("请求失败 ({code:?})")),
                    true,
                );
            }
            _ => {}
        }
        vec![]
    }
}
