use super::*;
use crate::controller::Controller;
use crate::graphics::{self, QR_SIZE, TRAFFIC_CHART_HEIGHT, TRAFFIC_CHART_WIDTH};
use crate::ipc_client::Update;
use crate::wallpaper::{
    self, WaveformHistory, WALLPAPER_COUNT, WAVEFORM_CAPACITY, WAVEFORM_HEIGHT, WAVEFORM_WIDTH,
};
use mu5250_proto::{
    config::{
        ChargePolicy, HighSpeedRailMode, NetworkMode, ProxyEngine, ProxyMode, UsbMode, WifiBand,
        WifiBandwidth,
    },
    esim::{EsimProfile, ProfileClass, ProfileState, SimKind, SimSlot, SimSlotInfo},
    ipc::{ErrorCode, ProxyGroupInfo, ProxyNodeItem},
    sms::{SmsDirection, SmsMessage},
    telemetry::{
        ApnProfileSummary, CellTelemetry, DailyTraffic, DeviceIdentity, Rat, RunningMode,
        TelemetrySnapshot, TrafficHistory, TypecPowerRole, WifiClient,
    },
    IpcEvent, IpcRequest, IpcResponse,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;

fn ink(frame: &[Rgb565Pixel], (x, y, w, h): (usize, usize, usize, usize)) -> usize {
    (y..y + h)
        .flat_map(|row| (x..x + w).map(move |col| frame[WIDTH * HEIGHT - 1 - row * WIDTH - col].0))
        .filter(|p| ((p >> 5) & 63) > 36 && (p & 31) > 20)
        .count()
}

fn dark_ink(frame: &[Rgb565Pixel], (x, y, w, h): (usize, usize, usize, usize)) -> usize {
    (y..y + h)
        .flat_map(|row| (x..x + w).map(move |col| frame[WIDTH * HEIGHT - 1 - row * WIDTH - col].0))
        .filter(|p| ((p >> 11) & 31) < 12 && ((p >> 5) & 63) < 24 && (p & 31) < 12)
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

fn settle_animations(screen: &mut Screen) {
    advance_test_clock(300);
    screen.draw(false);
    advance_test_clock(16);
    screen.draw(false);
}

fn drag_raw(screen: &mut Screen, from: (i32, i32), to: (i32, i32), steps: i32) {
    screen.draw(false);
    let button = PointerEventButton::Left;
    let start = slint::LogicalPosition::new(from.0 as f32, from.1 as f32);
    screen.dispatch_pointer(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    for s in 1..=steps {
        advance_test_clock(8);
        let t = s as f32 / steps as f32;
        let position = slint::LogicalPosition::new(
            from.0 as f32 + (to.0 - from.0) as f32 * t,
            from.1 as f32 + (to.1 - from.1) as f32 * t,
        );
        screen.dispatch_pointer(WindowEvent::PointerMoved { position });
        screen.draw(false);
    }
    advance_test_clock(8);
    let end = slint::LogicalPosition::new(to.0 as f32, to.1 as f32);
    screen.dispatch_pointer(WindowEvent::PointerReleased {
        position: end,
        button,
    });
    screen.draw(false);
}

fn drag(screen: &mut Screen, from: (i32, i32), to: (i32, i32), steps: i32) {
    drag_raw(screen, from, to, steps);
    settle_animations(screen);
}

fn export_frame_if_requested(frame: &[Rgb565Pixel], name: &str) {
    if let Some(path) = std::env::var_os("MU5250_TEST_FRAMES") {
        let dir = PathBuf::from(path);
        let _ = std::fs::create_dir_all(&dir);
        let raw: Vec<_> = frame
            .iter()
            .rev()
            .flat_map(|p| p.0.to_le_bytes())
            .collect();
        std::fs::write(dir.join(format!("{name}.rgb565")), raw).unwrap();
    }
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
fn zero_missing_glyphs_and_zero_legacy_brand_strings() {
    let glyph_src = include_str!("../ui/glyphs.slint");
    let glyphs: std::collections::HashSet<char> =
        glyph_src.chars().filter(|c| !c.is_ascii()).collect();

    let sources = [
        ("ui/main.slint", include_str!("../ui/main.slint")),
        ("ui/components.slint", include_str!("../ui/components.slint")),
        ("src/model.rs", include_str!("model.rs")),
        ("src/controller.rs", include_str!("controller.rs")),
        ("src/wallpaper.rs", include_str!("wallpaper.rs")),
        ("src/graphics.rs", include_str!("graphics.rs")),
    ];

    let mut missing = Vec::new();
    for (name, content) in sources {
        assert!(
            !content.to_ascii_lowercase().contains("pinn"),
            "forbidden brand reference found in {name}"
        );
        // Check every string literal's non-ASCII characters against EmbeddedGlyphs
        let mut in_str = false;
        let mut escaped = false;
        for ch in content.chars() {
            if in_str {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                } else if !ch.is_ascii()
                    && !matches!(ch, '↓' | '↑' | '•')
                    && !glyphs.contains(&ch)
                {
                    missing.push((name, ch));
                }
            } else if ch == '"' {
                in_str = true;
            }
        }
    }
    assert!(
        missing.is_empty(),
        "characters missing from ui/glyphs.slint: {missing:?}"
    );
}

#[test]
fn all_main_screens_subpages_and_special_screens_render_cleanly() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);

    // 3 main screens + Bootsplash + Charger
    let main_boxes = [
        // Tab 0: Home (full-bleed, no dock): clock, hero downlink, status banner, Bento traffic
        (
            "home",
            0,
            [(120, 10, 80, 22), (16, 74, 160, 48), (26, 310, 116, 30)],
        ),
        // Tab 1: Quick Entry Hub (header, 2x3 glass tiles, bottom nav card)
        (
            "quick",
            1,
            [(16, 42, 140, 24), (24, 100, 120, 48), (24, 356, 200, 76)],
        ),
        // Tab 2: Tools & System
        (
            "system",
            2,
            [(16, 42, 140, 22), (28, 100, 180, 36), (28, 148, 180, 36)],
        ),
        // Screen 1: Bootsplash
        (
            "bootsplash",
            3,
            [(60, 204, 200, 48), (40, 256, 240, 18), (40, 340, 176, 22)],
        ),
        // Screen 2: Charger
        (
            "charger",
            4,
            [(40, 262, 240, 50), (92, 322, 136, 40), (40, 416, 240, 18)],
        ),
    ];
    for (name, idx, areas) in main_boxes {
        screen.page(idx);
        assert_eq!(screen.draw(true), [Clip::FULL]);
        export_frame_if_requested(&screen.frame, name);
        for area in areas {
            assert!(
                ink(&screen.frame, area) > 20,
                "missing text on screen {name}, {area:?}"
            );
        }
    }

    // All 11 subpages on calm dark #0b111d background
    screen.ui.set_screen(0);
    struct SubpageCheck {
        name: &'static str,
        page: i32,
        area: (usize, usize, usize, usize),
        check_dark: bool,
    }
    let subpages = [
        SubpageCheck { name: "sub1_qr", page: 1, area: (62, 72, 196, 196), check_dark: true },
        SubpageCheck { name: "sub2_power", page: 2, area: (32, 60, 150, 46), check_dark: false },
        SubpageCheck { name: "sub3_clients", page: 3, area: (28, 126, 180, 40), check_dark: false },
        SubpageCheck { name: "sub4_traffic", page: 4, area: (30, 80, 200, 44), check_dark: false },
        SubpageCheck { name: "sub5_wifi", page: 5, area: (30, 62, 180, 40), check_dark: false },
        SubpageCheck { name: "sub6_diag", page: 6, area: (30, 138, 220, 40), check_dark: false },
        SubpageCheck { name: "sub7_cellular", page: 7, area: (30, 186, 110, 30), check_dark: false },
        SubpageCheck { name: "sub8_sms", page: 8, area: (28, 110, 220, 50), check_dark: false },
        SubpageCheck { name: "sub9_about", page: 9, area: (30, 242, 200, 40), check_dark: false },
        SubpageCheck { name: "sub10_3c", page: 10, area: (98, 76, 96, 60), check_dark: true },
        SubpageCheck { name: "sub11_identity", page: 11, area: (30, 62, 240, 140), check_dark: false },
        SubpageCheck { name: "sub12_usb", page: 12, area: (30, 120, 240, 260), check_dark: false },
        SubpageCheck { name: "sub13_proxy", page: 13, area: (24, 58, 272, 200), check_dark: false },
    ];
    for SubpageCheck { name, page: sp, area, check_dark } in subpages {
        screen.ui.set_subpage(sp);
        assert_eq!(screen.draw(true), [Clip::FULL]);
        export_frame_if_requested(&screen.frame, name);
        // Header "< 返回" + title must always render bright pixels
        assert!(
            ink(&screen.frame, (84, 10, 152, 28)) > 20,
            "missing header title on {name}"
        );
        let count = if check_dark {
            dark_ink(&screen.frame, area)
        } else {
            ink(&screen.frame, area)
        };
        assert!(count > 40, "missing content on {name}, {area:?} (got {count})");
    }

    // Subpage 2 scrolled to bottom: verify all 4 new hardware/power cards render cleanly
    screen.ui.set_subpage(2);
    assert_eq!(screen.draw(true), [Clip::FULL]);
    for _ in 0..3 {
        drag(&mut screen, (160, 420), (160, 120), 10);
    }
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "power_bottom_v2");
    for area in [
        (24, 56, 260, 82),   // Card 6: Type-C role
        (24, 154, 260, 74),  // Card 7: Powerbank mode
        (24, 246, 260, 66),  // Card 8: USB mode entry
        (24, 330, 260, 136), // Card 9: Hardware resources
    ] {
        assert!(
            ink(&screen.frame, area) > 30,
            "missing content on power_bottom_v2, {area:?}"
        );
    }

    // Subpage 7 scrolled to bottom: verify extended QoS/AMBR table & WAN IPv4/IPv6 render cleanly
    screen.ui.set_subpage(7);
    assert_eq!(screen.draw(true), [Clip::FULL]);
    for _ in 0..2 {
        drag(&mut screen, (160, 420), (160, 120), 10);
    }
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "sub7_cellular_bottom");
    assert!(
        ink(&screen.frame, (24, 390, 260, 76)) > 40,
        "missing WAN IPv4/IPv6 rows at bottom of subpage 7"
    );

    // Dynamic Chinese SMS text in full reader modal
    screen.ui.set_subpage(8);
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

    // Partial dirty-rect updates must still work on Home screen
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

    assert!(averages[0].2 > averages[0].0 + 25.0);
    assert!(averages[1].0 > averages[1].2 + 25.0);
    assert!(averages[3].0 > averages[3].1 + 25.0);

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
    let transparent = pixels.iter().filter(|p| p.a == 0).count();
    let stroke = pixels.iter().filter(|p| p.a >= 180).count();
    let fill = pixels.iter().filter(|p| p.a > 5 && p.a < 140).count();
    assert!(transparent > 1000, "expected transparent space above curve");
    assert!(stroke > 200, "expected crisp stroke along waveform");
    assert!(fill > 400, "expected soft translucent fill under curve");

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
fn three_main_screens_dots_horizontal_swipe_and_left_edge_back_gesture() {
    let mut screen = Screen::new().unwrap();
    let requests = Rc::new(RefCell::new(vec![]));
    let actions = requests.clone();
    screen
        .ui
        .on_action(move |a, n| actions.borrow_mut().push((a, n)));

    assert_eq!(screen.ui.get_tab(), 0);
    assert_eq!(screen.ui.get_subpage(), 0);

    // Swipe left across 3 main screens: 0 -> 1 -> 2 -> clamps at 2
    drag(&mut screen, (260, 220), (140, 224), 6);
    assert_eq!(screen.ui.get_tab(), 1);
    assert!(requests.borrow().is_empty());

    drag(&mut screen, (260, 220), (130, 222), 6);
    assert_eq!(screen.ui.get_tab(), 2);
    drag(&mut screen, (260, 220), (130, 220), 6);
    assert_eq!(screen.ui.get_tab(), 2);

    // Vertical scroll inside Tab 2 does NOT switch tabs
    drag(&mut screen, (160, 360), (185, 180), 8);
    assert_eq!(screen.ui.get_tab(), 2);

    // Tapping bottom 3-dot pagination indicators switches tabs directly
    tap_at(&mut screen, 128, 462); // dot 0
    assert_eq!(screen.ui.get_tab(), 0);
    tap_at(&mut screen, 160, 462); // dot 1
    assert_eq!(screen.ui.get_tab(), 1);
    tap_at(&mut screen, 192, 462); // dot 2
    assert_eq!(screen.ui.get_tab(), 2);

    // Swipe right back to Tab 0 -> clamps at 0
    drag(&mut screen, (80, 220), (220, 220), 6);
    assert_eq!(screen.ui.get_tab(), 1);
    drag(&mut screen, (80, 220), (220, 220), 6);
    assert_eq!(screen.ui.get_tab(), 0);
    drag(&mut screen, (80, 220), (220, 220), 6);
    assert_eq!(screen.ui.get_tab(), 0);

    // Home cards & pills jump into subpages:
    // Status banner (y=198..264) -> Subpage 6 (稳网诊断)
    tap_at(&mut screen, 160, 230);
    assert_eq!(screen.ui.get_subpage(), 6);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::OpenSubpage, 6)));

    // Cellular summary card in 稳网诊断 (y=48+82..48+186 = 130..234) -> Subpage 7 (蜂窝详情)
    tap_at(&mut screen, 160, 170);
    assert_eq!(screen.ui.get_subpage(), 7);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::OpenSubpage, 7)));

    // Non-edge horizontal swipe (start x = 80 >= 36) on subpage does NOT pop back
    drag(&mut screen, (80, 240), (220, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 7);

    // Left-edge right-swipe (start x = 14 < 36, dx = 96 > 52) pops 蜂窝详情 (7) -> 稳网诊断 (6)
    drag(&mut screen, (14, 240), (110, 244), 6);
    assert_eq!(screen.ui.get_subpage(), 6);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Back, 7)));

    // Left-edge right-swipe again pops 稳网诊断 (6) -> Home (0)
    drag(&mut screen, (18, 240), (120, 242), 6);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert_eq!(requests.borrow_mut().pop(), Some((Action::Back, 6)));

    // Home left Bento tile (历史流量) -> Subpage 4
    tap_at(&mut screen, 80, 320);
    assert_eq!(screen.ui.get_subpage(), 4);
    tap_at(&mut screen, 36, 24); // "< 返回" top-left button
    assert_eq!(screen.ui.get_subpage(), 0);

    // Home right Bento tile (供电 · 温控) -> Subpage 2
    tap_at(&mut screen, 236, 320);
    assert_eq!(screen.ui.get_subpage(), 2);
    tap_at(&mut screen, 36, 24);
    assert_eq!(screen.ui.get_subpage(), 0);

    // Home bottom frosted white pill (扫码连网) -> Subpage 1
    tap_at(&mut screen, 110, 408);
    assert_eq!(screen.ui.get_subpage(), 1);
    tap_at(&mut screen, 36, 24);
    assert_eq!(screen.ui.get_subpage(), 0);

    // Home bottom right glass pill (已连设备) -> Subpage 3
    tap_at(&mut screen, 260, 408);
    assert_eq!(screen.ui.get_subpage(), 3);
    tap_at(&mut screen, 36, 24);
    assert_eq!(screen.ui.get_subpage(), 0);

    // 3C (10) & Device ID (11) always pop back to About (9) -> Home (0)
    screen.ui.set_subpage(10);
    screen.ui.set_subpage_prev(-1);
    drag(&mut screen, (12, 240), (100, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 9);
    screen.ui.set_subpage(11);
    screen.ui.set_subpage_prev(9);
    drag(&mut screen, (12, 240), (100, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 9);
    drag(&mut screen, (12, 240), (100, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 0);

    // Edge swipe while modal is open must be ignored
    screen.ui.set_subpage(6);
    screen.ui.set_apn_picker(true);
    drag(&mut screen, (12, 240), (120, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 6);
    screen.ui.set_apn_picker(false);
}

#[test]
fn wifi_qr_generation_escaping_and_15s_passphrase_reveal() {
    assert_eq!(
        graphics::wifi_qr_payload("MU5250:5G;Home", Some("p@ss,word\\1")),
        r"WIFI:T:WPA;S:MU5250\:5G\;Home;P:p@ss\,word\\1;;"
    );
    assert_eq!(
        graphics::wifi_qr_payload("OpenNet", None),
        "WIFI:T:nopass;S:OpenNet;;"
    );

    let buf = graphics::render_wifi_qr_buffer("MU5250_5G", Some("secret-pass-123"));
    assert_eq!(buf.width() as usize, QR_SIZE);
    assert_eq!(buf.height() as usize, QR_SIZE);
    let pixels = buf.as_slice();
    let dark = pixels.iter().filter(|p| p.r < 40).count();
    let light = pixels.iter().filter(|p| p.r > 240).count();
    assert!(dark > 4000, "expected real QR dark modules, got {dark}");
    assert!(light > 10000, "expected crisp white quiet zone & light modules, got {light}");
    // Top-left corner must be quiet zone white
    assert_eq!(pixels[0].r, 255);

    // Controller flow: opening subpage 1 requests GetWifiCredentials, reveal hides after 15s
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    assert_eq!(
        c.action(ui, Action::OpenSubpage, 1),
        Some(IpcRequest::GetWifiCredentials)
    );
    c.update(
        ui,
        Update::Reply(
            IpcRequest::GetWifiCredentials,
            IpcResponse::WifiCredentials {
                ssid: "MU5250_Pro".into(),
                passphrase: Some("12345678".into()),
                band: WifiBand::Ghz5,
                channel: 149,
                bandwidth: WifiBandwidth::Eht80,
                enabled: true,
            },
        ),
    );
    assert_eq!(ui.get_qr_ssid(), "MU5250_Pro");
    assert_eq!(ui.get_qr_band_info(), "5 GHz · 80 MHz · CH 149");
    assert!(ui.get_qr_has_pass());
    assert!(!ui.get_qr_pass_revealed());

    assert!(c.action(ui, Action::ToggleQrPass, 0).is_none());
    assert!(ui.get_qr_pass_revealed());
    assert_eq!(ui.get_qr_pass_countdown(), 15);

    let after_16s = Instant::now() + Duration::from_secs(16);
    c.tick(ui, after_16s);
    assert!(!ui.get_qr_pass_revealed());
    assert_eq!(ui.get_qr_pass_countdown(), 0);
}

#[test]
fn traffic_history_30_day_chart_and_ledger_rendering() {
    let accent = wallpaper::theme(0).accent;
    // Empty history
    let empty_buf = graphics::render_traffic_chart_buffer(&[], accent);
    assert_eq!(empty_buf.width() as usize, TRAFFIC_CHART_WIDTH);
    assert_eq!(empty_buf.height() as usize, TRAFFIC_CHART_HEIGHT);
    assert!(empty_buf.as_slice().iter().any(|p| p.a > 0));

    // Single day
    let one_day = vec![DailyTraffic {
        date: "2026-12-23".into(),
        rx_bytes: 1_500_000_000,
        tx_bytes: 250_000_000,
    }];
    let one_buf = graphics::render_traffic_chart_buffer(&one_day, accent);
    assert!(one_buf.as_slice().iter().filter(|p| p.a > 180).count() > 150);

    // 35 days (caps to latest 30 in enlarged 272x192 chart; no daily breakdown list)
    assert_eq!(TRAFFIC_CHART_WIDTH, 272);
    assert_eq!(TRAFFIC_CHART_HEIGHT, 192);
    let slint_src = include_str!("../ui/main.slint");
    let sp4_start = slint_src
        .find("if root.subpage == 4:")
        .expect("missing subpage 4 block in main.slint");
    let sp5_start = slint_src[sp4_start..]
        .find("if root.subpage == 5:")
        .expect("missing subpage 5 block in main.slint");
    let sp4_block = &slint_src[sp4_start..sp4_start + sp5_start];
    for forbidden in ["每日明细", "暂无每日统计记录", "daily-traffic", "Flickable"] {
        assert!(
            !sp4_block.contains(forbidden),
            "subpage 4 must not contain {forbidden:?}"
        );
    }
    assert!(sp4_block.contains("\"今日 \" + root.traffic-today"));
    assert!(sp4_block.contains("历史用量曲线（近 30 天）"));

    let mut daily = Vec::new();
    for i in 1..=35u64 {
        daily.push(DailyTraffic {
            date: format!("2026-11-{i:02}"),
            rx_bytes: (i * 180_000_000) + 500_000_000,
            tx_bytes: i * 35_000_000,
        });
    }
    let full_buf = graphics::render_traffic_chart_buffer(&daily, accent);
    assert!(full_buf.as_slice().iter().filter(|p| p.a >= 200).count() > 250);
    assert!(
        full_buf
            .as_slice()
            .iter()
            .filter(|p| p.a > 10 && p.a < 120)
            .count()
            > 1800
    );

    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    let boot_reqs = c.update(&screen.ui, Update::Connected(true));
    assert_eq!(boot_reqs, vec![IpcRequest::GetTrafficHistory]);
    assert_eq!(
        c.action(&screen.ui, Action::OpenSubpage, 4),
        Some(IpcRequest::GetTrafficHistory)
    );
    c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::GetTrafficHistory,
            IpcResponse::TrafficHistory {
                history: TrafficHistory {
                    total_rx_bytes: 36_800_000_000,
                    total_tx_bytes: 6_400_000_000,
                    today_rx_bytes: 1_100_000_000,
                    today_tx_bytes: 200_000_000,
                    daily,
                },
            },
        ),
    );
    assert_eq!(screen.ui.get_total(), "43.2 GB");
    assert_eq!(screen.ui.get_traffic_today(), "1.30 GB");
    assert_eq!(screen.ui.get_traffic_date_start(), "2026-11-06");
    assert_eq!(screen.ui.get_traffic_date_end(), "2026-11-35");

    screen.ui.set_subpage(4);
    assert_eq!(screen.draw(true), [Clip::FULL]);
    assert!(
        ink(&screen.frame, (24, 226, 272, 192)) > 400,
        "enlarged 30-day traffic curve should render clearly inside Card 2"
    );
}

#[test]
fn telemetry_updates_traffic_totals_live_and_handles_counter_reset() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    assert_eq!(c.update(ui, Update::Connected(true)), vec![IpcRequest::GetTrafficHistory]);
    assert_eq!(ui.get_subpage(), 0);

    // Load initial authoritative TrafficHistory without ever opening subpage 4
    c.update(
        ui,
        Update::Reply(
            IpcRequest::GetTrafficHistory,
            IpcResponse::TrafficHistory {
                history: TrafficHistory {
                    total_rx_bytes: 1_000_000_000,
                    total_tx_bytes: 200_000_000,
                    today_rx_bytes: 100_000_000,
                    today_tx_bytes: 50_000_000,
                    daily: vec![],
                },
            },
        ),
    );
    assert_eq!(ui.get_total(), "1.20 GB");
    assert_eq!(ui.get_traffic_rx_total(), "1.00 GB");
    assert_eq!(ui.get_traffic_tx_total(), "200.0 MB");
    assert_eq!(ui.get_traffic_today(), "150.0 MB");

    let send_telemetry = |c: &mut Controller, rx: u64, tx: u64| {
        let mut snap = TelemetrySnapshot::default();
        snap.traffic.downlink_bytes = rx;
        snap.traffic.uplink_bytes = tx;
        c.update(
            ui,
            Update::Event(IpcEvent::Telemetry {
                snapshot: Box::new(snap),
            }),
        );
    };

    // First telemetry establishes session baseline without double-counting into history
    send_telemetry(&mut c, 50_000_000, 10_000_000);
    assert_eq!(ui.get_total(), "1.20 GB");
    assert_eq!(ui.get_traffic_rx_total(), "1.00 GB");
    assert_eq!(ui.get_traffic_tx_total(), "200.0 MB");
    assert_eq!(ui.get_traffic_today(), "150.0 MB");

    // Subsequent telemetry increments update Home/ledger totals live without opening subpage 4
    send_telemetry(&mut c, 350_000_000, 110_000_000);
    assert_eq!(ui.get_subpage(), 0);
    assert_eq!(ui.get_total(), "1.60 GB");
    assert_eq!(ui.get_traffic_rx_total(), "1.30 GB");
    assert_eq!(ui.get_traffic_tx_total(), "300.0 MB");
    assert_eq!(ui.get_traffic_today(), "550.0 MB");

    // Session counter reset (cur < prev) resets baseline without double-counting
    send_telemetry(&mut c, 80_000_000, 20_000_000);
    assert_eq!(ui.get_total(), "1.60 GB");
    assert_eq!(ui.get_traffic_rx_total(), "1.30 GB");
    assert_eq!(ui.get_traffic_tx_total(), "300.0 MB");
    assert_eq!(ui.get_traffic_today(), "550.0 MB");

    // Further increments after reset accumulate smoothly from the new baseline
    send_telemetry(&mut c, 280_000_000, 70_000_000);
    assert_eq!(ui.get_total(), "1.85 GB");
    assert_eq!(ui.get_traffic_rx_total(), "1.50 GB");
    assert_eq!(ui.get_traffic_tx_total(), "350.0 MB");
    assert_eq!(ui.get_traffic_today(), "800.0 MB");

    // Sleep -> wake requests GetTrafficHistory and resets baseline so waking does not double-count
    assert_eq!(c.sleep(ui, true), vec![IpcRequest::Unsubscribe]);
    let wake_reqs = c.sleep(ui, false);
    assert!(wake_reqs.contains(&IpcRequest::GetTrafficHistory));
    send_telemetry(&mut c, 500_000_000, 100_000_000);
    assert_eq!(ui.get_total(), "1.85 GB");
    c.update(
        ui,
        Update::Reply(
            IpcRequest::GetTrafficHistory,
            IpcResponse::TrafficHistory {
                history: TrafficHistory {
                    total_rx_bytes: 2_000_000_000,
                    total_tx_bytes: 500_000_000,
                    today_rx_bytes: 20_000_000,
                    today_tx_bytes: 5_000_000,
                    daily: vec![],
                },
            },
        ),
    );
    assert_eq!(ui.get_total(), "2.50 GB");
    assert_eq!(ui.get_traffic_today(), "25.0 MB");
}

