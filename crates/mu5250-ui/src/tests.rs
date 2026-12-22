use super::*;
use crate::controller::Controller;
use crate::ipc_client::Update;
use mu5250_proto::{
    config::{ProxyEngine, ProxyMode, WifiBandwidth},
    esim::{EsimProfile, ProfileClass, ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::{SmsDirection, SmsMessage},
    telemetry::{RunningMode, TelemetrySnapshot},
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::Model;
use std::cell::RefCell;

fn ink(frame: &[Rgb565Pixel], (x, y, w, h): (usize, usize, usize, usize)) -> usize {
    (y..y + h)
        .flat_map(|row| (x..x + w).map(move |col| frame[WIDTH * HEIGHT - 1 - row * WIDTH - col].0))
        .filter(|p| ((p >> 5) & 63) > 35 && (p & 31) > 13)
        .count()
}

fn tap_at(screen: &mut Screen, x: i32, y: i32) {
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
}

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
    let boxes = [
        [(15, 7, 198, 40), (24, 194, 130, 35), (25, 281, 100, 30)],
        [(15, 7, 198, 40), (15, 112, 120, 18), (15, 256, 140, 18)],
        [(15, 7, 198, 40), (24, 156, 180, 20), (24, 178, 260, 36)],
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
    // Verify dynamic Chinese text outside static UI strings renders actual glyphs.
    screen.page(2);
    screen.ui.set_has_esim(false);
    screen.ui.set_has_slot2(false);
    model::sms_list(
        &screen.ui,
        &[SmsMessage {
            id: 99,
            slot: SimSlot::Slot1,
            direction: SmsDirection::Incoming,
            number: "95555".into(),
            text: "尊敬的客户，您的银行账户余额变动，请及时核对。".into(),
            timestamp_ms: Some(1_766_420_000_000),
            read: false,
        }],
    );
    screen.ui.set_sms_open(0);
    screen.draw(true);
    assert!(
        ink(&screen.frame, (30, 94, 260, 120)) > 80,
        "dynamic Chinese SMS glyphs missing in full reader"
    );
    screen.ui.set_sms_open(-1);

    screen.page(0);
    screen.draw(false);
    assert!(screen.draw(false).is_empty());
    screen.ui.set_down("54.5".into());
    let clips = screen.draw(false);
    assert!(!clips.is_empty() && !clips.contains(&Clip::FULL));
}

#[test]
fn monitor_quick_panel_shows_live_addresses_and_wifi_in_place_of_controls() {
    let mut screen = Screen::new().unwrap();
    let mut s = TelemetrySnapshot::default();
    s.modem.connected = true;
    s.modem.ipv4 = Some("100.64.2.5".parse().unwrap());
    s.modem.ipv6 = Some("2408::1".parse().unwrap());
    s.wifi.enabled = true;
    s.wifi.ssid = Some("B31 5G".into());
    s.wifi.channel = Some(149);
    s.wifi.bandwidth = Some(WifiBandwidth::Eht80);
    s.system.boot_mode = RunningMode::Stock;
    model::telemetry(&screen.ui, &s);
    screen.page(1);
    screen.draw(true);
    assert!(screen.ui.get_stock_mode());
    assert_eq!(screen.ui.get_boot_mode(), "原厂");
    assert!(screen.ui.get_wan_connected());
    assert_eq!(screen.ui.get_wan_v4(), "100.64.2.5");
    assert_eq!(screen.ui.get_wan_v6(), "2408::1");
    assert_eq!(screen.ui.get_wifi_ssid(), "B31 5G");
    assert_eq!(screen.ui.get_wifi_radio(), "CH 149 · 80 MHz");
    model::telemetry(&screen.ui, &TelemetrySnapshot::default());
    assert!(!screen.ui.get_wan_connected());
    assert_eq!(screen.ui.get_wan_v4(), "--");
    assert_eq!(screen.ui.get_wan_v6(), "--");
    assert!(screen.ui.get_wifi_radio().is_empty());
}

#[test]
fn navigation_confirm_dialog_and_apn_picker_interactions() {
    let mut screen = Screen::new().unwrap();
    let requests = Rc::new(RefCell::new(vec![]));
    let actions = requests.clone();
    screen
        .ui
        .on_action(move |a, n| actions.borrow_mut().push((a, n)));
    let tab_confirm = |s: &Screen| (s.ui.get_tab(), s.ui.get_confirm());
    tap_at(&mut screen, 110, 455);
    assert_eq!(tab_confirm(&screen), (1, -1));
    // Redial button in Tab 1 Flickable (y: 52 + 4..52 + 52 = 56..104)
    tap_at(&mut screen, 100, 80);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Redial, 0)));
    // Roaming toggle (y: 52 + 224..52 + 268 = 276..320, x: 12..157)
    tap_at(&mut screen, 80, 298);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Roaming, 1)));
    // APN button opens picker (x: 163..308, y: 276..320)
    tap_at(&mut screen, 235, 298);
    assert!(screen.ui.get_apn_picker());
    // 5 options => card height = 334, y = 73; option 1 ("3gnet") is at y = 73 + 46 + 46 = 165..205
    tap_at(&mut screen, 160, 185);
    assert!(!screen.ui.get_apn_picker());
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Apn, 1)));

    tap_at(&mut screen, 270, 450);
    assert_eq!(tab_confirm(&screen), (3, -1));
    for (x, y, index, action) in [
        (150, 330, 0, Action::Stock),
        (80, 382, 1, Action::Reboot),
        (230, 382, 2, Action::Poweroff),
    ] {
        tap_at(&mut screen, x, y);
        assert_eq!(tab_confirm(&screen), (3, index));
        assert!(requests.borrow().is_empty());
        tap_at(&mut screen, 75, 275);
        assert_eq!(tab_confirm(&screen), (3, -1));
        assert!(requests.borrow().is_empty());
        tap_at(&mut screen, x, y);
        tap_at(&mut screen, 231, 274);
        assert_eq!(tab_confirm(&screen), (3, -1));
        assert_eq!(requests.borrow_mut().pop(), Some((action, 0)));
    }
}

