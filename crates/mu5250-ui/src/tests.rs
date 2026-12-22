use super::*;
use crate::controller::Controller;
use crate::ipc_client::Update;
use mu5250_proto::{
    esim::{EsimProfile, ProfileClass, ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::{SmsDirection, SmsMessage},
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::platform::{PointerEventButton, WindowEvent};
use std::cell::RefCell;

#[test]
fn command_line_modes_and_socket_override() {
    let args = |a: &[&str]| options(a.iter().map(|s| s.to_string()));
    assert_eq!(
        args(&[]).unwrap().socket,
        PathBuf::from(mu5250_proto::ipc::SOCKET_PATH)
    );
    assert_eq!(
        args(&["--socket", "/tmp/example.sock"]).unwrap().socket,
        PathBuf::from("/tmp/example.sock")
    );
    assert!(args(&["--socket"]).is_err());
    assert!(args(&["--charger", "--bootsplash"]).is_err());
    assert_eq!(args(&["--bench"]).unwrap().mode, Mode::Bench);
}

#[test]
fn all_screens_render_text_to_rotated_rgb565_and_update_partial_regions() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    // Count bright glyph pixels strictly inside text boxes, excluding card
    // borders, icons, and bars. Frame memory is in physical orientation.
    let ink = |frame: &[Rgb565Pixel], (x, y, w, h): (usize, usize, usize, usize)| {
        (y..y + h)
            .flat_map(|row| {
                (x..x + w).map(move |col| frame[WIDTH * HEIGHT - 1 - row * WIDTH - col].0)
            })
            .filter(|p| ((p >> 5) & 63) > 35 && (p & 31) > 13)
            .count()
    };
    let boxes = [
        [(15, 7, 198, 40), (24, 196, 130, 35), (25, 283, 100, 30)],
        [(15, 7, 198, 40), (16, 124, 140, 18), (15, 345, 120, 15)],
        [(15, 7, 198, 40), (24, 165, 170, 24), (24, 366, 260, 24)],
        [(15, 7, 198, 40), (15, 56, 150, 18), (78, 164, 164, 24)],
        [(36, 199, 248, 48), (10, 253, 300, 18), (32, 350, 195, 24)],
        [(40, 266, 240, 50), (40, 325, 240, 28), (25, 412, 270, 18)],
    ];
    for (i, areas) in boxes.into_iter().enumerate() {
        screen.page(i as i32);
        assert_eq!(screen.draw(true), [Clip::FULL]);
        for area in areas {
            assert!(
                ink(&screen.frame, area) > 20,
                "missing text on screen {i}, {area:?}"
            );
        }
        if let Some(path) = std::env::var_os("MU5250_TEST_FRAMES") {
            let raw: Vec<_> = screen
                .frame
                .iter()
                .rev()
                .flat_map(|p| p.0.to_le_bytes())
                .collect();
            std::fs::write(PathBuf::from(path).join(format!("{i}.rgb565")), raw).unwrap();
        }
    }
    screen.page(0);
    screen.draw(false);
    assert!(screen.draw(false).is_empty());
    screen.ui.set_down("54.5".into());
    let clips = screen.draw(false);
    assert!(!clips.is_empty() && !clips.contains(&Clip::FULL));
}

#[test]
fn monitor_quick_panel_shows_live_addresses_and_wifi_in_place_of_controls() {
    use mu5250_proto::{config::WifiBandwidth, TelemetrySnapshot};
    let mut screen = Screen::new().unwrap();
    let mut s = TelemetrySnapshot::default();
    s.modem.connected = true;
    s.modem.ipv4 = Some("100.64.2.5".parse().unwrap());
    s.modem.ipv6 = Some("2408::1".parse().unwrap());
    s.wifi.enabled = true;
    s.wifi.ssid = Some("B31 5G".into());
    s.wifi.channel = Some(149);
    s.wifi.bandwidth = Some(WifiBandwidth::Eht80);
    model::telemetry(&screen.ui, &s);
    screen.page(1);
    screen.draw(true);
    assert!(screen.ui.get_wan_connected());
    assert_eq!(screen.ui.get_wan_v4(), "100.64.2.5");
    assert_eq!(screen.ui.get_wan_v6(), "2408::1");
    assert_eq!(screen.ui.get_wifi_ssid(), "B31 5G");
    assert_eq!(screen.ui.get_wifi_radio(), "CH 149   80 MHz");
    model::telemetry(&screen.ui, &TelemetrySnapshot::default());
    assert!(!screen.ui.get_wan_connected());
    assert_eq!(screen.ui.get_wan_v4(), "--");
    assert_eq!(screen.ui.get_wan_v6(), "--");
    assert!(screen.ui.get_wifi_radio().is_empty());
}

#[test]
fn navigation_and_confirm_dialog_require_two_taps() {
    let mut screen = Screen::new().unwrap();
    let requests = Rc::new(RefCell::new(vec![]));
    let actions = requests.clone();
    screen
        .ui
        .on_action(move |a, n| actions.borrow_mut().push((a, n)));
    let mut tap = |x, y| {
        screen.draw(false);
        let position = slint::LogicalPosition::new(x as f32, y as f32);
        let button = PointerEventButton::Left;
        screen
            .window
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        screen
            .window
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        screen.draw(false);
        (screen.ui.get_tab(), screen.ui.get_confirm())
    };
    assert_eq!(tap(110, 455), (1, -1));
    tap(100, 80);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Redial, 0)));
    assert_eq!(tap(270, 450), (3, -1));
    for (x, y, index, action) in [
        (150, 330, 0, Action::Stock),
        (80, 382, 1, Action::Reboot),
        (230, 382, 2, Action::Poweroff),
    ] {
        assert_eq!(tap(x, y), (3, index));
        assert!(requests.borrow().is_empty());
        assert_eq!(tap(75, 275), (3, -1));
        assert!(requests.borrow().is_empty());
        tap(x, y);
        assert_eq!(tap(231, 274), (3, -1));
        assert_eq!(requests.borrow_mut().pop(), Some((action, 0)));
    }
}

