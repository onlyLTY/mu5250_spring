use super::*;
use crate::controller::Controller;
use crate::ipc_client::Update;
use crate::wallpaper::{
    self, WaveformHistory, WALLPAPER_COUNT, WAVEFORM_CAPACITY, WAVEFORM_HEIGHT, WAVEFORM_WIDTH,
};
use mu5250_proto::{
    config::{ChargePolicy, ProxyEngine, ProxyMode, WifiBandwidth},
    esim::{EsimProfile, ProfileClass, ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::ErrorCode,
    sms::{SmsDirection, SmsMessage},
    telemetry::{CellTelemetry, Rat, RunningMode, TelemetrySnapshot},
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;

fn ink(frame: &[Rgb565Pixel], (x, y, w, h): (usize, usize, usize, usize)) -> usize {
    (y..y + h)
        .flat_map(|row| (x..x + w).map(move |col| frame[WIDTH * HEIGHT - 1 - row * WIDTH - col].0))
        .filter(|p| ((p >> 5) & 63) > 38 && (p & 31) > 22)
        .count()
}

fn tap_at(screen: &mut Screen, x: i32, y: i32) {
    screen.draw(false);
    let position = slint::LogicalPosition::new(x as f32, y as f32);
    let button = PointerEventButton::Left;
    screen.dispatch_pointer(WindowEvent::PointerPressed { position, button });
    screen.dispatch_pointer(WindowEvent::PointerReleased { position, button });
    screen.draw(false);
}

fn drag(screen: &mut Screen, from: (i32, i32), to: (i32, i32), steps: i32) {
    screen.draw(false);
    let button = PointerEventButton::Left;
    let start = slint::LogicalPosition::new(from.0 as f32, from.1 as f32);
    screen.dispatch_pointer(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    for s in 1..=steps {
        let t = s as f32 / steps as f32;
        let position = slint::LogicalPosition::new(
            from.0 as f32 + (to.0 - from.0) as f32 * t,
            from.1 as f32 + (to.1 - from.1) as f32 * t,
        );
        screen.dispatch_pointer(WindowEvent::PointerMoved { position });
        screen.draw(false);
    }
    let end = slint::LogicalPosition::new(to.0 as f32, to.1 as f32);
    screen.dispatch_pointer(WindowEvent::PointerReleased {
        position: end,
        button,
    });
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
        // Tab 0: clock, hero downlink speed, status banner title, Bento traffic total
        [(120, 10, 80, 22), (14, 66, 160, 48), (24, 262, 119, 34)],
        // Tab 1: header, network mode label, 5G band label
        [(16, 42, 140, 22), (24, 134, 100, 20), (24, 218, 100, 20)],
        // Tab 2: header, first SMS sender, first SMS preview
        [(16, 42, 160, 22), (24, 168, 180, 22), (24, 190, 260, 36)],
        // Tab 3: header, charge policy label, wallpaper picker label
        [(16, 42, 140, 22), (24, 78, 120, 18), (24, 156, 120, 18)],
        // Screen 1 (Bootsplash): brand title, subtitle, stage label
        [(60, 204, 200, 48), (40, 256, 240, 18), (40, 340, 176, 22)],
        // Screen 2 (Charger): battery %, watts, power-on caption
        [(40, 262, 240, 50), (92, 322, 136, 40), (40, 416, 240, 18)],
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
        ink(&screen.frame, (30, 92, 260, 120)) > 80,
        "dynamic Chinese SMS glyphs missing in full reader"
    );
    screen.ui.set_sms_open(-1);

    // Partial dirty-rect updates must still work with the static wallpaper Image backdrop.
    screen.page(0);
    screen.draw(false);
    assert!(screen.draw(false).is_empty());
    screen.ui.set_down("54.5".into());
    let clips = screen.draw(false);
    assert!(!clips.is_empty() && !clips.contains(&Clip::FULL));
}

#[test]
fn wallpapers_render_distinct_dithered_buffers_and_switch_live() {
    let mut averages = Vec::with_capacity(WALLPAPER_COUNT);
    for id in 0..WALLPAPER_COUNT {
        let buf = wallpaper::render_buffer(id, WIDTH, HEIGHT);
        assert_eq!(buf.width() as usize, WIDTH);
        assert_eq!(buf.height() as usize, HEIGHT);
        let pixels = buf.as_slice();
        let count = pixels.len() as f64;
        let (sr, sg, sb) = pixels.iter().fold((0u64, 0u64, 0u64), |acc, p| {
            (acc.0 + p.r as u64, acc.1 + p.g as u64, acc.2 + p.b as u64)
        });
        averages.push((sr as f64 / count, sg as f64 / count, sb as f64 / count));

        // Verify Bayer 4x4 dithering introduces subtle micro-variation in a 4x4 patch.
        let mut patch_r = Vec::with_capacity(16);
        for dy in 0..4 {
            for dx in 0..4 {
                patch_r.push(pixels[(200 + dy) * WIDTH + (120 + dx)].r);
            }
        }
        let spread = patch_r.iter().max().unwrap() - patch_r.iter().min().unwrap();
        assert!(
            (1..=16).contains(&spread),
            "wallpaper {id} Bayer dither spread out of expected range: {spread}"
        );
    }

    // Glacier (0) is cool blue-dominant; Amber (1) and Crimson (3) are warm red-dominant.
    assert!(averages[0].2 > averages[0].0 + 25.0);
    assert!(averages[1].0 > averages[1].2 + 25.0);
    assert!(averages[3].0 > averages[3].1 + 25.0);
    // All 5 wallpapers have distinct mean colors.
    for i in 0..WALLPAPER_COUNT {
        for j in (i + 1)..WALLPAPER_COUNT {
            let dr = (averages[i].0 - averages[j].0).abs();
            let dg = (averages[i].1 - averages[j].1).abs();
            let db = (averages[i].2 - averages[j].2).abs();
            assert!(
                dr + dg + db > 15.0,
                "wallpapers {i} and {j} are too visually similar"
            );
        }
    }

    // Switching wallpapers via Controller works even while offline and updates Palette + UI.
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    assert!(!screen.ui.get_online());
    for id in 0..WALLPAPER_COUNT {
        assert!(c.action(&screen.ui, Action::Wallpaper, id as i32).is_none());
        assert_eq!(screen.ui.get_wallpaper_id(), id as i32);
        let expected = wallpaper::theme(id);
        let accent = screen.ui.global::<Palette>().get_accent();
        assert_eq!(
            (accent.red(), accent.green(), accent.blue()),
            (expected.accent[0], expected.accent[1], expected.accent[2])
        );
        assert!(screen.ui.get_toast().contains(expected.label));
        assert!(!screen.draw(true).is_empty());
    }
}

#[test]
fn waveform_ring_buffer_caps_at_24_samples_and_renders_translucent_curve() {
    let mut wave = WaveformHistory::default();
    for i in 0..30 {
        wave.push((i as f32) * 10.0);
    }
    assert_eq!(wave.len(), WAVEFORM_CAPACITY);
    let samples = wave.samples();
    assert_eq!(samples.first().copied(), Some(60.0));
    assert_eq!(samples.last().copied(), Some(290.0));

    let buf = wave.render_buffer(wallpaper::theme(0).accent);
    assert_eq!(buf.width() as usize, WAVEFORM_WIDTH);
    assert_eq!(buf.height() as usize, WAVEFORM_HEIGHT);
    let pixels = buf.as_slice();
    // Curve should have bright stroke pixels and translucent fill pixels, plus transparent air above.
    let transparent = pixels.iter().filter(|p| p.a == 0).count();
    let stroke = pixels.iter().filter(|p| p.a >= 180).count();
    let fill = pixels.iter().filter(|p| p.a > 5 && p.a < 140).count();
    assert!(transparent > 1000, "expected transparent space above curve");
    assert!(stroke > 200, "expected crisp stroke along waveform");
    assert!(fill > 400, "expected soft translucent fill under curve");

    // Controller pushes every telemetry snapshot into the 24-sample waveform history.
    let screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));
    for i in 0..30u64 {
        let mut snap = TelemetrySnapshot::default();
        snap.traffic.downlink_bps = (i + 1) * 10_000_000;
        c.update(
            &screen.ui,
            Update::Event(IpcEvent::Telemetry {
                snapshot: Box::new(snap),
            }),
        );
    }
    assert_eq!(c.waveform_len(), WAVEFORM_CAPACITY);
}