#[test]
fn dynamic_visibility_hides_unconfigured_proxy_esim_and_slot2() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));

    let mut snap = TelemetrySnapshot::default();
    snap.modem.carrier = Some("中国联通".into());
    snap.modem.sim_slot = Some(SimSlot::Slot1);
    c.update(
        ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    c.update(
        ui,
        Update::Reply(
            IpcRequest::ListSimSlots,
            IpcResponse::SimSlots {
                slots: vec![
                    SimSlotInfo {
                        slot: SimSlot::Slot1,
                        kind: SimKind::Uicc,
                        active: true,
                        iccid: Some("89860123456789080001".into()),
                        eid: None,
                    },
                    SimSlotInfo {
                        slot: SimSlot::Slot2,
                        kind: SimKind::Unknown,
                        active: false,
                        iccid: None,
                        eid: None,
                    },
                ],
            },
        ),
    );
    assert!(!ui.get_has_proxy());
    assert!(!ui.get_has_esim());
    assert!(!ui.get_has_slot2());
    assert_eq!(ui.get_carrier(), "中国联通");
    assert_eq!(ui.get_sim_summary(), "卡1 · 中国联通 · 80001");

    // Empty Slot 2 must also keep has_slot2 false.
    c.update(
        ui,
        Update::Event(IpcEvent::SimSlotsChanged {
            slots: vec![
                SimSlotInfo {
                    slot: SimSlot::Slot1,
                    kind: SimKind::Uicc,
                    active: true,
                    iccid: Some("89860123456789080001".into()),
                    eid: None,
                },
                SimSlotInfo {
                    slot: SimSlot::Slot2,
                    kind: SimKind::Empty,
                    active: false,
                    iccid: None,
                    eid: None,
                },
            ],
        }),
    );
    assert!(!ui.get_has_slot2());
    assert!(!ui.get_has_esim());

    // Enabling proxy shows proxy UI.
    snap.proxy.engine = Some(ProxyEngine::Mihomo);
    snap.proxy.running = true;
    snap.proxy.mode = Some(ProxyMode::Rule);
    c.update(
        ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    assert!(ui.get_has_proxy());
    assert_eq!(ui.get_proxy_info(), "规则");

    // Valid Slot 2 with eUICC enables both has_slot2 and has_esim.
    c.update(
        ui,
        Update::Event(IpcEvent::SimSlotsChanged {
            slots: vec![
                SimSlotInfo {
                    slot: SimSlot::Slot1,
                    kind: SimKind::Uicc,
                    active: false,
                    iccid: Some("89860123456789080001".into()),
                    eid: None,
                },
                SimSlotInfo {
                    slot: SimSlot::Slot2,
                    kind: SimKind::EmbeddedEuicc,
                    active: true,
                    iccid: None,
                    eid: Some("89049032001001234567890123456789".into()),
                },
            ],
        }),
    );
    assert!(ui.get_has_slot2());
    assert!(ui.get_has_esim());
}

#[test]
fn roaming_and_apn_controls_send_protocol_requests() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));

    let mut snap = TelemetrySnapshot::default();
    snap.modem.roaming_enabled = false;
    snap.modem.roaming = Some(true);
    snap.modem.apn = None;
    c.update(
        ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    assert!(!ui.get_roaming_enabled());
    assert!(ui.get_roaming_active());
    assert_eq!(ui.get_apn_label(), "自动");
    assert_eq!(ui.get_apn_selected(), 0);
    assert_eq!(ui.get_apn_options().row_count(), 5);

    let req = c.action(ui, Action::Roaming, 1).unwrap();
    assert_eq!(req, IpcRequest::SetDataRoaming { enabled: true });
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert!(ui.get_roaming_enabled());

    let req = c.action(ui, Action::Apn, 1).unwrap();
    assert_eq!(
        req,
        IpcRequest::SetApn {
            apn: Some("3gnet".into())
        }
    );
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(ui.get_apn_label(), "3gnet");
    assert_eq!(ui.get_apn_selected(), 1);

    let req = c.action(ui, Action::Apn, 0).unwrap();
    assert_eq!(req, IpcRequest::SetApn { apn: None });
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(ui.get_apn_label(), "自动");
    assert_eq!(ui.get_apn_selected(), 0);

    // Custom APN appears as an extra selectable option.
    snap.modem.apn = Some("cmiot.iot".into());
    c.update(
        ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap),
        }),
    );
    assert_eq!(ui.get_apn_options().row_count(), 6);
    assert_eq!(ui.get_apn_selected(), 5);
    assert_eq!(ui.get_apn_label(), "cmiot.iot");
    assert_eq!(
        c.action(ui, Action::Apn, 5),
        Some(IpcRequest::SetApn {
            apn: Some("cmiot.iot".into())
        })
    );
}