fn profile_snapshot(slot: SimSlot, iccid: &str) -> Update {
    Update::Reply(
        IpcRequest::ListEsimProfiles { slot },
        IpcResponse::EsimProfiles {
            slot,
            profiles: vec![EsimProfile {
                iccid: iccid.into(),
                isd_p_aid: String::new(),
                state: ProfileState::Disabled,
                provider: String::new(),
                name: "测试".into(),
                nickname: None,
                class: ProfileClass::Operational,
            }],
        },
    )
}

fn profile_error(slot: SimSlot, code: ErrorCode) -> Update {
    Update::Reply(
        IpcRequest::ListEsimProfiles { slot },
        IpcResponse::Error {
            code,
            message: format!("{code:?}"),
        },
    )
}

#[test]
fn background_profile_checks_are_silent_on_standard_sims() {
    use slint::Model;
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot1;
    for code in [ErrorCode::NotEuicc, ErrorCode::Unsupported] {
        c.update(ui, profile_snapshot(slot, "8986001234567890123"));
        assert_eq!(ui.get_profiles().row_count(), 1);
        c.update(ui, profile_error(slot, code));
        assert_eq!(ui.get_profiles().row_count(), 0);
        assert!(c.action(ui, Action::Enable, 0).is_none());
        assert!(ui.get_toast().is_empty());
        assert!(c.toast_expiry.is_none());
    }
}

#[test]
fn manual_refresh_on_standard_sim_shows_a_hint_even_after_a_late_reply() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot2;
    let requests = c.update(
        ui,
        Update::Reply(
            IpcRequest::ListSimSlots,
            IpcResponse::SimSlots {
                slots: vec![SimSlotInfo {
                    slot,
                    kind: SimKind::Uicc,
                    active: true,
                    iccid: None,
                    eid: None,
                }],
            },
        ),
    );
    assert_eq!(requests, [IpcRequest::ListSms { slot }]);
    let req = c.action(ui, Action::Refresh, 0).unwrap();
    assert_eq!(req, IpcRequest::ListEsimProfiles { slot });
    c.update(ui, profile_error(SimSlot::Slot1, ErrorCode::NotEuicc));
    assert_eq!(ui.get_toast(), "Sending request...");
    c.update(ui, profile_error(slot, ErrorCode::NotEuicc));
    assert_eq!(ui.get_toast(), "Standard SIM (no eUICC)");
    assert!(!ui.get_failed());
}

#[test]
fn profile_query_failures_still_show_error_toasts() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot1;
    c.update(ui, profile_error(slot, ErrorCode::QmiError));
    assert_eq!(ui.get_toast(), "QmiError");
    assert!(ui.get_failed());
    c.action(ui, Action::Refresh, 0).unwrap();
    c.update(ui, profile_error(slot, ErrorCode::Unsupported));
    assert_eq!(ui.get_toast(), "Unsupported");
    assert!(ui.get_failed());
}