#[test]
fn wifi_client_blocking_unblocking_and_wifi_config_preserves_passphrase() {
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let mut snap = TelemetrySnapshot::default();
    snap.wifi.enabled = true;
    snap.wifi.ssid = Some("MU5250_Lab".into());
    snap.wifi.band = Some(WifiBand::Ghz5);
    snap.wifi.channel = Some(149);
    snap.wifi.bandwidth = Some(WifiBandwidth::Eht80);
    snap.wifi.clients = vec![WifiClient {
        mac: "02:aa:bb:01:23:45".into(),
        hostname: Some("TestPhone".into()),
        ipv4: Some("192.168.0.50".parse().unwrap()),
        ipv6: Vec::new(),
        rssi_dbm: Some(-52),
        connected_secs: Some(3660),
    }];
    snap.wifi.blacklist = vec!["02:de:ad:be:ef:01".into()];
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap),
        }),
    );

    assert_eq!(screen.ui.get_wifi_client_count(), 1);
    let client_row = screen.ui.get_wifi_clients().row_data(0).unwrap();
    assert_eq!(client_row.name, "TestPhone");
    assert_eq!(client_row.masked_mac, "02:aa:**:**:23:45");
    assert_eq!(client_row.rssi, "-52 dBm");
    assert_eq!(client_row.duration, "1时1分");
    assert_eq!(screen.ui.get_wifi_blacklist().row_count(), 1);

    // Block client -> sends BlockWifiClient and refreshes status on Ok
    let req = c.action(&screen.ui, Action::BlockClient, 0).unwrap();
    assert_eq!(
        req,
        IpcRequest::BlockWifiClient {
            mac: "02:aa:bb:01:23:45".into()
        }
    );
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);

    // Unblock client -> sends UnblockWifiClient
    let req = c.action(&screen.ui, Action::UnblockClient, 0).unwrap();
    assert_eq!(
        req,
        IpcRequest::UnblockWifiClient {
            mac: "02:de:ad:be:ef:01".into()
        }
    );
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);

    // Bandwidth & channel updates send SetWifiConfig with passphrase: None
    let bw_req = c.action(&screen.ui, Action::WifiBandwidth, 160).unwrap();
    match &bw_req {
        IpcRequest::SetWifiConfig { config } => {
            assert_eq!(config.ssid, "MU5250_Lab");
            assert!(config.passphrase.is_none());
            assert_eq!(config.bandwidth, WifiBandwidth::Eht160);
            assert_eq!(config.channel, 149);
            assert_eq!(config.blacklist, vec!["02:de:ad:be:ef:01"]);
        }
        other => panic!("unexpected req: {other:?}"),
    }
    let ch_req = c.action(&screen.ui, Action::WifiChannel, 36).unwrap();
    match &ch_req {
        IpcRequest::SetWifiConfig { config } => {
            assert!(config.passphrase.is_none());
            assert_eq!(config.band, WifiBand::Ghz5);
            assert_eq!(config.channel, 36);
        }
        other => panic!("unexpected req: {other:?}"),
    }
    screen.ui.set_subpage(3);
    screen.draw(true);
}

#[test]
fn cellular_detail_shows_real_pci_ca_rssi_and_honest_dashes() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    ui.set_online(true);

    let mut snap = TelemetrySnapshot::default();
    snap.modem.connected = true;
    snap.modem.carrier = Some("中国联通".into());
    snap.modem.plmn = Some("460-01".into());
    snap.modem.cell_id = Some(148_291_073);
    snap.modem.tac = Some(24_810);
    snap.modem.ipv4 = Some("100.64.2.5".parse().unwrap());
    snap.modem.ipv6 = Some("2408::1".parse().unwrap());
    snap.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100_000),
        pci: Some(282),
        arfcn: Some(627_264),
        rsrp_dbm_x10: Some(-840),
        rsrq_db_x10: Some(-100),
        sinr_db_x10: Some(185),
        rssi_dbm_x10: Some(-560),
    });
    snap.modem.ca = vec![CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(41),
        bandwidth_khz: Some(100_000),
        ..Default::default()
    }];
    model::telemetry(ui, &snap);

    assert_eq!(ui.get_status_rat_band(), "5G+ n78");
    assert_eq!(ui.get_cell_ca_badge(), "2CC");
    assert_eq!(ui.get_cell_header(), "5G (SA) · n78 · 200MHz");
    assert_eq!(ui.get_diag_cell_title(), "5G (SA) · n78 · 2CC 200MHz");
    assert_eq!(ui.get_rsrp(), "-84.0 dBm");
    assert_eq!(ui.get_rsrq(), "-10.0 dB");
    assert_eq!(ui.get_sinr(), "18.5 dB");
    assert_eq!(ui.get_rssi(), "-56.0 dBm");
    assert_eq!(ui.get_cell_pci(), "282");
    assert_eq!(ui.get_cell_arfcn(), "627264");
    assert_eq!(ui.get_cell_id(), "148291073");
    assert_eq!(ui.get_cell_tac(), "24810");
    assert_eq!(ui.get_cell_ca_detail(), "NR 2CC · n78+n41");
    assert_eq!(ui.get_cell_operator_line(), "中国联通 · PLMN 460-01 · 本地");

    // Missing RSSI / CA must honestly display "--" and "单载波", never fabricated values
    snap.modem.ca.clear();
    snap.modem.primary.as_mut().unwrap().rssi_dbm_x10 = None;
    snap.modem.primary.as_mut().unwrap().pci = None;
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_status_rat_band(), "5G n78");
    assert_eq!(ui.get_cell_ca_badge(), "");
    assert_eq!(ui.get_cell_ca_detail(), "单载波");
    assert_eq!(ui.get_rssi(), "--");
    assert_eq!(ui.get_cell_pci(), "--");
}