#[test]
fn sms_list_sorting_live_insert_and_reader_overlay() {
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));
    let slot = SimSlot::Slot1;

    c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: vec![
                    SmsMessage {
                        id: 1,
                        slot,
                        direction: SmsDirection::Incoming,
                        number: "10010".into(),
                        text: "较早的短信内容".into(),
                        timestamp_ms: Some(1_766_400_000_000),
                        read: true,
                    },
                    SmsMessage {
                        id: 2,
                        slot,
                        direction: SmsDirection::Incoming,
                        number: "10086".into(),
                        text: "第一行通知\r\n第二行验证码 654321".into(),
                        timestamp_ms: Some(1_766_420_000_000),
                        read: false,
                    },
                ],
            },
        ),
    );
    assert_eq!(screen.ui.get_sms_list().row_count(), 2);
    let first = screen.ui.get_sms_list().row_data(0).unwrap();
    assert_eq!(first.number, "10086");
    assert_eq!(first.preview, "第一行通知 第二行验证码 654321");
    assert_eq!(first.full, "第一行通知\n第二行验证码 654321");

    // Live SmsReceived inserts at top immediately.
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::SmsReceived {
            message: SmsMessage {
                id: 3,
                slot,
                direction: SmsDirection::Incoming,
                number: "95533".into(),
                text: "【建设银行】最新入账提醒".into(),
                timestamp_ms: Some(1_766_430_000_000),
                read: false,
            },
        }),
    );
    assert_eq!(screen.ui.get_sms_list().row_count(), 3);
    assert_eq!(
        screen.ui.get_sms_list().row_data(0).unwrap().number,
        "95533"
    );

    // Tapping the first SMS card on Tab 2 opens the full reader overlay.
    screen.page(2);
    screen.draw(true);
    tap_at(&mut screen, 160, 130);
    assert_eq!(screen.ui.get_sms_open(), 0);
    // Close button in SMS reader overlay (x: 30..290, y: 44 + 336..44 + 380 = 380..424)
    tap_at(&mut screen, 160, 400);
    assert_eq!(screen.ui.get_sms_open(), -1);

    // Manual SMS refresh updates toast.
    let req = c.action(&screen.ui, Action::RefreshSms, 0).unwrap();
    assert_eq!(req, IpcRequest::ListSms { slot });
    c.update(
        &screen.ui,
        Update::Reply(req, IpcResponse::SmsList { messages: vec![] }),
    );
    assert_eq!(screen.ui.get_toast(), "短信已刷新");
    assert_eq!(screen.ui.get_sms_list().row_count(), 0);
}