#[test]
fn events_and_commands_follow_active_slot_and_response_ids() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot2;
    let requests = c.update(
        ui,
        Update::Event(IpcEvent::SimSlotsChanged {
            slots: vec![SimSlotInfo {
                slot,
                kind: SimKind::EmbeddedEuicc,
                active: true,
                iccid: None,
                eid: None,
            }],
        }),
    );
    assert_eq!(
        requests,
        [
            IpcRequest::ListEsimProfiles { slot },
            IpcRequest::ListSms { slot }
        ]
    );
    assert_eq!(
        c.update(ui, Update::Event(IpcEvent::EsimProfilesChanged { slot })),
        [IpcRequest::ListEsimProfiles { slot }]
    );
    let iccid = "8986001234567890123".to_string();
    c.update(ui, profile_snapshot(slot, &iccid));
    assert_eq!(
        c.action(ui, Action::Enable, 0),
        Some(IpcRequest::EnableEsimProfile { slot, iccid })
    );
    let mut sms = SmsMessage {
        slot,
        id: 3,
        direction: SmsDirection::Incoming,
        text: "验证码 123456".into(),
        number: "10086".into(),
        timestamp_ms: Some(30),
        read: false,
    };
    c.update(
        ui,
        Update::Event(IpcEvent::SmsReceived {
            message: sms.clone(),
        }),
    );
    sms.text = "An older message".into();
    sms.timestamp_ms = Some(20);
    c.update(
        ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: vec![sms.clone()],
            },
        ),
    );
    assert_eq!(ui.get_sms(), "123456");
    sms.slot = SimSlot::Slot1;
    sms.text = "Other SIM".into();
    c.update(ui, Update::Event(IpcEvent::SmsReceived { message: sms }));
    assert_eq!(ui.get_sms(), "123456");
    assert_eq!(model::readable("中国移动", "Unknown"), "China Mobile");
    assert_eq!(model::readable("中文🙂", "Unknown"), "Unknown");
    assert_eq!(
        c.action(ui, Action::Brightness, 10),
        Some(IpcRequest::SetBrightness { percent: 70 })
    );
    let req = c.action(ui, Action::Bands, 2).unwrap();
    assert!(
        matches!(&req,IpcRequest::LockBands{bands} if !bands.nr.contains(&1) && bands.nr.contains(&78))
    );
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(ui.get_bands(), 2);
    assert_eq!(ui.get_toast(), "Done");
    c.action(ui, Action::Timeout, 0);
    assert_eq!(ui.get_timeout(), 0);
    assert_eq!(c.sleep(ui, true), [IpcRequest::Unsubscribe]);
    c.update(
        ui,
        Update::Event(IpcEvent::ScreenControl {
            brightness_percent: Some(39),
            power_on: None,
        }),
    );
    assert_eq!(ui.get_brightness(), 39);
    assert_eq!(c.sleep(ui, false), ipc_client::initial_requests(slot));
    c.update(ui, Update::Connected(false));
    assert!(c.action(ui, Action::Poweroff, 0).is_none());
}

#[test]
fn black_frame_is_replaced_even_without_a_telemetry_change() {
    use drm::{DisplayBackend, MemoryDisplay};
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let mut display = MemoryDisplay::new();
    let clips = screen.draw(true);
    display.present(&screen.frame, &clips).unwrap();
    let before = screen.frame.clone();
    display.blank_black().unwrap();
    assert!(display.pixels().0.iter().all(|p| p.0 == 0));
    assert!(screen.draw(false).is_empty());
    let clips = screen.draw(true);
    display.present(&screen.frame, &clips).unwrap();
    let (pixels, pitch) = display.pixels();
    for (src, dst) in before
        .as_chunks::<WIDTH>()
        .0
        .iter()
        .zip(pixels.chunks_exact(pitch))
    {
        assert_eq!(src, &dst[..WIDTH]);
    }
}

#[test]
fn quick_and_system_actions_match_the_protocol() {
    use mu5250_proto::config::{ChargePolicy, NetworkMode, ProxyMode};
    use IpcRequest::*;
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    for (action, index, request) in [
        (Action::Redial, 0, Redial),
        (
            Action::Network,
            1,
            SetNetworkMode {
                mode: NetworkMode::Prefer5g,
            },
        ),
        (
            Action::Network,
            2,
            SetNetworkMode {
                mode: NetworkMode::NrOnly,
            },
        ),
        (
            Action::Network,
            3,
            SetNetworkMode {
                mode: NetworkMode::LteOnly,
            },
        ),
        (Action::Bands, 0, UnlockBands),
        (Action::Wifi, 0, SetWifiEnabled { enabled: false }),
        (
            Action::Proxy,
            2,
            SetProxyMode {
                mode: ProxyMode::Global,
            },
        ),
        (
            Action::Charge,
            2,
            SetChargePolicy {
                policy: ChargePolicy::Bypass,
            },
        ),
        (
            Action::Slot,
            2,
            SwitchSimSlot {
                slot: SimSlot::Slot2,
            },
        ),
        (Action::Stock, 0, SwitchToStock),
        (Action::Reboot, 0, Reboot),
        (Action::Poweroff, 0, Shutdown),
    ] {
        assert_eq!(c.action(ui, action, index), Some(request));
    }
}