#[test]
fn about_3c_nameplate_and_device_identity_15s_reveal_and_auto_mask() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));

    assert_eq!(
        c.action(ui, Action::OpenSubpage, 9),
        Some(IpcRequest::GetDeviceIdentity)
    );
    c.update(
        ui,
        Update::Reply(
            IpcRequest::GetDeviceIdentity,
            IpcResponse::DeviceIdentity {
                identity: DeviceIdentity {
                    model: "MU5250".into(),
                    product_name: "5G 移动热点".into(),
                    manufacturer: "中兴通讯股份有限公司".into(),
                    imei: Some("866012345674890".into()),
                    serial: Some("SN2026MU525099".into()),
                    iccid: Some("89860123456789080001".into()),
                    wifi_mac: Some("02:aa:bb:01:23:45".into()),
                    modem_firmware: Some("SDX75_B31".into()),
                    stock_version: Some("B31".into()),
                    os_version: "MU5250 Spring".into(),
                    rated_wh: "38.32Wh".into(),
                    rated_detail: "9800mAh · 3.91V".into(),
                    typical_capacity: "10000mAh".into(),
                },
            },
        ),
    );

    // Default state is strictly masked
    assert!(!ui.get_identity_revealed());
    assert_eq!(ui.get_id_rated_wh(), "38.32Wh");
    assert_eq!(ui.get_id_imei(), "8660****4890");
    assert_eq!(ui.get_id_iccid(), "8986****0001");
    assert_eq!(ui.get_id_wifi_mac(), "02:aa:**:**:23:45");
    assert_eq!(ui.get_id_serial(), "SN20****5099");

    // Reveal full info for 15 seconds
    assert!(c.action(ui, Action::ToggleIdentity, 1).is_none());
    assert!(ui.get_identity_revealed());
    assert_eq!(ui.get_identity_countdown(), 15);
    assert_eq!(ui.get_id_imei(), "866012345674890");
    assert_eq!(ui.get_id_wifi_mac(), "02:aa:bb:01:23:45");

    // Leaving page immediately re-masks
    assert!(c.action(ui, Action::Back, 11).is_none());
    assert!(!ui.get_identity_revealed());
    assert_eq!(ui.get_id_imei(), "8660****4890");
    assert_eq!(ui.get_id_wifi_mac(), "02:aa:**:**:23:45");

    // Reveal again, verify 15s timeout automatically re-masks via Controller::tick
    c.action(ui, Action::ToggleIdentity, 1);
    assert!(ui.get_identity_revealed());
    assert_eq!(ui.get_id_imei(), "866012345674890");
    c.tick(ui, Instant::now() + Duration::from_secs(16));
    assert!(!ui.get_identity_revealed());
    assert_eq!(ui.get_identity_countdown(), 0);
    assert_eq!(ui.get_id_imei(), "8660****4890");
}

#[test]
fn quick_screen_tiles_only_navigate_to_subpages_without_direct_toggles() {
    // Static guard: Main Screen 1 (if root.tab == 1) must not contain one-tap redial or direct toggles.
    let slint_src = include_str!("../ui/main.slint");
    let tab1_start = slint_src
        .find("if root.tab == 1:")
        .expect("missing tab 1 block in main.slint");
    let tab2_start = slint_src[tab1_start..]
        .find("if root.tab == 2:")
        .expect("missing tab 2 block in main.slint");
    let tab1_block = &slint_src[tab1_start..tab1_start + tab2_start];
    for forbidden in [
        "一键重拨",
        "Action.redial",
        "Action.wifi",
        "Action.roaming",
        "Action.bands",
        "Action.high-speed-rail",
        "Action.charge",
        "Action.apn",
        "Action.proxy",
    ] {
        assert!(
            !tab1_block.contains(forbidden),
            "forbidden direct action or button {forbidden:?} found in tab 1"
        );
    }

    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    screen.ui.set_stock_mode(false);
    screen.ui.set_has_proxy(false);
    screen.page(1);

    let requests = Rc::new(RefCell::new(vec![]));
    let actions = requests.clone();
    screen
        .ui
        .on_action(move |a, n| actions.borrow_mut().push((a, n)));

    // 2x3 grid tiles (Flickable y=74; rows at y=74..154, 164..244, 254..334)
    // plus bottom GlassCard NavRows (y=344..392, 392..440)
    let targets = [
        ("Wi-Fi 热点", (83, 114), 5),
        ("稳网诊断", (237, 114), 6),
        ("APN 与漫游", (83, 204), 6),
        ("蜂窝详情", (237, 204), 7),
        ("供电与电池", (83, 294), 2),
        ("流量账本", (237, 294), 4),
        ("已连设备与黑名单", (160, 368), 3),
        ("短信收件箱", (160, 416), 8),
    ];

    for (name, (x, y), expected_subpage) in targets {
        requests.borrow_mut().clear();
        assert_eq!(screen.ui.get_tab(), 1);
        assert_eq!(screen.ui.get_subpage(), 0);
        tap_at(&mut screen, x, y);
        assert_eq!(
            screen.ui.get_subpage(),
            expected_subpage,
            "tile {name} at ({x}, {y}) should open subpage {expected_subpage}"
        );
        assert!(
            !screen.ui.get_apn_picker(),
            "tile {name} must not directly open apn_picker on tab 1"
        );
        assert_eq!(
            *requests.borrow(),
            vec![(Action::OpenSubpage, expected_subpage)],
            "tile {name} must only emit Action::OpenSubpage({expected_subpage})"
        );
        // Return to Tab 1
        screen.ui.invoke_go_back();
        screen.draw(false);
        assert_eq!(screen.ui.get_subpage(), 0);
    }

    // Verify subpage 6 (稳网诊断) APN picker and Data Roaming toggle work cleanly
    requests.borrow_mut().clear();
    tap_at(&mut screen, 83, 204); // APN 与漫游 -> subpage 6
    assert_eq!(screen.ui.get_subpage(), 6);
    // Scroll down to bottom of Flickable (viewport_height=626, height=432, max scroll=194)
    drag(&mut screen, (160, 420), (160, 160), 10);
    // After scrolling down 194px, APN & Roaming SubCard (y=470..562 in viewport) sits at screen y=48+470-194=324..416
    // Row 1 (运营商与拨号 APN): screen y=324..370
    tap_at(&mut screen, 160, 346);
    assert!(
        screen.ui.get_apn_picker(),
        "APN row in subpage 6 should open APN picker"
    );
    screen.ui.set_apn_picker(false);
    screen.draw(false);
    // Row 2 (数据漫游开关 ToggleSwitch at x=14+228..276, screen y=370..416)
    requests.borrow_mut().clear();
    let roaming_before = screen.ui.get_roaming_enabled();
    tap_at(&mut screen, 264, 393);
    assert_eq!(
        *requests.borrow(),
        vec![(Action::Roaming, i32::from(!roaming_before))],
        "roaming toggle in subpage 6 should emit Action::Roaming"
    );
    screen.ui.invoke_go_back();
    screen.draw(false);

    // Monitor mode shifts tiles down by 56px and renders read-only WAN card at top without direct actions
    screen.ui.set_stock_mode(true);
    screen.page(1);
    screen.draw(true);
    requests.borrow_mut().clear();
    tap_at(&mut screen, 160, 98); // WAN IP card (y=74..122)
    assert!(requests.borrow().is_empty());
    assert_eq!(screen.ui.get_subpage(), 0);
    tap_at(&mut screen, 83, 170); // Wi-Fi 热点 shifted down 56px (y=130..210)
    assert_eq!(screen.ui.get_subpage(), 5);
    assert_eq!(*requests.borrow(), vec![(Action::OpenSubpage, 5)]);
    screen.ui.invoke_go_back();
    screen.draw(false);

    // Proxy mode adds read-only 代理分流 row without triggering Action::Proxy on tap
    screen.ui.set_stock_mode(false);
    screen.ui.set_has_proxy(true);
    screen.page(1);
    screen.draw(true);
    drag(&mut screen, (160, 400), (160, 300), 6);
    requests.borrow_mut().clear();
    tap_at(&mut screen, 160, 418);
    assert!(
        requests
            .borrow()
            .iter()
            .all(|(a, _)| !matches!(a, Action::Proxy | Action::Redial)),
        "proxy row on tab 1 must not trigger direct Action::Proxy"
    );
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
                        msisdn: None,
                    },
                    SimSlotInfo {
                        slot: SimSlot::Slot2,
                        kind: SimKind::Unknown,
                        active: false,
                        iccid: None,
                        eid: None,
                        msisdn: None,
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

    snap.proxy.engine = Some(ProxyEngine::Mihomo);
    snap.proxy.running = true;
    snap.proxy.mode = Some(ProxyMode::Rule);
    c.update(
        ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap),
        }),
    );
    assert!(ui.get_has_proxy());
    assert_eq!(ui.get_proxy_info(), "规则");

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
                    msisdn: None,
                },
                SimSlotInfo {
                    slot: SimSlot::Slot2,
                    kind: SimKind::EmbeddedEuicc,
                    active: true,
                    iccid: None,
                    eid: Some("89049032001001234567890123456789".into()),
                    msisdn: None,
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
    snap.system.boot_mode = RunningMode::Custom;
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
    assert_eq!(req, IpcRequest::SelectApnProfile { id: None });
    c.update(ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(ui.get_apn_label(), "自动");
    assert_eq!(ui.get_apn_selected(), 0);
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

    // Tapping the first SMS card on Subpage 8 opens the full reader overlay (y: 104..174)
    screen.ui.set_subpage(8);
    screen.draw(true);
    tap_at(&mut screen, 160, 140);
    assert_eq!(screen.ui.get_sms_open(), 0);
    tap_at(&mut screen, 160, 404);
    assert_eq!(screen.ui.get_sms_open(), -1);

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
fn sms_read_marks_persisted_silently_and_new_sms_restores_dot() {
    let mut screen = Screen::new().unwrap();
    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));
    let slot = SimSlot::Slot1;

    let initial_msgs = vec![
        SmsMessage {
            id: 1,
            slot,
            direction: SmsDirection::Incoming,
            number: "10010".into(),
            text: "已读历史短信".into(),
            timestamp_ms: Some(1_766_400_000_000),
            read: true,
        },
        SmsMessage {
            id: 2,
            slot,
            direction: SmsDirection::Incoming,
            number: "10086".into(),
            text: "未读验证码 123456".into(),
            timestamp_ms: Some(1_766_420_000_000),
            read: false,
        },
    ];
    c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: initial_msgs.clone(),
            },
        ),
    );
    assert!(screen.ui.get_has_unread_sms());

    // Entering subpage 8 immediately clears unread dot and sends MarkSmsRead without toast
    screen.ui.set_subpage(8);
    let mark_req = c.action(&screen.ui, Action::OpenSubpage, 8);
    assert_eq!(
        mark_req,
        Some(IpcRequest::MarkSmsRead {
            slot,
            ids: vec![2],
        })
    );
    assert!(!screen.ui.get_has_unread_sms());
    assert!(screen.ui.get_toast().is_empty());

    // A stale ListSms reply with id=2 still read:false must NOT re-light the unread dot
    let follow = c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: initial_msgs,
            },
        ),
    );
    assert!(follow.is_empty());
    assert!(!screen.ui.get_has_unread_sms());

    // Reply(MarkSmsRead, Ok) must be completely silent (no "操作完成" toast)
    c.update(
        &screen.ui,
        Update::Reply(mark_req.unwrap(), IpcResponse::Ok),
    );
    assert!(screen.ui.get_toast().is_empty());
    assert!(c.toast_expiry.is_none());

    // Leave subpage 8, then receive two new unread SMS -> green dot lights up again
    screen.ui.set_subpage(0);
    assert!(c.action(&screen.ui, Action::Back, 8).is_none());
    for (id, ts) in [(3u32, 1_766_430_000_000u64), (4u32, 1_766_440_000_000u64)] {
        c.update(
            &screen.ui,
            Update::Event(IpcEvent::SmsReceived {
                message: SmsMessage {
                    id,
                    slot,
                    direction: SmsDirection::Incoming,
                    number: "95555".into(),
                    text: format!("新入账通知 #{id}"),
                    timestamp_ms: Some(ts),
                    read: false,
                },
            }),
        );
    }
    assert!(screen.ui.get_has_unread_sms());

    // Tap first SMS card on subpage 8 -> opens reader and emits Action::ReadSms(0)
    screen.ui.set_subpage(8);
    screen.draw(true);
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 160, 140);
    assert_eq!(screen.ui.get_sms_open(), 0);
    assert_eq!(*emitted.borrow(), vec![(Action::ReadSms, 0)]);

    // Handling Action::ReadSms(0) marks id=4 read; id=3 is still unread
    let req4 = c.action(&screen.ui, Action::ReadSms, 0);
    assert_eq!(
        req4,
        Some(IpcRequest::MarkSmsRead {
            slot,
            ids: vec![4],
        })
    );
    assert!(screen.ui.get_has_unread_sms());
    assert!(screen.ui.get_toast().is_empty());
    c.update(&screen.ui, Update::Reply(req4.unwrap(), IpcResponse::Ok));
    assert!(screen.ui.get_toast().is_empty());

    // Handling Action::ReadSms(1) marks id=3 read -> last unread cleared, dot disappears silently
    let req3 = c.action(&screen.ui, Action::ReadSms, 1);
    assert_eq!(
        req3,
        Some(IpcRequest::MarkSmsRead {
            slot,
            ids: vec![3],
        })
    );
    assert!(!screen.ui.get_has_unread_sms());
    assert!(screen.ui.get_toast().is_empty());
    c.update(&screen.ui, Update::Reply(req3.unwrap(), IpcResponse::Ok));
    assert!(screen.ui.get_toast().is_empty());

    // Re-reading an already-read message does not send another request
    assert!(c.action(&screen.ui, Action::ReadSms, 0).is_none());

    // A ListSms reply arriving while staying on subpage 8 with a brand-new unread msg #5 marks it read
    let auto_mark = c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: vec![SmsMessage {
                    id: 5,
                    slot,
                    direction: SmsDirection::Incoming,
                    number: "10000".into(),
                    text: "新到达的短信".into(),
                    timestamp_ms: Some(1_766_450_000_000),
                    read: false,
                }],
            },
        ),
    );
    assert_eq!(
        auto_mark,
        vec![IpcRequest::MarkSmsRead {
            slot,
            ids: vec![5],
        }]
    );
    assert!(!screen.ui.get_has_unread_sms());
}

