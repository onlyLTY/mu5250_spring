use crate::{
    ipc_client::{initial_requests, Update},
    model, Action, MainWindow,
};
use mu5250_proto::{
    config::{BandSelection, ChargePolicy, NetworkMode, ProxyMode},
    esim::{EsimProfile, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::{SmsDirection, SmsMessage},
    IpcEvent, IpcRequest, IpcResponse,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Controller {
    slot: SimSlot,
    profiles: Vec<EsimProfile>,
    refresh_pending: bool,
    sms_event_seen: bool,
    sleeping: bool,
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
            self.toast(ui, "Screen timeout updated", false);
            return None;
        }
        if action == Action::Brightness {
            ui.set_brightness((ui.get_brightness() + value).clamp(10, 100));
        }
        if !ui.get_online() {
            self.toast(ui, "Device service offline", true);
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
            Action::Timeout => unreachable!(),
        };
        self.toast(ui, "Sending request...", false);
        Some(req)
    }

    fn clear_profiles(&mut self, ui: &MainWindow) {
        self.profiles.clear();
        model::profiles(ui, &[]);
    }

    fn clear_slot(&mut self, ui: &MainWindow) {
        self.sms_event_seen = false;
        self.refresh_pending = false;
        self.clear_profiles(ui);
        ui.set_sms("No messages".into());
        ui.set_sms_number("Inbox".into());
    }

    fn select(&mut self, ui: &MainWindow, slot: SimSlot) -> Vec<IpcRequest> {
        ui.set_slot(slot as i32);
        if self.slot == slot {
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
        if let Some(active) = slots.iter().find(|s| s.active) {
            let mut requests = self.select(ui, active.slot);
            if active.kind == SimKind::Uicc {
                self.clear_profiles(ui);
                requests.retain(|req| !matches!(req, IpcRequest::ListEsimProfiles { .. }));
            }
            requests
        } else {
            ui.set_slot(0);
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

    fn sms(&self, ui: &MainWindow, sms: &SmsMessage) {
        ui.set_sms_number(model::readable(&sms.number, "Inbox"));
        ui.set_sms(model::readable(
            &sms.text,
            &format!("Message ({} characters)", sms.text.chars().count()),
        ));
    }

    pub fn update(&mut self, ui: &MainWindow, update: Update) -> Vec<IpcRequest> {
        use IpcRequest::*;
        use Update::*;
        match update {
            Connected(online) => {
                ui.set_online(online);
                if !online {
                    ui.set_confirm(-1);
                    self.toast(ui, "Device service disconnected", true);
                } else {
                    self.slot = SimSlot::default();
                    self.clear_slot(ui);
                    ui.set_slot(0);
                    ui.set_bands(-1);
                    ui.set_network(-1);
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
                model::telemetry(ui, &snapshot);
                if let Some(slot) = snapshot.modem.sim_slot {
                    return self.select(ui, slot);
                }
            }
            Event(IpcEvent::SimSlotsChanged { slots })
            | Reply(_, IpcResponse::SimSlots { slots }) => return self.slots(ui, &slots),
            Event(IpcEvent::EsimProfilesChanged { slot }) if slot == self.slot => {
                return vec![ListEsimProfiles { slot }]
            }
            Event(IpcEvent::SmsReceived { message })
                if message.slot == self.slot && message.direction == SmsDirection::Incoming =>
            {
                self.sms_event_seen = true;
                self.sms(ui, &message);
            }
            Event(IpcEvent::StockFallback { .. }) => self.toast(ui, "Returning to stock", false),
            Reply(_, IpcResponse::EsimProfiles { slot, profiles }) if slot == self.slot => {
                self.profiles = profiles;
                model::profiles(ui, &self.profiles);
                if std::mem::take(&mut self.refresh_pending) {
                    self.toast(ui, "Profiles refreshed", false);
                }
            }
            // Only initial subscription and slot changes request the inbox.
            // A live event can arrive before this older snapshot returns.
            Reply(ListSms { slot }, IpcResponse::SmsList { messages })
                if slot == self.slot && !self.sms_event_seen =>
            {
                if let Some(latest) = messages
                    .iter()
                    .filter(|m| m.slot == slot && m.direction == SmsDirection::Incoming)
                    .max_by_key(|m| (m.timestamp_ms, m.id))
                {
                    self.sms(ui, latest);
                }
            }
            Reply(RegisterScreen | Subscribe { .. } | Unsubscribe, IpcResponse::Ok) => {}
            Reply(req, IpcResponse::Ok) => {
                self.toast(ui, "Done", false);
                match req {
                    SetNetworkMode { mode } => {
                        ui.set_network(NETWORKS.iter().position(|&v| v == mode).unwrap() as i32)
                    }
                    LockBands { bands } => ui.set_bands(if bands.nr == [78, 41] { 1 } else { 2 }),
                    UnlockBands => ui.set_bands(0),
                    SetChargePolicy { policy } => ui.set_charge(policy as i32),
                    SetWifiEnabled { enabled } => ui.set_wifi(enabled),
                    SetProxyMode { mode } => ui.set_proxy(mode as i32),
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
                            self.toast(ui, "Standard SIM (no eUICC)", false);
                        }
                        return vec![];
                    }
                }
                self.toast(
                    ui,
                    &model::readable(&message, &format!("Request failed ({code:?})")),
                    true,
                );
            }
            _ => {}
        }
        vec![]
    }
}
