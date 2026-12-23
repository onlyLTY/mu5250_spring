use crate::{
    ipc_client::{initial_requests, Update},
    model,
    wallpaper::{self, WaveformHistory, WALLPAPER_COUNT},
    Action, MainWindow,
};
use mu5250_proto::{
    config::{BandSelection, ChargePolicy, NetworkMode, ProxyMode},
    esim::{EsimProfile, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::SmsMessage,
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::Model;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Controller {
    slot: SimSlot,
    slots: Vec<SimSlotInfo>,
    profiles: Vec<EsimProfile>,
    sms_messages: Vec<SmsMessage>,
    carrier: Option<String>,
    active_esim_profile: Option<String>,
    refresh_pending: bool,
    sms_refresh_pending: bool,
    sms_event_seen: bool,
    sleeping: bool,
    wallpaper_id: usize,
    waveform: WaveformHistory,
    pub toast_expiry: Option<Instant>,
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

    pub fn action(&mut self, ui: &MainWindow, action: Action, value: i32) -> Option<IpcRequest> {
        use IpcRequest::*;
        let index = value as usize;
        if action == Action::Timeout {
            ui.set_timeout(value);
            self.toast(ui, "息屏时间已更新", false);
            return None;
        }
        if action == Action::Wallpaper {
            let id = value.rem_euclid(WALLPAPER_COUNT as i32) as usize;
            self.wallpaper_id = id;
            let theme = wallpaper::apply(ui, id);
            ui.set_waveform(self.waveform.render(theme.accent));
            self.toast(ui, &format!("壁纸已切换 · {}", theme.label), false);
            return None;
        }
        if action == Action::Brightness {
            ui.set_brightness((ui.get_brightness() + value).clamp(10, 100));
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
            Action::Proxy => SetProxyMode {
                mode: *PROXIES.get(index)?,
            },
            Action::Charge => SetChargePolicy {
                policy: *CHARGES.get(index)?,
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
            Action::Timeout | Action::Wallpaper => unreachable!(),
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

    fn clear_slot(&mut self, ui: &MainWindow) {
        self.sms_event_seen = false;
        self.refresh_pending = false;
        self.sms_refresh_pending = false;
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
        if !ui.get_online() {
            return vec![];
        }
        if sleeping {
            vec![IpcRequest::Unsubscribe]
        } else {
            self.sms_event_seen = false;
            initial_requests(self.slot).into()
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
                    ui.set_confirm(-1);
                    ui.set_apn_picker(false);
                    model::sync_status_title(ui);
                    self.toast(ui, "设备服务已断开", true);
                } else {
                    self.slot = SimSlot::default();
                    self.slots.clear();
                    self.carrier = None;
                    self.active_esim_profile = None;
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
                self.waveform
                    .push((snapshot.traffic.downlink_bps as f64 / 1e6) as f32);
                let accent = wallpaper::theme(self.wallpaper_id).accent;
                ui.set_waveform(self.waveform.render(accent));
                model::telemetry(ui, &snapshot);
                if let Some(slot) = snapshot.modem.sim_slot {
                    let requests = self.select(ui, slot);
                    self.sync_sim_state(ui);
                    return requests;
                }
                self.sync_sim_state(ui);
            }
            Event(IpcEvent::SimSlotsChanged { slots })
            | Reply(_, IpcResponse::SimSlots { slots }) => return self.slots(ui, &slots),
            Event(IpcEvent::EsimProfilesChanged { slot }) if slot == self.slot => {
                return vec![ListEsimProfiles { slot }]
            }
            Event(IpcEvent::SmsReceived { message }) if message.slot == self.slot => {
                self.sms_event_seen = true;
                self.push_live_sms(ui, message);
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
                let mut incoming: Vec<SmsMessage> =
                    messages.into_iter().filter(|m| m.slot == slot).collect();
                if !manual && self.sms_event_seen {
                    // Merge older snapshot with already-received live SMS without overwriting newer entries.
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
                model::sms_list(ui, &self.sms_messages);
                if manual {
                    self.toast(ui, "短信已刷新", false);
                }
            }
            Reply(RegisterScreen | Subscribe { .. } | Unsubscribe, IpcResponse::Ok) => {}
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
                    SetWifiEnabled { enabled } => ui.set_wifi(enabled),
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