#[test]
fn sms_read_event_clears_unread_dot_silently_and_respects_slot() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    let slot = SimSlot::Slot1;

    let msg10 = SmsMessage {
        id: 10,
        slot,
        direction: SmsDirection::Incoming,
        number: "10086".into(),
        text: "验证码 654321".into(),
        timestamp_ms: Some(1_766_460_000_000),
        read: false,
    };
    c.update(
        ui,
        Update::Event(IpcEvent::SmsReceived {
            message: msg10.clone(),
        }),
    );
    assert!(ui.get_has_unread_sms());
    assert!(ui.get_toast().is_empty());
    assert!(c.toast_expiry.is_none());

    // SmsRead for another slot must not clear current slot's unread state
    c.update(
        ui,
        Update::Event(IpcEvent::SmsRead {
            slot: SimSlot::Slot2,
            ids: vec![10],
        }),
    );
    assert!(ui.get_has_unread_sms());
    c.update(
        ui,
        Update::Event(IpcEvent::SmsRead {
            slot: SimSlot::Slot2,
            ids: vec![],
        }),
    );
    assert!(ui.get_has_unread_sms());
    assert!(ui.get_toast().is_empty());
    assert!(c.toast_expiry.is_none());

    // SmsRead with matching id clears unread dot silently
    c.update(
        ui,
        Update::Event(IpcEvent::SmsRead {
            slot,
            ids: vec![10],
        }),
    );
    assert!(!ui.get_has_unread_sms());
    assert!(ui.get_toast().is_empty());
    assert!(c.toast_expiry.is_none());

    // Stale ListSms reply with id=10 still read:false must stay read
    c.update(
        ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: vec![msg10],
            },
        ),
    );
    assert!(!ui.get_has_unread_sms());

    // Receive two unread messages; partial SmsRead leaves dot lit, empty ids clears all
    let msg11 = SmsMessage {
        id: 11,
        slot,
        direction: SmsDirection::Incoming,
        number: "95555".into(),
        text: "交易提醒 #11".into(),
        timestamp_ms: Some(1_766_470_000_000),
        read: false,
    };
    let msg12 = SmsMessage {
        id: 12,
        slot,
        direction: SmsDirection::Incoming,
        number: "95555".into(),
        text: "交易提醒 #12".into(),
        timestamp_ms: Some(1_766_480_000_000),
        read: false,
    };
    for message in [msg11.clone(), msg12.clone()] {
        c.update(ui, Update::Event(IpcEvent::SmsReceived { message }));
    }
    assert!(ui.get_has_unread_sms());

    c.update(
        ui,
        Update::Event(IpcEvent::SmsRead {
            slot,
            ids: vec![11],
        }),
    );
    assert!(ui.get_has_unread_sms());
    assert!(ui.get_toast().is_empty());

    c.update(
        ui,
        Update::Event(IpcEvent::SmsRead { slot, ids: vec![] }),
    );
    assert!(!ui.get_has_unread_sms());
    assert!(ui.get_toast().is_empty());
    assert!(c.toast_expiry.is_none());

    // Stale ListSms reply must not re-light unread dot for messages cleared by ids: vec![]
    c.update(
        ui,
        Update::Reply(
            IpcRequest::ListSms { slot },
            IpcResponse::SmsList {
                messages: vec![msg11, msg12],
            },
        ),
    );
    assert!(!ui.get_has_unread_sms());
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
                    msisdn: None,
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
                msisdn: None,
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
    let mut expected_wake: Vec<IpcRequest> = ipc_client::initial_requests(slot).into();
    expected_wake.push(IpcRequest::GetTrafficHistory);
    assert_eq!(c.sleep(ui, false), expected_wake);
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
    use IpcRequest::*;
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    let mut c = Controller::default();
    c.update(ui, Update::Connected(true));
    for (action, index, request) in [
        (Action::Redial, 0, Redial),
        (
            Action::Network,
            0,
            SetNetworkMode {
                mode: NetworkMode::Auto,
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
        (
            Action::HighSpeedRail,
            0,
            SetHighSpeedRail {
                mode: HighSpeedRailMode::Off,
            },
        ),
        (
            Action::HighSpeedRail,
            1,
            SetHighSpeedRail {
                mode: HighSpeedRailMode::Auto,
            },
        ),
        (
            Action::HighSpeedRail,
            2,
            SetHighSpeedRail {
                mode: HighSpeedRailMode::On,
            },
        ),
        (Action::Roaming, 1, SetDataRoaming { enabled: true }),
        (Action::Apn, 0, SelectApnProfile { id: None }),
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
        (Action::RefreshTraffic, 0, GetTrafficHistory),
        (Action::Stock, 0, SwitchToStock),
        (Action::Reboot, 0, Reboot),
        (Action::Poweroff, 0, Shutdown),
    ] {
        assert_eq!(c.action(ui, action, index), Some(request));
    }
}

fn scroll_subpage2_to_bottom(screen: &mut Screen) {
    screen.ui.set_screen(0);
    screen.ui.set_subpage(2);
    screen.draw(true);
    for _ in 0..3 {
        drag(screen, (160, 420), (160, 120), 10);
    }
    screen.draw(true);
}

#[test]
fn typec_power_role_status_visibility_and_swap_action() {
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    // Detached + None: no swap button visible; tapping button coordinates emits nothing
    let mut snap = TelemetrySnapshot::default();
    snap.battery.typec_attached = false;
    snap.battery.typec_power_role = TypecPowerRole::None;
    model::telemetry(&screen.ui, &snap);
    assert!(!screen.ui.get_typec_attached());
    assert_eq!(screen.ui.get_typec_role(), 0);

    scroll_subpage2_to_bottom(&mut screen);
    emitted.borrow_mut().clear();
    // At max scroll (514px), Card 6 (y=518..608) sits at screen y=48+4..94 (52..142),
    // swap button (x=14+164..278=178..292, y=52+17..55=69..107)
    tap_at(&mut screen, 235, 88);
    assert!(
        emitted.borrow().is_empty(),
        "swap button must be hidden when Type-C is detached and not Source"
    );

    // Sink attached: tapping capsule emits Action::SwapTypecRole(1) -> to_source: true
    snap.battery.typec_attached = true;
    snap.battery.typec_power_role = TypecPowerRole::Sink;
    model::telemetry(&screen.ui, &snap);
    assert!(screen.ui.get_typec_attached());
    assert_eq!(screen.ui.get_typec_role(), 1);
    screen.draw(true);

    emitted.borrow_mut().clear();
    tap_at(&mut screen, 235, 88);
    assert_eq!(*emitted.borrow(), vec![(Action::SwapTypecRole, 1)]);
    let req = c.action(&screen.ui, Action::SwapTypecRole, 1).unwrap();
    assert_eq!(req, IpcRequest::SwapTypecPowerRole { to_source: true });
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert_eq!(screen.ui.get_typec_role(), 2);

    // Source (even if typec_attached is false): button remains visible and swaps back to Sink (0)
    snap.battery.typec_attached = false;
    snap.battery.typec_power_role = TypecPowerRole::Source;
    model::telemetry(&screen.ui, &snap);
    assert_eq!(screen.ui.get_typec_role(), 2);
    screen.draw(true);

    emitted.borrow_mut().clear();
    tap_at(&mut screen, 235, 88);
    assert_eq!(*emitted.borrow(), vec![(Action::SwapTypecRole, 0)]);
    let req = c.action(&screen.ui, Action::SwapTypecRole, 0).unwrap();
    assert_eq!(req, IpcRequest::SwapTypecPowerRole { to_source: false });
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert_eq!(screen.ui.get_typec_role(), 1);

    // Unknown attached role maps to 3
    snap.battery.typec_attached = true;
    snap.battery.typec_power_role = TypecPowerRole::Unknown;
    model::telemetry(&screen.ui, &snap);
    assert_eq!(screen.ui.get_typec_role(), 3);
}

#[test]
fn powerbank_enable_requires_confirmation_and_disable_sends_immediately() {
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let mut snap = TelemetrySnapshot::default();
    snap.battery.powerbank_enabled = false;
    model::telemetry(&screen.ui, &snap);
    assert!(!screen.ui.get_powerbank_enabled());
    assert!(!screen.ui.get_powerbank_confirm());

    scroll_subpage2_to_bottom(&mut screen);
    emitted.borrow_mut().clear();

    // At max scroll (514px), Card 7 (y=618..700) sits at screen y=48+104..186 (152..234),
    // ToggleSwitch sits at x=14+228..276 (242..290), y=152+12..40 (164..192)
    tap_at(&mut screen, 266, 178);
    assert!(
        screen.ui.get_powerbank_confirm(),
        "enabling powerbank mode must open confirmation modal"
    );
    assert!(
        emitted.borrow().is_empty(),
        "opening powerbank modal must not immediately send IPC action"
    );

    // Edge-swipe back (start x=20 < 36, inside modal card) must be blocked while modal is open
    drag(&mut screen, (20, 240), (120, 240), 6);
    assert_eq!(screen.ui.get_subpage(), 2);
    assert!(screen.ui.get_powerbank_confirm());

    // Tapping "取消" (x=14+14..141=28..155, y=148+118..164=266..312) cancels without action
    tap_at(&mut screen, 90, 290);
    assert!(!screen.ui.get_powerbank_confirm());
    assert!(emitted.borrow().is_empty());

    // Re-open modal and tap "确认开启" (x=14+151..278=165..292, y=266..312)
    tap_at(&mut screen, 266, 178);
    assert!(screen.ui.get_powerbank_confirm());
    tap_at(&mut screen, 228, 290);
    assert!(!screen.ui.get_powerbank_confirm());
    assert_eq!(*emitted.borrow(), vec![(Action::Powerbank, 1)]);

    let req = c.action(&screen.ui, Action::Powerbank, 1).unwrap();
    assert_eq!(req, IpcRequest::SetPowerbankEnabled { enabled: true });
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert!(screen.ui.get_powerbank_enabled());

    // When already enabled, tapping ToggleSwitch sends disable immediately without confirmation modal
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 266, 178);
    assert!(!screen.ui.get_powerbank_confirm());
    assert_eq!(*emitted.borrow(), vec![(Action::Powerbank, 0)]);
    let req = c.action(&screen.ui, Action::Powerbank, 0).unwrap();
    assert_eq!(req, IpcRequest::SetPowerbankEnabled { enabled: false });
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert!(!screen.ui.get_powerbank_enabled());

    // Disconnect dismisses open modal
    screen.ui.set_powerbank_confirm(true);
    c.update(&screen.ui, Update::Connected(false));
    assert!(!screen.ui.get_powerbank_confirm());
}

#[test]
fn usb_mode_subpage_navigation_status_and_all_four_modes() {
    let mut screen = Screen::new().unwrap();
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let mut snap = TelemetrySnapshot::default();
    snap.battery.usb_attached = true;
    snap.battery.usb_mode = Some(UsbMode::Debug);
    model::telemetry(&screen.ui, &snap);
    assert!(screen.ui.get_usb_attached());
    assert_eq!(screen.ui.get_usb_mode(), 3);

    // Tap Card 8 (USB 模式与调试) on scrolled subpage 2:
    // At max scroll (514px), Card 8 (y=710..782) sits at screen y=48+196..268 (244..316)
    scroll_subpage2_to_bottom(&mut screen);
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 160, 280);
    assert_eq!(screen.ui.get_subpage(), 12);
    assert_eq!(screen.ui.get_subpage_prev(), 2);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 12)]);

    // Tap all 4 mode option cards (y=120..178, 190..248, 260..318, 330..388)
    let cases = [
        (149, 0, UsbMode::Auto),
        (219, 1, UsbMode::Rndis),
        (289, 2, UsbMode::Charging),
        (359, 3, UsbMode::Debug),
    ];
    for (tap_y, expected_idx, expected_mode) in cases {
        emitted.borrow_mut().clear();
        tap_at(&mut screen, 160, tap_y);
        assert_eq!(*emitted.borrow(), vec![(Action::UsbMode, expected_idx)]);
        let req = c.action(&screen.ui, Action::UsbMode, expected_idx).unwrap();
        assert_eq!(req, IpcRequest::SetUsbMode { mode: expected_mode });
        let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
        assert_eq!(follow, vec![IpcRequest::GetStatus]);
        assert_eq!(screen.ui.get_usb_mode(), expected_idx);
    }

    // "< 返回" returns to subpage 2
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 36, 24);
    assert_eq!(screen.ui.get_subpage(), 2);
    assert_eq!(*emitted.borrow(), vec![(Action::Back, 12)]);

    // Left-edge swipe back with subpage_prev == -1 also defaults back to subpage 2
    screen.ui.set_subpage(12);
    screen.ui.set_subpage_prev(-1);
    screen.draw(true);
    emitted.borrow_mut().clear();
    drag(&mut screen, (14, 240), (110, 244), 6);
    assert_eq!(screen.ui.get_subpage(), 2);
    assert_eq!(*emitted.borrow(), vec![(Action::Back, 12)]);

    // Detached & none usb_mode maps cleanly to -1
    snap.battery.usb_attached = false;
    snap.battery.usb_mode = None;
    model::telemetry(&screen.ui, &snap);
    assert!(!screen.ui.get_usb_attached());
    assert_eq!(screen.ui.get_usb_mode(), -1);
}

#[test]
fn hardware_resources_telemetry_formatting_and_honest_fallbacks() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;

    let mut snap = TelemetrySnapshot::default();
    snap.battery.cycle_count = Some(10);
    snap.system.cpu_usage_percent = Some(24);
    snap.system.cpu_freq_khz = Some(1_651_200);
    snap.system.cpu_governor = Some("schedutil".into());
    snap.system.memory_total_bytes = Some(1_717_986_918); // ~1.6 GiB
    snap.system.memory_available_bytes = Some(1_458_986_918); // ~247 MiB used (15%)
    snap.system.data_total_bytes = Some(1_932_735_283); // ~1.8 GiB
    snap.system.data_used_bytes = Some(105_906_176); // ~101 MiB used (5%)
    snap.thermal.cpu_mc = Some(42_000);
    model::telemetry(ui, &snap);

    assert!(!ui.get_thermal_throttled());
    assert_eq!(ui.get_cpu_freq_text(), "1.65 GHz");
    assert_eq!(ui.get_cpu_usage_pct(), 24);
    assert_eq!(ui.get_cpu_usage_text(), "24%");
    assert_eq!(ui.get_cpu_gov(), "schedutil");
    assert_eq!(ui.get_mem_usage_pct(), 15);
    assert_eq!(ui.get_mem_usage_text(), "247M / 1.6G (15%)");
    assert_eq!(ui.get_data_usage_text(), "101M / 1.8G (5%)");
    assert_eq!(ui.get_cycle_text(), "10 次");

    // Sub-GHz CPU frequency renders in MHz; high thermal sets throttled flag
    snap.system.cpu_freq_khz = Some(844_800);
    snap.thermal.cpu_mc = Some(68_000);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cpu_freq_text(), "845 MHz");
    assert!(ui.get_thermal_throttled());

    // Missing hardware readings honestly render as "--" and 0%
    model::telemetry(ui, &TelemetrySnapshot::default());
    assert_eq!(ui.get_cpu_freq_text(), "--");
    assert_eq!(ui.get_cpu_usage_pct(), 0);
    assert_eq!(ui.get_cpu_usage_text(), "--");
    assert_eq!(ui.get_cpu_gov(), "--");
    assert_eq!(ui.get_mem_usage_pct(), 0);
    assert_eq!(ui.get_mem_usage_text(), "--");
    assert_eq!(ui.get_data_usage_text(), "--");
    assert_eq!(ui.get_cycle_text(), "--");
}