#[test]
fn readable_preserves_chinese_carriers_and_multiline_sms() {
    assert!(model::embedded_glyph_count() >= 1500);
    assert_eq!(model::readable("中国联通", "MU5250"), "中国联通");
    assert_eq!(model::readable("中国移动", "MU5250"), "中国移动");
    assert_eq!(model::readable("中国电信", "MU5250"), "中国电信");
    assert_eq!(model::readable("中国广电", "MU5250"), "中国广电");
    assert_eq!(model::readable("中文🙂", "未知"), "中文");
    assert_eq!(model::readable("🙂🚀", "未知"), "未知");
    assert_eq!(
        model::readable_multiline("第一行\r\n第二行\n第三行", "空"),
        "第一行\n第二行\n第三行"
    );
    let long_short = "字".repeat(100);
    assert_eq!(model::readable(&long_short, "空").chars().count(), 64);
    let long_sms = "短".repeat(700);
    assert_eq!(
        model::readable_multiline(&long_sms, "空").chars().count(),
        512
    );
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
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot1;
    for code in [ErrorCode::NotEuicc, ErrorCode::Unsupported] {
        c.update(ui, profile_snapshot(slot, "8986001234567890123"));
        assert_eq!(ui.get_profiles().row_count(), 1);
        assert!(ui.get_has_esim());
        c.update(ui, profile_error(slot, code));
        assert_eq!(ui.get_profiles().row_count(), 0);
        assert!(!ui.get_has_esim());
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
    assert_eq!(ui.get_toast(), "正在发送请求...");
    c.update(ui, profile_error(slot, ErrorCode::NotEuicc));
    assert_eq!(ui.get_toast(), "普通 SIM 卡（无 eUICC）");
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
    assert_eq!(ui.get_sms(), "验证码 123456");
    sms.slot = SimSlot::Slot1;
    sms.text = "Other SIM".into();
    c.update(ui, Update::Event(IpcEvent::SmsReceived { message: sms }));
    assert_eq!(ui.get_sms(), "验证码 123456");
    assert_eq!(
        c.action(ui, Action::Brightness, 10),
        Some(IpcRequest::SetBrightness { percent: 70 })
    );
    let req = c.action(ui, Action::Bands, 2).unwrap();
    assert!(
        matches!(&req, IpcRequest::LockBands { bands } if !bands.nr.contains(&1) && bands.nr.contains(&78))
    );
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(ui.get_bands(), 2);
    assert_eq!(ui.get_toast(), "操作完成");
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
    use mu5250_proto::config::{ChargePolicy, NetworkMode};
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
        (Action::Roaming, 1, SetDataRoaming { enabled: true }),
        (Action::Apn, 0, SetApn { apn: None }),
        (
            Action::Apn,
            2,
            SetApn {
                apn: Some("cmnet".into()),
            },
        ),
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
        (Action::RefreshSms, 0, ListSms { slot: SimSlot::Slot1 }),
        (Action::Stock, 0, SwitchToStock),
        (Action::Reboot, 0, Reboot),
        (Action::Poweroff, 0, Shutdown),
    ] {
        assert_eq!(c.action(ui, action, index), Some(request));
    }
}