#[test]
fn horizontal_swipe_switches_tabs_without_interfering_with_scroll_or_overlays() {
    let mut screen = Screen::new().unwrap();
    let requests = Rc::new(RefCell::new(vec![]));
    let actions = requests.clone();
    screen
        .ui
        .on_action(move |a, n| actions.borrow_mut().push((a, n)));

    assert_eq!(screen.ui.get_tab(), 0);
    // Swipe left across Home -> Tab 1 (starting over status banner must NOT trigger accidental click)
    drag(&mut screen, (260, 190), (140, 194), 6);
    assert_eq!(screen.ui.get_tab(), 1);
    assert!(requests.borrow().is_empty());

    // Swipe left inside Tab 1 Flickable -> Tab 2 -> Tab 3 -> clamps at Tab 3
    drag(&mut screen, (260, 200), (130, 205), 6);
    assert_eq!(screen.ui.get_tab(), 2);
    drag(&mut screen, (260, 200), (130, 200), 6);
    assert_eq!(screen.ui.get_tab(), 3);
    drag(&mut screen, (260, 200), (130, 200), 6);
    assert_eq!(screen.ui.get_tab(), 3);

    // Predominantly vertical drag on Tab 3 must NOT switch tabs (preserves Flickable scrolling)
    drag(&mut screen, (160, 340), (190, 180), 8);
    assert_eq!(screen.ui.get_tab(), 3);

    // Swipe while a modal overlay is open must be ignored
    screen.ui.set_confirm(1);
    drag(&mut screen, (60, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 3);
    screen.ui.set_confirm(-1);

    screen.ui.set_apn_picker(true);
    drag(&mut screen, (60, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 3);
    screen.ui.set_apn_picker(false);

    // Swipe right back down to Tab 0 -> clamps at 0
    drag(&mut screen, (80, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 2);
    drag(&mut screen, (80, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 1);
    drag(&mut screen, (80, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 0);
    drag(&mut screen, (80, 200), (220, 200), 6);
    assert_eq!(screen.ui.get_tab(), 0);
}

#[test]
fn home_status_bar_bento_tiles_and_quick_navigation() {
    let mut screen = Screen::new().unwrap();
    let clock = model::current_clock();
    assert_eq!(clock.len(), 5);
    assert_eq!(&clock.as_str()[2..3], ":");
    assert_eq!(screen.ui.get_clock().len(), 5);

    let mut snap = TelemetrySnapshot::default();
    snap.modem.connected = true;
    snap.modem.carrier = Some("中国联通".into());
    snap.modem.roaming = Some(false);
    snap.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100_000),
        rsrp_dbm_x10: Some(-920),
        sinr_db_x10: Some(150),
        ..Default::default()
    });
    snap.battery.level_percent = Some(80);
    snap.battery.power_mw = Some(5500);
    snap.battery.policy = Some(ChargePolicy::Limited);
    snap.thermal.modem_mc = Some(26_000);
    snap.thermal.cpu_mc = Some(33_000);
    snap.wifi.enabled = true;
    screen.ui.set_online(true);
    model::telemetry(&screen.ui, &snap);

    assert_eq!(screen.ui.get_signal_bars(), 3);
    assert_eq!(screen.ui.get_status_rat_band(), "5G n78");
    assert_eq!(screen.ui.get_battery_pill(), "+80");
    assert_eq!(screen.ui.get_status_title(), "中国联通 · 网络连接正常");
    assert_eq!(
        screen.ui.get_status_subtitle(),
        "5G NR SA n78 · 100MHz · -92dBm · SINR 15"
    );
    assert_eq!(screen.ui.get_thermal_line(), "26° · CPU 33°");

    // Roaming flips status bar compact label cleanly.
    snap.modem.roaming = Some(true);
    snap.battery.power_mw = Some(0);
    snap.battery.policy = Some(ChargePolicy::Bypass);
    model::telemetry(&screen.ui, &snap);
    assert_eq!(screen.ui.get_status_rat_band(), "5G 漫游");
    assert_eq!(screen.ui.get_battery_pill(), "80");
    assert_eq!(screen.ui.get_charging(), "0mA直供");

    // Home interactive jumps: banner -> Tab 1, traffic tile -> Tab 2, power tile -> Tab 3, SMS pill -> Tab 2.
    screen.ui.set_tab(0);
    tap_at(&mut screen, 160, 194);
    assert_eq!(screen.ui.get_tab(), 1);
    screen.ui.set_tab(0);
    tap_at(&mut screen, 80, 280);
    assert_eq!(screen.ui.get_tab(), 2);
    screen.ui.set_tab(0);
    tap_at(&mut screen, 236, 280);
    assert_eq!(screen.ui.get_tab(), 3);
    screen.ui.set_tab(0);
    tap_at(&mut screen, 260, 362);
    assert_eq!(screen.ui.get_tab(), 2);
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
    // Floating dock Tab 1 ("快捷") center: (124, 439)
    tap_at(&mut screen, 124, 439);
    assert_eq!(tab_confirm(&screen), (1, -1));
    // Redial PrimaryPill in Tab 1 Flickable (y: 70 + 2..70 + 48 = 72..118)
    tap_at(&mut screen, 160, 95);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Redial, 0)));
    // Roaming toggle (y: 70 + 226..70 + 270 = 296..340, x: 12..155)
    tap_at(&mut screen, 80, 318);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Roaming, 1)));
    // APN button opens picker (x: 165..308, y: 296..340)
    tap_at(&mut screen, 235, 318);
    assert!(screen.ui.get_apn_picker());
    // 5 options => card height = 338, y = 71; option 1 ("3gnet") is at y = 71 + 48 + 46 = 165..205
    tap_at(&mut screen, 160, 185);
    assert!(!screen.ui.get_apn_picker());
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Apn, 1)));

    // Floating dock Tab 3 ("系统") center: (268, 439)
    tap_at(&mut screen, 268, 439);
    assert_eq!(tab_confirm(&screen), (3, -1));
    // Wallpaper chip 1 ("暮丘") in Tab 3 Flickable (y: 70 + 80 + 26 = 176..212, x: 12 + 66 = 78..130)
    tap_at(&mut screen, 104, 194);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Wallpaper, 1)));

    // Scroll Tab 3 Flickable to bottom (max scroll = 418 - 318 = 100px)
    drag(&mut screen, (160, 360), (160, 210), 8);
    for (x, y, index, action) in [
        (160, 306, 0, Action::Stock),
        (80, 358, 1, Action::Reboot),
        (235, 358, 2, Action::Poweroff),
    ] {
        tap_at(&mut screen, x, y);
        assert_eq!(tab_confirm(&screen), (3, index));
        assert!(requests.borrow().is_empty());
        // Cancel button in confirm modal (x: 28..155, y: 256..302)
        tap_at(&mut screen, 90, 279);
        assert_eq!(tab_confirm(&screen), (3, -1));
        assert!(requests.borrow().is_empty());
        tap_at(&mut screen, x, y);
        // Confirm button in confirm modal (x: 165..292, y: 256..302)
        tap_at(&mut screen, 228, 279);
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
    assert!(screen.ui.get_has_unread_sms());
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

    // Tapping the first SMS card on Tab 2 opens the full reader overlay (y: 116..186).
    screen.page(2);
    screen.draw(true);
    tap_at(&mut screen, 160, 150);
    assert_eq!(screen.ui.get_sms_open(), 0);
    // Close button in SMS reader overlay (x: 30..290, y: 40 + 342..40 + 386 = 382..426)
    tap_at(&mut screen, 160, 404);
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
    assert!(!screen.ui.get_has_unread_sms());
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
    use mu5250_proto::config::NetworkMode;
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