#[test]
fn battery_charging_deadband_prevents_flicker_in_bypass_steady_state() {
    let screen = Screen::new().unwrap();
    let ui = &screen.ui;

    // Limited policy: PMIC ADC jitter in ±50 mA must stay rock-steady without toggling '+' or labels
    for (current_ma, power_mw) in [
        (-50, -195),
        (-18, -70),
        (-2, -8),
        (0, 0),
        (8, 32),
        (15, 60),
        (45, 180),
        (50, 210),
    ] {
        let mut snap = TelemetrySnapshot::default();
        snap.battery.level_percent = Some(96);
        snap.battery.policy = Some(ChargePolicy::Limited);
        snap.battery.current_ma = Some(current_ma);
        snap.battery.power_mw = Some(power_mw);
        model::telemetry(ui, &snap);

        assert!(
            !ui.get_battery_charging(),
            "deadband current {current_ma} mA should not mark charging"
        );
        assert_eq!(ui.get_battery_pill(), "96");
        assert_eq!(ui.get_charging(), "80%旁路");
        assert_eq!(ui.get_power_status_detail(), "80%旁路 · 停充中");
    }

    // Limited policy: real charging (+800 mA)
    let mut snap = TelemetrySnapshot::default();
    snap.battery.level_percent = Some(82);
    snap.battery.policy = Some(ChargePolicy::Limited);
    snap.battery.current_ma = Some(800);
    snap.battery.power_mw = Some(3200);
    model::telemetry(ui, &snap);
    assert!(ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "+82");
    assert_eq!(ui.get_charging(), "充电中");
    assert_eq!(ui.get_power_status_detail(), "80%旁路 · 充电中");

    // Limited policy: unplugged discharging (-500 mA)
    snap.battery.current_ma = Some(-500);
    snap.battery.power_mw = Some(-1950);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "82");
    assert_eq!(ui.get_charging(), "电池供电");
    assert_eq!(ui.get_power_status_detail(), "80%旁路 · 电池供电");

    // Bypass policy: steady state, unplugged discharging, and protective charging
    snap.battery.policy = Some(ChargePolicy::Bypass);
    for (current_ma, power_mw) in [(-10, -40), (0, 0), (15, 60)] {
        snap.battery.current_ma = Some(current_ma);
        snap.battery.power_mw = Some(power_mw);
        model::telemetry(ui, &snap);
        assert!(!ui.get_battery_charging());
        assert_eq!(ui.get_battery_pill(), "82");
        assert_eq!(ui.get_charging(), "0mA直供");
        assert_eq!(ui.get_power_status_detail(), "0mA直供 · 停充中");
    }

    snap.battery.current_ma = Some(-500);
    snap.battery.power_mw = Some(-1950);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "82");
    assert_eq!(ui.get_charging(), "电池供电");
    assert_eq!(ui.get_power_status_detail(), "0mA直供 · 电池供电");

    snap.battery.level_percent = Some(15);
    snap.battery.current_ma = Some(300);
    snap.battery.power_mw = Some(1200);
    model::telemetry(ui, &snap);
    assert!(ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "+15");
    assert_eq!(ui.get_charging(), "0mA直供");
    assert_eq!(ui.get_power_status_detail(), "0mA直供 · 保护充电");

    // Normal policy: charging, discharging, full in deadband, standby in deadband
    snap.battery.policy = Some(ChargePolicy::Normal);
    snap.battery.level_percent = Some(60);
    snap.battery.current_ma = Some(800);
    snap.battery.power_mw = Some(3200);
    model::telemetry(ui, &snap);
    assert!(ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "+60");
    assert_eq!(ui.get_charging(), "充电中");
    assert_eq!(ui.get_power_status_detail(), "正常满充 · 充电中");

    snap.battery.current_ma = Some(-500);
    snap.battery.power_mw = Some(-1950);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "60");
    assert_eq!(ui.get_charging(), "电池供电");
    assert_eq!(ui.get_power_status_detail(), "正常满充 · 电池供电");

    snap.battery.level_percent = Some(100);
    snap.battery.current_ma = Some(10);
    snap.battery.power_mw = Some(40);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "100");
    assert_eq!(ui.get_charging(), "已充满");
    assert_eq!(ui.get_power_status_detail(), "正常满充 · 已充满");

    snap.battery.level_percent = Some(90);
    snap.battery.current_ma = Some(10);
    snap.battery.power_mw = Some(40);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "90");
    assert_eq!(ui.get_charging(), "待机");
    assert_eq!(ui.get_power_status_detail(), "正常满充 · 待机");

    // Fallback to ±200 mW power deadband when current_ma is missing
    snap.battery.policy = Some(ChargePolicy::Limited);
    snap.battery.level_percent = Some(96);
    snap.battery.current_ma = None;
    for power_mw in [-200, -1, 0, 1, 200] {
        snap.battery.power_mw = Some(power_mw);
        model::telemetry(ui, &snap);
        assert!(!ui.get_battery_charging());
        assert_eq!(ui.get_battery_pill(), "96");
        assert_eq!(ui.get_charging(), "80%旁路");
        assert_eq!(ui.get_power_status_detail(), "80%旁路 · 停充中");
    }

    snap.battery.power_mw = Some(201);
    model::telemetry(ui, &snap);
    assert!(ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "+96");
    assert_eq!(ui.get_charging(), "充电中");
    assert_eq!(ui.get_power_status_detail(), "80%旁路 · 充电中");

    snap.battery.power_mw = Some(-201);
    model::telemetry(ui, &snap);
    assert!(!ui.get_battery_charging());
    assert_eq!(ui.get_battery_pill(), "96");
    assert_eq!(ui.get_charging(), "电池供电");
    assert_eq!(ui.get_power_status_detail(), "80%旁路 · 电池供电");
}

#[test]
fn cellular_qos_and_ambr_formatting_across_5g_lte_partial_and_missing() {
    assert_eq!(model::format_ambr_single(512), "512K");
    assert_eq!(model::format_ambr_single(999), "999K");
    assert_eq!(model::format_ambr_single(1_000), "1M");
    assert_eq!(model::format_ambr_single(12_500), "12.5M");
    assert_eq!(model::format_ambr_single(100_000), "100M");
    assert_eq!(model::format_ambr_single(500_000), "500M");
    assert_eq!(model::format_ambr_single(1_000_000), "1000M");
    assert_eq!(model::format_ambr_single(10_000_000), "10G");
    assert_eq!(model::format_ambr_single(12_500_000), "12.5G");

    assert_eq!(
        model::format_ambr(Some(500_000), Some(100_000)),
        "下 500M / 上 100M"
    );
    assert_eq!(
        model::format_ambr(Some(1_000_000), Some(12_500)),
        "下 1000M / 上 12.5M"
    );
    assert_eq!(
        model::format_ambr(Some(10_000_000), Some(512)),
        "下 10G / 上 512K"
    );
    assert_eq!(model::format_ambr(Some(500_000), None), "下 500M");
    assert_eq!(model::format_ambr(None, Some(100_000)), "上 100M");
    assert_eq!(model::format_ambr(None, None), "--");

    let screen = Screen::new().unwrap();
    let ui = &screen.ui;
    ui.set_online(true);

    // Sample preview carries realistic 5QI & AMBR values
    model::sample(ui);
    assert_eq!(ui.get_cell_ambr(), "下 500M / 上 100M");
    assert_eq!(ui.get_cell_qos_key(), "5QI");
    assert_eq!(ui.get_cell_qos_val(), "8");
    assert_eq!(ui.get_diag_meta_line(), "PCI 282 · 中国联通 · 5QI 8");
    assert_eq!(ui.get_diag_qos_line(), "签约 下 500M / 上 100M · v4/v6");

    // 5G NR SA with 5QI 8 & dual-stack AMBR
    let mut snap = TelemetrySnapshot::default();
    snap.modem.connected = true;
    snap.modem.carrier = Some("中国联通".into());
    snap.modem.ipv4 = Some("100.64.2.5".parse().unwrap());
    snap.modem.ipv6 = Some("2408::1".parse().unwrap());
    snap.modem.qos_5qi = Some(8);
    snap.modem.ambr_dl_kbps = Some(500_000);
    snap.modem.ambr_ul_kbps = Some(100_000);
    snap.modem.primary = Some(CellTelemetry {
        rat: Some(Rat::NrSa),
        band: Some(78),
        bandwidth_khz: Some(100_000),
        pci: Some(713),
        ..Default::default()
    });
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "下 500M / 上 100M");
    assert_eq!(ui.get_cell_qos_key(), "5QI");
    assert_eq!(ui.get_cell_qos_val(), "8");
    assert_eq!(ui.get_diag_meta_line(), "PCI 713 · 中国联通 · 5QI 8");
    assert_eq!(ui.get_diag_qos_line(), "签约 下 500M / 上 100M · v4/v6");

    // Gigabit / 10G / K / fractional M formatting in live telemetry
    snap.modem.ambr_dl_kbps = Some(1_000_000);
    snap.modem.ambr_ul_kbps = Some(12_500);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "下 1000M / 上 12.5M");
    assert_eq!(ui.get_diag_qos_line(), "签约 下 1000M / 上 12.5M · v4/v6");

    snap.modem.ambr_dl_kbps = Some(10_000_000);
    snap.modem.ambr_ul_kbps = Some(512);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "下 10G / 上 512K");

    // 5G NR NSA uses 5QI key
    snap.modem.primary.as_mut().unwrap().rat = Some(Rat::NrNsa);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_qos_key(), "5QI");

    // LTE uses QCI key and tag
    snap.modem.primary.as_mut().unwrap().rat = Some(Rat::Lte);
    snap.modem.qos_5qi = Some(9);
    snap.modem.ipv6 = None;
    snap.modem.ambr_dl_kbps = Some(150_000);
    snap.modem.ambr_ul_kbps = Some(50_000);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_qos_key(), "QCI");
    assert_eq!(ui.get_cell_qos_val(), "9");
    assert_eq!(ui.get_cell_ambr(), "下 150M / 上 50M");
    assert_eq!(ui.get_diag_meta_line(), "PCI 713 · 中国联通 · QCI 9");
    assert_eq!(ui.get_diag_qos_line(), "签约 下 150M / 上 50M · v4");

    // One-sided AMBR (DL only / UL only)
    snap.modem.ambr_dl_kbps = Some(500_000);
    snap.modem.ambr_ul_kbps = None;
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "下 500M");
    assert_eq!(ui.get_diag_qos_line(), "签约 下 500M · v4");

    snap.modem.ambr_dl_kbps = None;
    snap.modem.ambr_ul_kbps = Some(100_000);
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "上 100M");
    assert_eq!(ui.get_diag_qos_line(), "签约 上 100M · v4");

    // AMBR present but qos_5qi missing
    snap.modem.qos_5qi = None;
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_qos_val(), "--");
    assert_eq!(ui.get_diag_meta_line(), "PCI 713 · 中国联通");

    // Both AMBR missing -> honest "--" and fallback hint
    snap.modem.ambr_dl_kbps = None;
    snap.modem.ambr_ul_kbps = None;
    model::telemetry(ui, &snap);
    assert_eq!(ui.get_cell_ambr(), "--");
    assert_eq!(ui.get_diag_qos_line(), "点击查看蜂窝与载波详情");
    assert_eq!(ui.get_diag_meta_line(), "PCI 713 · 中国联通 · v4");

    // Completely empty snapshot
    model::telemetry(ui, &TelemetrySnapshot::default());
    assert_eq!(ui.get_cell_ambr(), "--");
    assert_eq!(ui.get_cell_qos_key(), "5QI / QCI");
    assert_eq!(ui.get_cell_qos_val(), "--");
    assert_eq!(ui.get_diag_meta_line(), "PCI -- · MU5250");
    assert_eq!(ui.get_diag_qos_line(), "点击查看蜂窝与载波详情");
}

fn flick_two_packet(screen: &mut Screen, from: (i32, i32), to: (i32, i32)) -> bool {
    screen.draw(false);
    let button = PointerEventButton::Left;
    screen.dispatch_pointer(WindowEvent::PointerPressed {
        position: slint::LogicalPosition::new(from.0 as f32, from.1 as f32),
        button,
    });
    let swiped = screen.dispatch_pointer(WindowEvent::PointerReleased {
        position: slint::LogicalPosition::new(to.0 as f32, to.1 as f32),
        button,
    });
    screen.draw(false);
    swiped
}

#[test]
fn gesture_axis_lock_prevents_accidental_clicks_across_main_tabs_and_subpages() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    // 1. Short horizontal swipes (18px / 30px, below 36px threshold) on Tab 0, Tab 1, Tab 2
    // must NOT trigger any Action or open any subpage.
    screen.page(0);
    screen.draw(true);
    for (from, to) in [
        ((160, 230), (142, 230)), // Tab 0 status banner, -18px
        ((160, 230), (130, 230)), // Tab 0 status banner, -30px
        ((80, 320), (98, 320)),   // Tab 0 left Bento tile, +18px
        ((80, 320), (50, 320)),   // Tab 0 left Bento tile, -30px
        ((236, 320), (206, 320)), // Tab 0 right Bento tile, -30px
    ] {
        drag(&mut screen, from, to, 4);
        assert_eq!(screen.ui.get_tab(), 0);
        assert_eq!(screen.ui.get_subpage(), 0);
        assert!(
            emitted.borrow().is_empty(),
            "Tab 0 short horizontal drag {from:?}->{to:?} triggered {:?}",
            *emitted.borrow()
        );
    }

    screen.page(1);
    screen.draw(true);
    for (from, to) in [
        ((80, 114), (98, 114)),   // Tab 1 Wi-Fi tile, +18px
        ((90, 114), (60, 114)),   // Tab 1 Wi-Fi tile, -30px
        ((230, 114), (200, 114)), // Tab 1 diagnostic tile, -30px
    ] {
        drag(&mut screen, from, to, 4);
        assert_eq!(screen.ui.get_tab(), 1);
        assert_eq!(screen.ui.get_subpage(), 0);
        assert!(
            emitted.borrow().is_empty(),
            "Tab 1 short horizontal drag {from:?}->{to:?} triggered {:?}",
            *emitted.borrow()
        );
    }

    screen.page(2);
    screen.draw(true);
    for (from, to) in [
        ((160, 118), (178, 118)), // Tab 2 SMS NavRow, +18px
        ((160, 118), (130, 118)), // Tab 2 SMS NavRow, -30px
        ((160, 262), (190, 262)), // Tab 2 Wi-Fi NavRow, +30px
    ] {
        drag(&mut screen, from, to, 4);
        assert_eq!(screen.ui.get_tab(), 2);
        assert_eq!(screen.ui.get_subpage(), 0);
        assert!(
            emitted.borrow().is_empty(),
            "Tab 2 short horizontal drag {from:?}->{to:?} triggered {:?}",
            *emitted.borrow()
        );
    }

    // 2. Boundary-direction swipes (right on Tab 0: 20px / 60px; left on Tab 2: 20px / 60px)
    // must NOT misclick underlying cards.
    screen.page(0);
    screen.draw(true);
    for (from, to) in [((100, 230), (120, 230)), ((100, 230), (160, 230))] {
        drag(&mut screen, from, to, 4);
        assert_eq!(screen.ui.get_tab(), 0);
        assert_eq!(screen.ui.get_subpage(), 0);
        assert!(emitted.borrow().is_empty());
    }

    screen.page(2);
    screen.draw(true);
    for (from, to) in [((200, 118), (180, 118)), ((200, 118), (140, 118))] {
        drag(&mut screen, from, to, 4);
        assert_eq!(screen.ui.get_tab(), 2);
        assert_eq!(screen.ui.get_subpage(), 0);
        assert!(emitted.borrow().is_empty());
    }

    // 3. Slightly diagonal horizontal swipe (dx = -44, dy = 24) switches tabs cleanly
    // without clicking the status banner beneath.
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (200, 224), (156, 248), 5);
    assert_eq!(screen.ui.get_tab(), 1);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    // 4. Ultra-fast 2-packet flicks (PointerPressed -> PointerReleased without PointerMoved):
    // 22px offset cancels click without switching; 50px offset switches tab without clicking.
    screen.page(0);
    screen.draw(true);
    assert!(!flick_two_packet(&mut screen, (160, 230), (138, 230)));
    assert_eq!(screen.ui.get_tab(), 0);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    assert!(flick_two_packet(&mut screen, (180, 230), (130, 230)));
    assert_eq!(screen.ui.get_tab(), 1);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    // 5. Subpage horizontal gestures:
    // - Non-edge horizontal drag over clickable card/switch neither pops back nor clicks;
    // - Left-edge short swipe (20px) over left-edge card/back button neither pops back nor clicks;
    // - Left-edge long swipe (48px) cleanly pops back.
    screen.ui.set_subpage(6);
    screen.ui.set_subpage_prev(0);
    screen.draw(true);
    drag(&mut screen, (80, 180), (200, 180), 5); // over cellular summary card (opens subpage 7)
    assert_eq!(screen.ui.get_subpage(), 6);
    assert!(emitted.borrow().is_empty());

    drag(&mut screen, (18, 180), (38, 180), 4); // left-edge 20px short swipe on card
    assert_eq!(screen.ui.get_subpage(), 6);
    assert!(emitted.borrow().is_empty());

    drag(&mut screen, (14, 24), (34, 24), 4); // left-edge 20px short swipe on "< 返回"
    assert_eq!(screen.ui.get_subpage(), 6);
    assert!(emitted.borrow().is_empty());

    drag(&mut screen, (18, 180), (66, 180), 5); // left-edge 48px swipe -> back
    assert_eq!(screen.ui.get_subpage(), 0);
    assert_eq!(*emitted.borrow(), vec![(Action::Back, 6)]);
    emitted.borrow_mut().clear();

    // Non-edge horizontal drag over ToggleSwitch on Subpage 2 must not toggle it or go back.
    screen.ui.set_subpage(2);
    screen.ui.set_subpage_prev(0);
    screen.draw(true);
    drag(&mut screen, (266, 308), (180, 308), 5);
    assert_eq!(screen.ui.get_subpage(), 2);
    assert!(emitted.borrow().is_empty());

    // 2-packet left-edge flick on Subpage 6 pops back without clicking underlying card.
    screen.ui.set_subpage(6);
    screen.ui.set_subpage_prev(0);
    screen.draw(true);
    assert!(flick_two_packet(&mut screen, (16, 180), (66, 180)));
    assert_eq!(screen.ui.get_subpage(), 0);
    assert_eq!(*emitted.borrow(), vec![(Action::Back, 6)]);
    emitted.borrow_mut().clear();

    // 6. Normal taps with slight finger jitter (<= 8px) still open subpages cleanly.
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (160, 230), (166, 235), 2); // dx = +6, dy = +5
    assert_eq!(screen.ui.get_subpage(), 6);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 6)]);
    emitted.borrow_mut().clear();

    screen.page(1);
    screen.draw(true);
    drag(&mut screen, (80, 114), (86, 110), 2); // dx = +6, dy = -4 (dist 7.2px < 8px)
    assert_eq!(screen.ui.get_subpage(), 5);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 5)]);
    emitted.borrow_mut().clear();

    // 7. Vertical scrolling in Tab 2 and Subpage 2 Flickables still works smoothly without
    // accidentally switching tabs or emitting actions.
    screen.page(2);
    screen.draw(true);
    let tab2_before = screen.frame.clone();
    drag(&mut screen, (160, 380), (160, 120), 8);
    screen.draw(true);
    assert_eq!(screen.ui.get_tab(), 2);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert_ne!(
        tab2_before, screen.frame,
        "Tab 2 Flickable must still scroll vertically"
    );

    scroll_subpage2_to_bottom(&mut screen);
    assert_eq!(screen.ui.get_subpage(), 2);
    assert!(emitted.borrow().is_empty());
    // Card 8 (USB mode) is only reachable at y=280 after Subpage 2 Flickable scrolled down.
    tap_at(&mut screen, 160, 280);
    assert_eq!(screen.ui.get_subpage(), 12);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 12)]);
    emitted.borrow_mut().clear();

    // 8. Vertical drag (30px) on non-scrollable Tab 0 must NOT misclick Bento tiles.
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (80, 300), (80, 330), 4);
    assert_eq!(screen.ui.get_tab(), 0);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    drag(&mut screen, (80, 340), (80, 310), 4);
    assert_eq!(screen.ui.get_tab(), 0);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    assert!(!flick_two_packet(&mut screen, (236, 300), (236, 330)));
    assert_eq!(screen.ui.get_tab(), 0);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
}

#[test]
fn scrollable_pages_tap_slop_return_to_origin_diagonal_and_inertia_stop_prevent_misclicks() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    screen.ui.set_stock_mode(false);
    screen.ui.set_has_proxy(true);
    screen.ui.set_proxy_running(true);
    screen.ui.set_proxy(1);
    screen.ui.set_proxy_groups(slint::ModelRc::new(slint::VecModel::from(vec![
        ProxyGroupRow {
            label: "节点选择".into(),
            selected: true,
        },
        ProxyGroupRow {
            label: "自动测速".into(),
            selected: false,
        },
        ProxyGroupRow {
            label: "故障转移".into(),
            selected: false,
        },
    ])));
    screen.ui.set_proxy_nodes(slint::ModelRc::new(slint::VecModel::from(vec![
        ProxyNodeRow {
            label: "香港 BGP 01".into(),
            selected: true,
            badge: "52ms".into(),
            badge_tone: 1,
        },
        ProxyNodeRow {
            label: "新加坡 AWS".into(),
            selected: false,
            badge: "96ms".into(),
            badge_tone: 1,
        },
        ProxyNodeRow {
            label: "日本 东京 02".into(),
            selected: false,
            badge: "145ms".into(),
            badge_tone: 2,
        },
        ProxyNodeRow {
            label: "美国 硅谷 03".into(),
            selected: false,
            badge: "220ms".into(),
            badge_tone: 2,
        },
        ProxyNodeRow {
            label: "德国 法兰克福".into(),
            selected: false,
            badge: "310ms".into(),
            badge_tone: 3,
        },
        ProxyNodeRow {
            label: "直连出口".into(),
            selected: false,
            badge: "直连".into(),
            badge_tone: 0,
        },
    ])));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let drag_out_and_back = |screen: &mut Screen, start: (i32, i32), mid: (i32, i32)| {
        screen.draw(false);
        let button = PointerEventButton::Left;
        let p0 = slint::LogicalPosition::new(start.0 as f32, start.1 as f32);
        let p1 = slint::LogicalPosition::new(mid.0 as f32, mid.1 as f32);
        screen.dispatch_pointer(WindowEvent::PointerPressed {
            position: p0,
            button,
        });
        advance_test_clock(8);
        screen.dispatch_pointer(WindowEvent::PointerMoved { position: p1 });
        screen.draw(false);
        advance_test_clock(8);
        screen.dispatch_pointer(WindowEvent::PointerMoved { position: p0 });
        screen.draw(false);
        advance_test_clock(8);
        screen.dispatch_pointer(WindowEvent::PointerReleased {
            position: p0,
            button,
        });
        assert!(
            !screen.ui.global::<GestureGuard>().get_suppress_click(),
            "GestureGuard.suppress-click must reset immediately on PointerReleased"
        );
        settle_animations(screen);
    };

    // 1. Scrollable pages (Tab 1, Tab 2, Subpage 13): short vertical drags (10px, 18px) and
    //    overscroll drags at top/bottom bounds (40px) scroll Flickable smoothly without clicking
    //    any tile, nav row, proxy mode button, or proxy node underneath.
    screen.page(1);
    screen.draw(true);
    // Top boundary overscroll (+40px downward) over Wi-Fi tile (83, 114)
    drag(&mut screen, (83, 114), (83, 154), 5);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());
    // Short upward drags (10px, 18px) over Wi-Fi tile and APN tile -> Flickable scrolls, zero clicks
    let tab1_top = screen.frame.clone();
    drag(&mut screen, (83, 204), (83, 194), 3); // 10px
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    drag(&mut screen, (83, 204), (83, 186), 4); // 18px
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert_ne!(tab1_top, screen.frame, "Tab 1 Flickable must scroll on vertical drag");
    // Scroll to bottom and overscroll upward (+40px) over 代理分流 NavRow
    drag(&mut screen, (160, 400), (160, 260), 6);
    drag(&mut screen, (160, 418), (160, 378), 5); // 40px at bottom bound
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());

    screen.page(2);
    screen.draw(true);
    // Top boundary overscroll (+40px) over 短信与 SIM NavRow (160, 118)
    drag(&mut screen, (160, 118), (160, 158), 5);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    // Short vertical drags (10px, 18px) over NavRows
    let tab2_top = screen.frame.clone();
    drag(&mut screen, (160, 166), (160, 156), 3); // 10px
    drag(&mut screen, (160, 166), (160, 148), 4); // 18px
    assert_eq!(screen.ui.get_tab(), 2);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert_ne!(tab2_top, screen.frame, "Tab 2 Flickable must scroll on vertical drag");
    // Bottom boundary overscroll (40px)
    for _ in 0..3 {
        drag(&mut screen, (160, 400), (160, 120), 6);
    }
    drag(&mut screen, (160, 380), (160, 340), 5); // 40px at bottom bound
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    // Subpage 13 (代理分流): short vertical drags & top/bottom overscroll over mode buttons & nodes
    screen.ui.set_screen(0);
    screen.ui.set_subpage(13);
    screen.ui.set_subpage_prev(0);
    screen.draw(true);
    // Top boundary overscroll (+40px) over 全局 mode button (252, 175) and Node 0 (160, 348)
    drag(&mut screen, (252, 175), (252, 215), 5);
    drag(&mut screen, (160, 348), (160, 388), 5);
    assert!(emitted.borrow().is_empty());
    assert_eq!(screen.ui.get_subpage(), 13);
    // Short vertical drags (10px, 18px) over 全局 button and Node 1 (160, 396)
    let proxy_top = screen.frame.clone();
    drag(&mut screen, (252, 175), (252, 165), 3); // 10px over mode button
    drag(&mut screen, (160, 396), (160, 378), 4); // 18px over Node 1
    assert!(emitted.borrow().is_empty());
    assert_ne!(
        proxy_top, screen.frame,
        "Subpage 13 Flickable must scroll on vertical drag"
    );
    // Scroll to bottom and overscroll 40px over bottom node
    drag(&mut screen, (160, 420), (160, 180), 8);
    drag(&mut screen, (160, 420), (160, 380), 5);
    assert!(emitted.borrow().is_empty());
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());

    // Scroll back to top of Subpage 13 for subsequent checks
    drag(&mut screen, (160, 180), (160, 440), 8);
    assert!(emitted.borrow().is_empty());

    // 2. Drag out 14px and return back to exact origin before release: max_dist_sq >= 64 -> NO click
    drag_out_and_back(&mut screen, (160, 396), (160, 382)); // Node 1, 14px up & back
    drag_out_and_back(&mut screen, (252, 175), (266, 175)); // 全局 button, 14px right & back
    assert!(emitted.borrow().is_empty());

    screen.page(0);
    screen.draw(true);
    drag_out_and_back(&mut screen, (160, 230), (160, 244)); // Tab 0 status banner, 14px down & back
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    // 3. 45-degree short diagonal drag (dx = 7, dy = 7, Euclidean 9.9px >= 8px): NO click
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (160, 230), (167, 237), 2);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    screen.page(1);
    screen.draw(true);
    drag(&mut screen, (83, 114), (90, 121), 2);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());

    screen.ui.set_subpage(13);
    screen.draw(true);
    drag(&mut screen, (160, 396), (167, 403), 2);
    assert!(emitted.borrow().is_empty());

    // 4. Diagonal horizontal swipe (dx = -40, dy = 28): switches tab cleanly with zero misclicks
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (220, 220), (180, 248), 5);
    assert_eq!(screen.ui.get_tab(), 1);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert!(emitted.borrow().is_empty());
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());

    // 5. Micro-jitter taps (dx = 3, dy = 4, Euclidean 5px < 8px): buttons, tiles, proxy nodes,
    //    and mode switches all respond normally.
    // Tab 0 status banner tile
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (160, 230), (163, 234), 2);
    assert_eq!(screen.ui.get_subpage(), 6);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 6)]);
    emitted.borrow_mut().clear();

    // Tab 1 Wi-Fi tile
    screen.page(1);
    screen.draw(true);
    drag(&mut screen, (83, 114), (86, 118), 2);
    assert_eq!(screen.ui.get_subpage(), 5);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 5)]);
    emitted.borrow_mut().clear();

    // Subpage 13: mode button (全局), strategy group capsule, proxy node, and stop button
    screen.ui.set_screen(0);
    screen.ui.set_subpage(13);
    screen.draw(true);
    drag(&mut screen, (252, 175), (255, 179), 2); // 全局 mode button
    assert_eq!(*emitted.borrow(), vec![(Action::Proxy, 2)]);
    emitted.borrow_mut().clear();

    drag(&mut screen, (160, 273), (163, 277), 2); // Group 1 capsule
    assert_eq!(*emitted.borrow(), vec![(Action::ProxySelectGroup, 1)]);
    emitted.borrow_mut().clear();

    drag(&mut screen, (160, 396), (163, 400), 2); // Node 1
    assert_eq!(*emitted.borrow(), vec![(Action::ProxySelectNode, 1)]);
    emitted.borrow_mut().clear();

    drag(&mut screen, (256, 88), (259, 92), 2); // Stop button
    assert_eq!(*emitted.borrow(), vec![(Action::ProxyToggle, 0)]);
    emitted.borrow_mut().clear();

    // Subpage 2 ToggleSwitch (80% 旁路直供) with (dx = 3, dy = 4) jitter still toggles
    screen.ui.set_subpage(2);
    screen.draw(true);
    let expected_charge = if screen.ui.get_charge() == 1 { 0 } else { 1 };
    drag(&mut screen, (266, 308), (269, 312), 2);
    assert_eq!(*emitted.borrow(), vec![(Action::Charge, expected_charge)]);
    emitted.borrow_mut().clear();

    // 6. After release, GestureGuard.suppress-click resets to false and the immediate next tap works
    screen.page(0);
    screen.draw(true);
    drag(&mut screen, (80, 320), (80, 302), 3); // 18px suppressed drag on Tab 0
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());
    assert!(emitted.borrow().is_empty());
    tap_at(&mut screen, 80, 320); // immediate next tap opens subpage 4
    assert_eq!(screen.ui.get_subpage(), 4);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 4)]);
    emitted.borrow_mut().clear();

    // 7. Stopping inertial scroll (window.has_active_animations() == true) suppresses misclick,
    //    while tapping after inertia settles works immediately.
    screen.ui.set_screen(0);
    screen.ui.set_subpage(13);
    screen.draw(true);
    drag_raw(&mut screen, (160, 420), (160, 260), 6); // leaves Flickable inertia active
    assert!(
        screen.window.has_active_animations(),
        "fast vertical drag must start Flickable inertial animation"
    );
    tap_at(&mut screen, 160, 348); // finger-stop tap during inertia -> must NOT click node
    assert!(
        emitted.borrow().is_empty(),
        "stopping inertial scroll must suppress click underneath"
    );
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());
    settle_animations(&mut screen);
    assert!(!screen.window.has_active_animations());
    // Flickable coasted to bottom (166px scroll), placing Node 4 centered at y=374
    tap_at(&mut screen, 160, 374);
    assert_eq!(*emitted.borrow(), vec![(Action::ProxySelectNode, 4)]);
    emitted.borrow_mut().clear();

    // 8. Modal backdrop drag (>=8px) must NOT dismiss modal, whereas clean tap dismisses it.
    screen.ui.set_apn_picker(true);
    screen.draw(true);
    drag(&mut screen, (160, 40), (160, 56), 3); // 16px drag on backdrop
    assert!(screen.ui.get_apn_picker());
    assert!(!screen.ui.global::<GestureGuard>().get_suppress_click());
    tap_at(&mut screen, 160, 40);
    assert!(!screen.ui.get_apn_picker());
}

#[test]
fn proxy_subpage_control_groups_emoji_nodes_and_delay_testing() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    // 1. Unconfigured proxy hides Tab 1 entry; configured-but-stopped shows entry with "已停止"
    let mut snap = TelemetrySnapshot::default();
    snap.system.boot_mode = RunningMode::Custom;
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    assert!(!screen.ui.get_has_proxy());
    assert!(!screen.ui.get_proxy_running());

    snap.proxy.configured = true;
    snap.proxy.running = false;
    snap.proxy.engine = Some(ProxyEngine::Mihomo);
    snap.proxy.mode = Some(ProxyMode::Rule);
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    assert!(screen.ui.get_has_proxy());
    assert!(!screen.ui.get_proxy_running());
    assert_eq!(screen.ui.get_proxy_info(), "已停止");
    assert_eq!(screen.ui.get_proxy_engine_label(), "Mihomo");

    // Tapping 代理分流 NavRow on Tab 1 navigates to subpage 13 without sending Action::Proxy
    screen.ui.set_stock_mode(false);
    screen.page(1);
    screen.draw(true);
    drag(&mut screen, (160, 400), (160, 280), 6);
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 160, 418);
    assert_eq!(screen.ui.get_subpage(), 13);
    assert_eq!(screen.ui.get_subpage_prev(), 0);
    assert_eq!(*emitted.borrow(), vec![(Action::OpenSubpage, 13)]);

    // Opening subpage 13 while stopped does not send ListProxyGroups
    assert_eq!(c.action(&screen.ui, Action::OpenSubpage, 13), None);
    screen.draw(true);
    export_frame_if_requested(&screen.frame, "sub13_proxy_stopped");
    assert!(ink(&screen.frame, (24, 54, 272, 260)) > 120);

    // 2. Start proxy -> sends StartProxy { engine: Mihomo }; Ok auto-fetches ListProxyGroups
    let start_req = c.action(&screen.ui, Action::ProxyToggle, 1).unwrap();
    assert_eq!(
        start_req,
        IpcRequest::StartProxy {
            engine: ProxyEngine::Mihomo,
        }
    );
    let follow = c.update(&screen.ui, Update::Reply(start_req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::ListProxyGroups]);
    assert!(screen.ui.get_proxy_running());
    assert!(screen.ui.get_proxy_loading());
    assert_eq!(screen.ui.get_proxy_info(), "规则");

    // 3. Switch mode (Direct / Rule / Global) -> sends SetProxyMode and auto-refreshes on subpage 13
    for (idx, mode, label) in [
        (0, ProxyMode::Direct, "直连"),
        (2, ProxyMode::Global, "全局"),
        (1, ProxyMode::Rule, "规则"),
    ] {
        let mode_req = c.action(&screen.ui, Action::Proxy, idx).unwrap();
        assert_eq!(mode_req, IpcRequest::SetProxyMode { mode });
        let follow = c.update(&screen.ui, Update::Reply(mode_req, IpcResponse::Ok));
        assert_eq!(follow, vec![IpcRequest::ListProxyGroups]);
        assert_eq!(screen.ui.get_proxy(), idx);
        assert_eq!(screen.ui.get_proxy_info(), label);
    }

    // 4. Receive Mihomo groups with Emoji names & mixed protocols/delays
    let raw_group_select = "🚀 节点选择";
    let raw_group_auto = "⚡ 自动测速";
    let raw_group_fallback = "🛡️ 故障转移";
    let raw_node_sg = "🇸🇬 新加坡 AWS · IX";
    let raw_node_hk = "🇭🇰 香港 BGP 01";
    let raw_node_jp = "🇯🇵 日本 东京 02";
    let raw_node_us = "🇺🇸 美国 硅谷 03";

    let sample_groups = vec![
        ProxyGroupInfo {
            name: raw_group_select.into(),
            kind: "Selector".into(),
            selectable: true,
            now: Some(raw_node_hk.into()),
            nodes: vec![
                ProxyNodeItem {
                    name: raw_node_hk.into(),
                    kind: "VLESS".into(),
                    delay_ms: Some(64),
                },
                ProxyNodeItem {
                    name: raw_node_sg.into(),
                    kind: "Trojan".into(),
                    delay_ms: Some(182),
                },
                ProxyNodeItem {
                    name: raw_node_jp.into(),
                    kind: "Shadowsocks".into(),
                    delay_ms: Some(465),
                },
                ProxyNodeItem {
                    name: raw_node_us.into(),
                    kind: "Hysteria2".into(),
                    delay_ms: None,
                },
                ProxyNodeItem {
                    name: "DIRECT".into(),
                    kind: "Direct".into(),
                    delay_ms: None,
                },
            ],
        },
        ProxyGroupInfo {
            name: raw_group_auto.into(),
            kind: "URLTest".into(),
            selectable: false,
            now: Some(raw_node_hk.into()),
            nodes: vec![
                ProxyNodeItem {
                    name: raw_node_hk.into(),
                    kind: "VLESS".into(),
                    delay_ms: Some(58),
                },
                ProxyNodeItem {
                    name: raw_node_sg.into(),
                    kind: "Trojan".into(),
                    delay_ms: Some(128),
                },
            ],
        },
        ProxyGroupInfo {
            name: raw_group_fallback.into(),
            kind: "Fallback".into(),
            selectable: false,
            now: Some(raw_node_hk.into()),
            nodes: vec![ProxyNodeItem {
                name: raw_node_hk.into(),
                kind: "VLESS".into(),
                delay_ms: Some(64),
            }],
        },
    ];

    c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListProxyGroups,
            IpcResponse::ProxyGroups {
                groups: sample_groups,
            },
        ),
    );
    assert!(!screen.ui.get_proxy_loading());
    assert_eq!(screen.ui.get_proxy_groups().row_count(), 3);
    assert_eq!(screen.ui.get_proxy_groups().row_data(0).unwrap().label, "节点选择");
    assert_eq!(screen.ui.get_proxy_groups().row_data(1).unwrap().label, "自动测速");
    assert_eq!(screen.ui.get_proxy_groups().row_data(2).unwrap().label, "故障转移");
    assert_eq!(screen.ui.get_proxy_group_meta(), "手动选择 · 5 节点");
    assert_eq!(screen.ui.get_proxy_group_now(), "香港 BGP 01");
    assert_eq!(screen.ui.get_proxy_current_node(), "香港 BGP 01");
    assert_eq!(screen.ui.get_proxy_nodes().row_count(), 5);
    assert_eq!(
        screen.ui.get_proxy_nodes().row_data(1).unwrap().label,
        "新加坡 AWS · IX"
    );
    assert_eq!(screen.ui.get_proxy_nodes().row_data(4).unwrap().badge, "直连");

    // 5. Clicking node 1 sends ORIGINAL UTF-8 Emoji names over IPC, while UI renders readable names
    let select_req = c.action(&screen.ui, Action::ProxySelectNode, 1).unwrap();
    assert_eq!(
        select_req,
        IpcRequest::SelectProxyNode {
            group: raw_group_select.into(),
            node: raw_node_sg.into(),
        }
    );
    c.update(&screen.ui, Update::Reply(select_req, IpcResponse::Ok));
    assert_eq!(screen.ui.get_toast(), "已切换节点");
    assert!(screen.ui.get_proxy_nodes().row_data(1).unwrap().selected);
    assert!(!screen.ui.get_proxy_nodes().row_data(0).unwrap().selected);
    assert_eq!(screen.ui.get_proxy_group_now(), "新加坡 AWS · IX");
    assert_eq!(screen.ui.get_proxy_current_node(), "新加坡 AWS · IX");

    // 6. Measure delay: sends raw group name, blocks duplicate taps, updates green/amber/red/timeout tones
    let delay_req = c.action(&screen.ui, Action::ProxyMeasureDelay, 0).unwrap();
    assert_eq!(
        delay_req,
        IpcRequest::MeasureProxyGroupDelay {
            group: raw_group_select.into(),
        }
    );
    assert!(screen.ui.get_proxy_testing());
    assert_eq!(c.action(&screen.ui, Action::ProxyMeasureDelay, 0), None);

    c.update(
        &screen.ui,
        Update::Reply(
            delay_req,
            IpcResponse::ProxyGroupDelays {
                group: raw_group_select.into(),
                delays: vec![
                    (raw_node_hk.into(), 64),
                    (raw_node_sg.into(), 218),
                    (raw_node_jp.into(), 520),
                ],
            },
        ),
    );
    assert!(!screen.ui.get_proxy_testing());
    assert_eq!(screen.ui.get_toast(), "测速完成");
    let n0 = screen.ui.get_proxy_nodes().row_data(0).unwrap();
    let n1 = screen.ui.get_proxy_nodes().row_data(1).unwrap();
    let n2 = screen.ui.get_proxy_nodes().row_data(2).unwrap();
    let n3 = screen.ui.get_proxy_nodes().row_data(3).unwrap();
    let n4 = screen.ui.get_proxy_nodes().row_data(4).unwrap();
    assert_eq!((n0.badge.as_str(), n0.badge_tone), ("64ms", 1));
    assert_eq!((n1.badge.as_str(), n1.badge_tone), ("218ms", 2));
    assert_eq!((n2.badge.as_str(), n2.badge_tone), ("520ms", 3));
    assert_eq!((n3.badge.as_str(), n3.badge_tone), ("超时", 3));
    assert_eq!((n4.badge.as_str(), n4.badge_tone), ("直连", 0));

    // Render running preview frame (clear toast first so header & cards are completely unobstructed)
    screen.ui.set_toast("".into());
    screen.draw(true);
    export_frame_if_requested(&screen.frame, "sub13_proxy_running");
    assert!(ink(&screen.frame, (24, 300, 272, 160)) > 100);

    // 7. Switching to non-Selector group (URLTest) is local and tapping a node only shows a hint
    assert_eq!(c.action(&screen.ui, Action::ProxySelectGroup, 1), None);
    assert_eq!(screen.ui.get_proxy_group_selected(), 1);
    assert_eq!(screen.ui.get_proxy_group_meta(), "自动测速 · 2 节点");
    assert!(!screen.ui.get_proxy_group_selectable());
    assert_eq!(c.action(&screen.ui, Action::ProxySelectNode, 0), None);
    assert_eq!(screen.ui.get_toast(), "该策略组为自动托管");

    // 8. Monitor (stock) mode blocks write actions (toggle, mode, node select)
    screen.ui.set_stock_mode(true);
    assert_eq!(c.action(&screen.ui, Action::ProxyToggle, 0), None);
    assert_eq!(c.action(&screen.ui, Action::Proxy, 0), None);
    assert_eq!(c.action(&screen.ui, Action::ProxySelectGroup, 0), None);
    assert_eq!(c.action(&screen.ui, Action::ProxySelectNode, 0), None);
    screen.ui.set_stock_mode(false);

    // 9. Entering subpage 13 while running auto-requests ListProxyGroups
    assert_eq!(
        c.action(&screen.ui, Action::OpenSubpage, 13),
        Some(IpcRequest::ListProxyGroups)
    );
    assert!(screen.ui.get_proxy_loading());

    // Disconnect clears loading/testing flags cleanly
    screen.ui.set_proxy_testing(true);
    c.update(&screen.ui, Update::Connected(false));
    assert!(!screen.ui.get_proxy_loading());
    assert!(!screen.ui.get_proxy_testing());

    // 10. Stopping proxy clears cached groups & resets status
    c.update(&screen.ui, Update::Connected(true));
    snap.proxy.running = true;
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap.clone()),
        }),
    );
    c.update(
        &screen.ui,
        Update::Reply(
            IpcRequest::ListProxyGroups,
            IpcResponse::ProxyGroups {
                groups: vec![ProxyGroupInfo {
                    name: raw_group_select.into(),
                    kind: "Selector".into(),
                    selectable: true,
                    now: Some(raw_node_sg.into()),
                    nodes: vec![ProxyNodeItem {
                        name: raw_node_sg.into(),
                        kind: "Trojan".into(),
                        delay_ms: Some(88),
                    }],
                }],
            },
        ),
    );
    assert_eq!(screen.ui.get_proxy_groups().row_count(), 1);

    let stop_req = c.action(&screen.ui, Action::ProxyToggle, 0).unwrap();
    assert_eq!(stop_req, IpcRequest::StopProxy);
    c.update(&screen.ui, Update::Reply(stop_req, IpcResponse::Ok));
    assert!(!screen.ui.get_proxy_running());
    assert_eq!(screen.ui.get_proxy_info(), "已停止");
    assert_eq!(screen.ui.get_proxy_groups().row_count(), 0);
    assert_eq!(screen.ui.get_proxy_nodes().row_count(), 0);

    // Back gesture from subpage 13 returns to subpage 0 while preserving tab == 1
    screen.ui.set_tab(1);
    screen.ui.set_subpage(13);
    screen.ui.set_subpage_prev(0);
    screen.draw(true);
    drag(&mut screen, (14, 240), (110, 244), 6);
    assert_eq!(screen.ui.get_subpage(), 0);
    assert_eq!(screen.ui.get_tab(), 1);
}

#[test]
fn sim_summary_prefers_formatted_msisdn_and_falls_back_to_iccid() {
    assert_eq!(
        model::format_msisdn("8617570617877").as_deref(),
        Some("17570617877")
    );
    assert_eq!(
        model::format_msisdn("+86 138-0013-8000").as_deref(),
        Some("13800138000")
    );
    assert_eq!(
        model::format_msisdn("+85212345678").as_deref(),
        Some("+85212345678")
    );
    assert_eq!(
        model::format_msisdn("13800138000").as_deref(),
        Some("13800138000")
    );
    assert_eq!(model::format_msisdn("   "), None);
    assert_eq!(model::format_msisdn("+---"), None);

    let iccid = Some("89860123456789080001");
    assert_eq!(
        model::sim_summary(SimSlot::Slot1, Some("中国联通"), Some("8617570617877"), iccid),
        "卡1 · 中国联通 · 17570617877"
    );
    assert_eq!(
        model::sim_summary(
            SimSlot::Slot1,
            Some("中国联通"),
            Some("+86 138-0013-8000"),
            iccid
        ),
        "卡1 · 中国联通 · 13800138000"
    );
    assert_eq!(
        model::sim_summary(SimSlot::Slot1, Some("中国联通"), Some("+85212345678"), iccid),
        "卡1 · 中国联通 · +85212345678"
    );
    assert_eq!(
        model::sim_summary(SimSlot::Slot1, Some("中国联通"), None, iccid),
        "卡1 · 中国联通 · 80001"
    );
    assert_eq!(
        model::sim_summary(SimSlot::Slot1, Some("中国联通"), Some("   "), iccid),
        "卡1 · 中国联通 · 80001"
    );

    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let mut snap = TelemetrySnapshot::default();
    snap.modem.carrier = Some("中国联通".into());
    snap.modem.sim_slot = Some(SimSlot::Slot1);
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(snap),
        }),
    );

    let send_slot = |c: &mut Controller, ui: &MainWindow, msisdn: Option<&str>| {
        c.update(
            ui,
            Update::Event(IpcEvent::SimSlotsChanged {
                slots: vec![SimSlotInfo {
                    slot: SimSlot::Slot1,
                    kind: SimKind::Uicc,
                    active: true,
                    iccid: Some("89860123456789080001".into()),
                    eid: None,
                    msisdn: msisdn.map(str::to_owned),
                }],
            }),
        );
    };

    send_slot(&mut c, &screen.ui, Some("+86 138-0013-8000"));
    assert_eq!(screen.ui.get_sim_summary(), "卡1 · 中国联通 · 13800138000");

    send_slot(&mut c, &screen.ui, Some("+85212345678"));
    assert_eq!(screen.ui.get_sim_summary(), "卡1 · 中国联通 · +85212345678");

    send_slot(&mut c, &screen.ui, None);
    assert_eq!(screen.ui.get_sim_summary(), "卡1 · 中国联通 · 80001");

    send_slot(&mut c, &screen.ui, Some("   "));
    assert_eq!(screen.ui.get_sim_summary(), "卡1 · 中国联通 · 80001");

    send_slot(&mut c, &screen.ui, Some("8617570617877"));
    assert_eq!(screen.ui.get_sim_summary(), "卡1 · 中国联通 · 17570617877");

    // Render SMS subpage with MSISDN summary card for visual preview verification
    model::sms_list(
        &screen.ui,
        &[
            SmsMessage {
                id: 2,
                slot: SimSlot::Slot1,
                direction: SmsDirection::Incoming,
                number: "10010".into(),
                text: "【中国联通】您的本月剩余高速流量为 38.2 GB，请放心使用。".into(),
                timestamp_ms: Some(1_766_420_000_000),
                read: false,
            },
            SmsMessage {
                id: 1,
                slot: SimSlot::Slot1,
                direction: SmsDirection::Incoming,
                number: "10690000".into(),
                text: "验证码：839201，5分钟内有效，请勿向他人泄露。".into(),
                timestamp_ms: Some(1_766_410_000_000),
                read: true,
            },
        ],
    );
    screen.ui.set_subpage(8);
    screen.ui.set_toast("".into());
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "sub8_sms_msisdn");
    assert!(ink(&screen.frame, (24, 54, 272, 40)) > 60);
}

#[test]
fn high_speed_rail_modes_telemetry_ipc_monitor_guard_and_subpage6_render() {
    // 1. Pure status label mapping across all states
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::Off, false, false),
        "未开启"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::Off, false, true),
        "已识别高铁专网"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::Auto, false, false),
        "自动待命"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::Auto, false, true),
        "自动待命 · 专网已识别"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::Auto, true, true),
        "自动生效中"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::On, true, false),
        "已生效 · 低中频防掉线"
    );
    assert_eq!(
        model::hsr_status_label(HighSpeedRailMode::On, true, true),
        "已生效 · 低中频防掉线"
    );

    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let make_snap = |mode: HighSpeedRailMode, active: bool, detected: bool| {
        let mut s = TelemetrySnapshot::default();
        s.modem.connected = true;
        s.modem.carrier = Some("中国联通".into());
        s.modem.plmn = Some("460-01".into());
        s.modem.apn = Some("3gnet".into());
        s.modem.qos_5qi = Some(8);
        s.modem.ambr_dl_kbps = Some(500_000);
        s.modem.ambr_ul_kbps = Some(100_000);
        s.modem.roaming_enabled = true;
        s.modem.roaming = Some(false);
        s.modem.ipv4 = Some("100.64.12.88".parse().unwrap());
        s.modem.ipv6 = Some("2408:8207::1".parse().unwrap());
        s.modem.sim_slot = Some(SimSlot::Slot1);
        s.modem.high_speed_rail_mode = mode;
        s.modem.high_speed_rail = active;
        s.modem.hst_detected = detected;
        s.modem.primary = Some(CellTelemetry {
            rat: Some(Rat::NrSa),
            band: Some(78),
            bandwidth_khz: Some(100_000),
            pci: Some(282),
            arfcn: Some(627_264),
            rsrp_dbm_x10: Some(-840),
            rsrq_db_x10: Some(-100),
            sinr_db_x10: Some(185),
            rssi_dbm_x10: Some(-560),
        });
        s.wifi.enabled = true;
        s.wifi.ssid = Some("MU5250_5G".into());
        s.system.boot_mode = RunningMode::Custom;
        s
    };

    // 2. Telemetry sync across Off / Auto(待命/识别/生效) / On
    for (mode, active, detected, expected_idx, expected_label, expected_suffix) in [
        (HighSpeedRailMode::Off, false, false, 0, "未开启", ""),
        (HighSpeedRailMode::Off, false, true, 0, "已识别高铁专网", " · 高铁专网"),
        (HighSpeedRailMode::Auto, false, false, 1, "自动待命", ""),
        (
            HighSpeedRailMode::Auto,
            false,
            true,
            1,
            "自动待命 · 专网已识别",
            " · 高铁专网",
        ),
        (HighSpeedRailMode::Auto, true, true, 1, "自动生效中", " · 高铁生效"),
        (
            HighSpeedRailMode::On,
            true,
            false,
            2,
            "已生效 · 低中频防掉线",
            " · 高铁生效",
        ),
    ] {
        let snap = make_snap(mode, active, detected);
        c.update(
            &screen.ui,
            Update::Event(IpcEvent::Telemetry {
                snapshot: Box::new(snap),
            }),
        );
        assert_eq!(screen.ui.get_hsr_mode(), expected_idx);
        assert_eq!(screen.ui.get_hsr_active(), active);
        assert_eq!(screen.ui.get_hst_detected(), detected);
        assert_eq!(screen.ui.get_hsr_status_label(), expected_label);
        if expected_suffix.is_empty() {
            assert!(!screen.ui.get_diag_meta_line().contains("高铁"));
            assert!(!screen.ui.get_status_subtitle().contains("高铁"));
        } else {
            assert!(
                screen.ui.get_diag_meta_line().ends_with(expected_suffix),
                "unexpected diag_meta_line: {}",
                screen.ui.get_diag_meta_line()
            );
            assert!(
                screen.ui.get_status_subtitle().ends_with(expected_suffix),
                "unexpected status_subtitle: {}",
                screen.ui.get_status_subtitle()
            );
        }
    }

    // 3. Tapping 关闭 / 自动 / 开启 on subpage 6 emits Action::HighSpeedRail(0/1/2) and sends IPC
    screen.ui.set_screen(0);
    screen.ui.set_subpage(6);
    screen.ui.set_bands_expanded(false);
    screen.ui.set_toast("".into());
    screen.draw(true);

    // HSR card is at viewport y=302..402 -> screen y=48+302..48+402 = 350..450
    // Segmented buttons are at card y=48..88 (screen y=398..438), card x=12/104/196 + 14 => centers x=68, 160, 252
    for (idx, tap_x, expected_mode, expected_toast, expected_active) in [
        (0, 68, HighSpeedRailMode::Off, "已关闭高铁模式", false),
        (1, 160, HighSpeedRailMode::Auto, "高铁模式：自动待命", false),
        (2, 252, HighSpeedRailMode::On, "已开启高铁模式", true),
    ] {
        emitted.borrow_mut().clear();
        tap_at(&mut screen, tap_x, 418);
        assert_eq!(*emitted.borrow(), vec![(Action::HighSpeedRail, idx)]);

        let req = c.action(&screen.ui, Action::HighSpeedRail, idx);
        assert_eq!(
            req,
            Some(IpcRequest::SetHighSpeedRail {
                mode: expected_mode,
            })
        );
        assert_eq!(screen.ui.get_hsr_mode(), idx);
        assert_eq!(screen.ui.get_hsr_active(), expected_active);
        assert_eq!(screen.ui.get_toast(), expected_toast);
        assert!(!screen.ui.get_failed());

        let follow = c.update(&screen.ui, Update::Reply(req.unwrap(), IpcResponse::Ok));
        assert_eq!(follow, vec![IpcRequest::GetStatus]);
        assert_eq!(screen.ui.get_toast(), expected_toast);
    }

    // 4. Monitor (stock) mode intercepts Action::HighSpeedRail with read-only toast and no IPC
    screen.ui.set_stock_mode(true);
    let mode_before = screen.ui.get_hsr_mode();
    assert_eq!(c.action(&screen.ui, Action::HighSpeedRail, 0), None);
    assert_eq!(screen.ui.get_hsr_mode(), mode_before);
    assert!(screen.ui.get_failed());
    assert!(screen.ui.get_toast().contains("只读"));
    screen.ui.set_stock_mode(false);

    // 5. Render & export subpage 6 in Auto + hst_detected + hsr_active (bands_expanded = false)
    let active_snap = make_snap(HighSpeedRailMode::Auto, true, true);
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(active_snap),
        }),
    );
    screen.ui.set_network(0);
    screen.ui.set_bands(0);
    screen.ui.set_subpage(6);
    screen.ui.set_bands_expanded(false);
    screen.ui.set_toast("".into());
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "sub6_hsr_active");
    // Cellular summary card + HSR card (screen y=350..450) must render cleanly
    assert!(ink(&screen.frame, (24, 134, 272, 96)) > 120);
    assert!(ink(&screen.frame, (24, 354, 272, 92)) > 160);

    // 6. Render & export subpage 6 in Off + hst_detected + bands_expanded = true (scrolled to show expanded bands & bottom)
    let off_snap = make_snap(HighSpeedRailMode::Off, false, true);
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(off_snap),
        }),
    );
    screen.ui.set_bands_expanded(true);
    screen.ui.set_toast("".into());
    assert_eq!(screen.draw(true), [Clip::FULL]);
    // Scroll to bottom of Flickable (viewport_height=680, height=432, max scroll=248)
    for _ in 0..2 {
        drag(&mut screen, (160, 420), (160, 140), 10);
    }
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "sub6_hsr_off");
    // HSR card (screen y=102..202), expanded bands card (212..314), APN/roaming (324..416), bottom button (424..468)
    assert!(ink(&screen.frame, (24, 106, 272, 92)) > 160);
    assert!(ink(&screen.frame, (24, 216, 272, 96)) > 160);
    assert!(ink(&screen.frame, (24, 328, 272, 86)) > 120);
    assert!(ink(&screen.frame, (24, 428, 272, 38)) > 60);
}

#[test]
fn custom_apn_profiles_sync_ipc_monitor_guard_and_scrollable_picker() {
    let mut screen = Screen::new().unwrap();
    model::sample(&screen.ui);
    let mut c = Controller::default();
    c.update(&screen.ui, Update::Connected(true));

    let emitted = Rc::new(RefCell::new(Vec::new()));
    let sink = emitted.clone();
    screen
        .ui
        .on_action(move |a, n| sink.borrow_mut().push((a, n)));

    let custom_profiles = vec![
        ApnProfileSummary {
            id: "jp-roam".into(),
            name: "🚀 日本漫游".into(),
            apn: "jp.roam.net".into(),
        },
        ApnProfileSummary {
            id: "pure-emoji".into(),
            name: "🔥⚡".into(),
            apn: "iot.custom.apn".into(),
        },
        ApnProfileSummary {
            id: "corp-vpdn".into(),
            name: "公司专网".into(),
            apn: "vpdn.corp".into(),
        },
        ApnProfileSummary {
            id: "hk-travel".into(),
            name: "香港漫游".into(),
            apn: "hk.travel.net".into(),
        },
        ApnProfileSummary {
            id: "us-roam".into(),
            name: "美国漫游".into(),
            apn: "us.fast.net".into(),
        },
        ApnProfileSummary {
            id: "sg-roam".into(),
            name: "新加坡专网".into(),
            apn: "sg.work.net".into(),
        },
        ApnProfileSummary {
            id: "lab-1".into(),
            name: "实验专网 1".into(),
            apn: "lab1.apn".into(),
        },
        ApnProfileSummary {
            id: "lab-2".into(),
            name: "实验专网 2".into(),
            apn: "lab2.apn".into(),
        },
    ];

    let make_snap = |active_id: Option<&str>, active_name: Option<&str>, apn: Option<&str>| {
        let mut s = TelemetrySnapshot::default();
        s.system.boot_mode = RunningMode::Custom;
        s.modem.connected = true;
        s.modem.carrier = Some("中国联通".into());
        s.modem.apn_profiles = custom_profiles.clone();
        s.modem.active_apn_id = active_id.map(str::to_owned);
        s.modem.active_apn_name = active_name.map(str::to_owned);
        s.modem.apn = apn.map(str::to_owned);
        s.modem.primary = Some(CellTelemetry {
            rat: Some(Rat::NrSa),
            band: Some(78),
            bandwidth_khz: Some(100_000),
            rsrp_dbm_x10: Some(-840),
            rsrq_db_x10: Some(-100),
            sinr_db_x10: Some(185),
            ..Default::default()
        });
        s
    };

    // 1. Telemetry syncs 8 custom profiles + Auto + 4 built-in presets (13 total) and strips Emoji
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(
                Some("jp-roam"),
                Some("🚀 日本漫游"),
                Some("jp.roam.net"),
            )),
        }),
    );
    let opts: Vec<String> = (0..screen.ui.get_apn_options().row_count())
        .map(|i| screen.ui.get_apn_options().row_data(i).unwrap().to_string())
        .collect();
    assert_eq!(
        opts,
        vec![
            "自动（默认）",
            "日本漫游",
            "iot.custom.apn",
            "公司专网",
            "香港漫游",
            "美国漫游",
            "新加坡专网",
            "实验专网 1",
            "实验专网 2",
            "3gnet",
            "cmnet",
            "ctnet",
            "cbnet",
        ]
    );
    assert_eq!(screen.ui.get_apn_selected(), 1);
    assert_eq!(screen.ui.get_apn_label(), "日本漫游");

    // 2. Pure-Emoji profile name falls back cleanly to sanitized apn
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(
                Some("pure-emoji"),
                Some("🔥⚡"),
                Some("iot.custom.apn"),
            )),
        }),
    );
    assert_eq!(screen.ui.get_apn_selected(), 2);
    assert_eq!(screen.ui.get_apn_label(), "iot.custom.apn");

    // 3. Tolerant fallback when active_apn_id is None but active_apn_name is provided
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(None, Some("🌐 临时专网"), Some("tmp.apn"))),
        }),
    );
    assert_eq!(screen.ui.get_apn_label(), "临时专网");

    // 4. Bare custom raw APN when active_apn_id is None & not in presets appends at index 13
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(None, None, Some("custom.raw.apn"))),
        }),
    );
    assert_eq!(screen.ui.get_apn_options().row_count(), 14);
    assert_eq!(screen.ui.get_apn_selected(), 13);
    assert_eq!(screen.ui.get_apn_label(), "custom.raw.apn");
    assert_eq!(
        c.action(&screen.ui, Action::Apn, 13),
        Some(IpcRequest::SetApn {
            apn: Some("custom.raw.apn".into())
        })
    );

    // 5. Clicking custom profile -> SelectApnProfile { id: Some(...) } and Ok updates UI + GetStatus
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(
                Some("jp-roam"),
                Some("🚀 日本漫游"),
                Some("jp.roam.net"),
            )),
        }),
    );
    let req = c.action(&screen.ui, Action::Apn, 3).unwrap();
    assert_eq!(
        req,
        IpcRequest::SelectApnProfile {
            id: Some("corp-vpdn".into())
        }
    );
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert_eq!(screen.ui.get_apn_selected(), 3);
    assert_eq!(screen.ui.get_apn_label(), "公司专网");
    assert_eq!(screen.ui.get_apn_options().row_count(), 13);

    // 6. Clicking Auto (index 0) -> SelectApnProfile { id: None }
    let req = c.action(&screen.ui, Action::Apn, 0).unwrap();
    assert_eq!(req, IpcRequest::SelectApnProfile { id: None });
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert_eq!(screen.ui.get_apn_selected(), 0);
    assert_eq!(screen.ui.get_apn_label(), "自动");

    // 7. Clicking built-in preset "3gnet" (index 9) -> SetApn { apn: Some("3gnet") } while preserving custom list
    let req = c.action(&screen.ui, Action::Apn, 9).unwrap();
    assert_eq!(
        req,
        IpcRequest::SetApn {
            apn: Some("3gnet".into())
        }
    );
    let follow = c.update(&screen.ui, Update::Reply(req, IpcResponse::Ok));
    assert_eq!(follow, vec![IpcRequest::GetStatus]);
    assert_eq!(screen.ui.get_apn_selected(), 9);
    assert_eq!(screen.ui.get_apn_label(), "3gnet");
    assert_eq!(screen.ui.get_apn_options().row_count(), 13);

    // 8. Monitor (stock) mode blocks Action::Apn with read-only toast and no IPC
    screen.ui.set_stock_mode(true);
    assert_eq!(c.action(&screen.ui, Action::Apn, 1), None);
    assert!(screen.ui.get_failed());
    assert_eq!(screen.ui.get_toast(), "原厂模式只读");
    assert_eq!(screen.ui.get_apn_selected(), 9);
    screen.ui.set_stock_mode(false);

    // 9. Render & export 320x480 apn-picker preview with 13 options and custom profile "公司专网" selected
    c.update(
        &screen.ui,
        Update::Event(IpcEvent::Telemetry {
            snapshot: Box::new(make_snap(
                Some("corp-vpdn"),
                Some("公司专网"),
                Some("vpdn.corp"),
            )),
        }),
    );
    screen.ui.set_screen(0);
    screen.ui.set_subpage(6);
    screen.ui.set_toast("".into());
    screen.ui.set_apn_picker(true);
    assert_eq!(screen.draw(true), [Clip::FULL]);
    export_frame_if_requested(&screen.frame, "apn_picker_custom");

    // Card height is capped at 110 + 276 = 386px (y = 47..433), well within 480px.
    // Title (y=61..87), visible options (y=95..371), and fixed bottom Cancel button (y=379..419) must all render.
    assert!(ink(&screen.frame, (60, 61, 200, 26)) > 40, "missing picker title");
    assert!(ink(&screen.frame, (34, 95, 252, 276)) > 400, "missing picker options");
    assert!(
        ink(&screen.frame, (100, 379, 120, 40)) > 25,
        "missing fixed Cancel button at bottom of capped picker"
    );

    // 10. Vertical drag inside apn-picker scrolls Flickable WITHOUT triggering accidental click
    emitted.borrow_mut().clear();
    drag(&mut screen, (160, 340), (160, 120), 10);
    assert!(
        screen.ui.get_apn_picker(),
        "vertical scroll inside apn-picker must not dismiss picker or trigger option click"
    );
    assert!(
        emitted.borrow().is_empty(),
        "vertical scroll inside apn-picker must suppress click: {:?}",
        emitted.borrow()
    );
    // Scroll further to reach bottom presets
    drag(&mut screen, (160, 340), (160, 120), 10);
    assert!(screen.ui.get_apn_picker());
    assert!(emitted.borrow().is_empty());

    // Tap near bottom of visible list (y = 350): must hit a scrolled-into-view option (index >= 8), not top option!
    tap_at(&mut screen, 160, 350);
    assert!(!screen.ui.get_apn_picker());
    let picked = emitted.borrow_mut().pop();
    assert!(
        matches!(picked, Some((Action::Apn, idx)) if idx >= 8),
        "expected tapping after scrolling to pick a lower option (idx >= 8), got {picked:?}"
    );

    // 11. Re-open picker and verify fixed Cancel button at y=399 closes modal without emitting Action::Apn
    screen.ui.set_apn_picker(true);
    screen.draw(true);
    emitted.borrow_mut().clear();
    tap_at(&mut screen, 160, 399);
    assert!(!screen.ui.get_apn_picker());
    assert!(emitted.borrow().is_empty());
}
