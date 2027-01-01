use super::*;
use crate::config::{WifiBand, WifiBandwidth};
use crate::esim::{NotificationOperation, ProfileClass, ProfileState, SimKind};
use crate::sms::SmsDirection;
use crate::telemetry::*;
use std::io::{BufReader, Cursor};

fn roundtrip(message: IpcMessage) {
    let encoded = message.encode_line().unwrap();
    assert_eq!(encoded.last(), Some(&b'\n'));
    assert_eq!(encoded.iter().filter(|&&b| b == b'\n').count(), 1);
    assert_eq!(IpcMessage::decode_line(&encoded).unwrap(), message);
}

fn request(data: IpcRequest) -> IpcMessage {
    IpcMessage::Request { id: 42, data }
}

#[test]
fn all_requests_roundtrip() {
    use IpcRequest::*;
    let slot = SimSlot::Slot2;
    let iccid = "8986001234567890123";
    for data in [
        GetStatus,
        GetWifiCredentials,
        GetTrafficHistory,
        GetDeviceIdentity,
        BlockWifiClient {
            mac: "02:AA:bb:CC:01:23".into(),
        },
        UnblockWifiClient {
            mac: "02:aa:bb:cc:01:23".into(),
        },
        Subscribe { interval_ms: 1000 },
        RegisterScreen,
        Unsubscribe,
        Redial,
        SetDataRoaming { enabled: true },
        SetDataRoaming { enabled: false },
        SetHighSpeedRail {
            mode: HighSpeedRailMode::Off,
        },
        SetHighSpeedRail {
            mode: HighSpeedRailMode::Auto,
        },
        SetHighSpeedRail {
            mode: HighSpeedRailMode::On,
        },
        SetApn {
            apn: Some("cmnet".into()),
        },
        SetApn { apn: None },
        SetNetworkMode {
            mode: NetworkMode::LteOnly,
        },
        SetNetworkMode {
            mode: NetworkMode::NrOnly,
        },
        SetNetworkMode {
            mode: NetworkMode::Prefer5g,
        },
        LockBands {
            bands: BandSelection {
                lte: vec![3, 8],
                nr: vec![41, 78],
            },
        },
        UnlockBands,
        SetWifiEnabled { enabled: true },
        SetWifiConfig {
            config: WifiConfig::default(),
        },
        SetChargePolicy {
            policy: ChargePolicy::Normal,
        },
        SetChargePolicy {
            policy: ChargePolicy::Limited,
        },
        SetChargePolicy {
            policy: ChargePolicy::Bypass,
        },
        SwapTypecPowerRole { to_source: true },
        SwapTypecPowerRole { to_source: false },
        SetPowerbankEnabled { enabled: true },
        SetPowerbankEnabled { enabled: false },
        SetUsbMode {
            mode: UsbMode::Auto,
        },
        SetUsbMode {
            mode: UsbMode::Charging,
        },
        SetUsbMode {
            mode: UsbMode::Rndis,
        },
        SetUsbMode {
            mode: UsbMode::Debug,
        },
        StartProxy {
            engine: ProxyEngine::Mihomo,
        },
        StartProxy {
            engine: ProxyEngine::SingBox,
        },
        StopProxy,
        SetProxyMode {
            mode: ProxyMode::Direct,
        },
        SetProxyMode {
            mode: ProxyMode::Global,
        },
        SetProxyMode {
            mode: ProxyMode::Rule,
        },
        ListProxyGroups,
        SelectProxyNode {
            group: "🚀 节点选择".into(),
            node: "港 / 1".into(),
        },
        MeasureProxyGroupDelay {
            group: "Auto / HK".into(),
        },
        GetSmsForward,
        SetSmsForward {
            enabled: true,
            sendkey: Some("scx-1234-0123456789ABabcd".into()),
            clear_sendkey: false,
            tags: vec!["短信".into()],
            noip: true,
        },
        TestSmsForward,
        ListSms { slot },
        MarkSmsRead {
            slot,
            ids: vec![123, 0x8000_0007],
        },
        MarkSmsRead { slot, ids: vec![] },
        SendSms {
            message: SendSmsRequest {
                slot,
                to: "+8613800000000".into(),
                text: "你好\n第二行".into(),
            },
        },
        DeleteSms { slot, id: 7 },
        ListSimSlots,
        SwitchSimSlot { slot },
        GetEuiccInfo { slot },
        ListEsimProfiles { slot },
        EnableEsimProfile {
            slot,
            iccid: iccid.into(),
        },
        DisableEsimProfile {
            slot,
            iccid: iccid.into(),
        },
        RenameEsimProfile {
            slot,
            iccid: iccid.into(),
            nickname: "工作".into(),
        },
        DeleteEsimProfile {
            slot,
            iccid: iccid.into(),
        },
        DownloadAndInstallEsimProfile {
            slot,
            activation_code: "LPA:1$smdp.example$case_ID.1:ab$$1".parse().unwrap(),
            confirmation_code: Some("01234".into()),
        },
        ListEsimNotifications { slot },
        ReportEsimNotification { slot, sequence: 5 },
        SwitchToStock,
        Reboot,
        Shutdown,
        SetBrightness { percent: 0 },
        SetScreenPower { on: false },
    ] {
        roundtrip(request(data));
    }
}

fn snapshot() -> Box<TelemetrySnapshot> {
    Box::new(TelemetrySnapshot {
        timestamp_ms: 1_780_000_000_000,
        modem: ModemTelemetry {
            connected: true,
            high_speed_rail_mode: HighSpeedRailMode::Auto,
            high_speed_rail: true,
            hst_detected: true,
            apn: Some("cmnet".into()),
            active_apn_id: Some("sim-1".into()),
            active_apn_name: Some("移动".into()),
            apn_profiles: vec![ApnProfileSummary {
                id: "sim-1".into(),
                name: "移动".into(),
                apn: "cmnet".into(),
            }],
            qos_5qi: Some(8),
            ambr_dl_kbps: Some(500_000),
            ambr_ul_kbps: Some(100_000),
            roaming_enabled: true,
            roaming: Some(false),
            primary: Some(CellTelemetry {
                rat: Some(Rat::NrNsa),
                band: Some(78),
                bandwidth_khz: Some(100_000),
                pci: Some(12),
                arfcn: Some(635334),
                rsrp_dbm_x10: Some(-972),
                rsrq_db_x10: Some(-125),
                sinr_db_x10: Some(105),
                rssi_dbm_x10: Some(-701),
            }),
            ca: vec![CellTelemetry {
                rat: Some(Rat::Lte),
                band: Some(3),
                ..Default::default()
            }],
            carrier: Some("示例运营商".into()),
            plmn: Some("460-01".into()),
            cell_id: Some(0xA12345678),
            tac: Some(0xABCDEF),
            ipv4: Some("192.0.2.123".parse().unwrap()),
            ipv6: Some("2001:db8::1".parse().unwrap()),
            sim_slot: Some(SimSlot::Slot1),
            active_esim_profile: Some("旅行".into()),
        },
        traffic: TrafficTelemetry {
            uplink_bps: 1024,
            downlink_bps: 4_800_000_000,
            uplink_bytes: 55_000,
            downlink_bytes: u64::MAX,
        },
        wifi: WifiTelemetry {
            enabled: true,
            ssid: Some("MU5250".into()),
            band: Some(WifiBand::Ghz5),
            channel: Some(149),
            bandwidth: Some(WifiBandwidth::Eht80),
            blacklist: vec!["02:00:00:00:00:02".into()],
            clients: vec![WifiClient {
                mac: "02:00:00:00:00:01".into(),
                hostname: None,
                ipv4: Some("192.168.0.25".parse().unwrap()),
                ipv6: Vec::new(),
                rssi_dbm: Some(-57),
                connected_secs: Some(600),
            }],
        },
        battery: BatteryTelemetry {
            level_percent: Some(85),
            voltage_mv: Some(4000),
            current_ma: Some(-500),
            power_mw: Some(-2000),
            temperature_mc: Some(30200),
            soh_percent: Some(98),
            policy: Some(ChargePolicy::Normal),
            cycle_count: Some(223),
            typec_attached: true,
            typec_power_role: TypecPowerRole::Sink,
            powerbank_enabled: false,
            usb_attached: true,
            usb_mode: Some(UsbMode::Auto),
        },
        thermal: ThermalTelemetry {
            cpu_mc: Some(49000),
            modem_mc: Some(45000),
            pmic_mc: None,
            battery_mc: Some(30200),
        },
        proxy: ProxyTelemetry {
            running: true,
            configured: true,
            engine: Some(ProxyEngine::SingBox),
            mode: Some(ProxyMode::Rule),
            current_node: Some("node-1".into()),
        },
        system: SystemTelemetry {
            cpu_usage_percent: Some(58),
            cpu_freq_khz: Some(1324800),
            cpu_governor: Some("schedutil".into()),
            data_total_bytes: Some(1 << 34),
            data_used_bytes: Some(1 << 32),
            load_avg_x1000: Some([1000, 250, 125]),
            memory_total_bytes: Some(1 << 30),
            memory_available_bytes: Some(1 << 29),
            uptime_secs: 1234,
            boot_mode: RunningMode::Custom,
        },
    })
}

#[test]
fn modem_settings_wire_format_and_validation() {
    for (data, json) in [
        (
            IpcRequest::SetDataRoaming { enabled: true },
            r#"{"op":"set_data_roaming","enabled":true}"#,
        ),
        (
            IpcRequest::SetHighSpeedRail {
                mode: HighSpeedRailMode::Off,
            },
            r#"{"op":"set_high_speed_rail","mode":"off"}"#,
        ),
        (
            IpcRequest::SetHighSpeedRail {
                mode: HighSpeedRailMode::Auto,
            },
            r#"{"op":"set_high_speed_rail","mode":"auto"}"#,
        ),
        (
            IpcRequest::SetHighSpeedRail {
                mode: HighSpeedRailMode::On,
            },
            r#"{"op":"set_high_speed_rail","mode":"on"}"#,
        ),
        (
            IpcRequest::SetApn { apn: None },
            r#"{"op":"set_apn","apn":null}"#,
        ),
    ] {
        assert_eq!(serde_json::to_string(&data).unwrap(), json);
    }
    let apn = |s: &str| {
        request(IpcRequest::SetApn {
            apn: Some(s.into()),
        })
    };
    for s in ["!", "~", "abc-123.example", &"a".repeat(64)] {
        roundtrip(apn(s));
    }
    for s in [
        "",
        "a b",
        "中文",
        "a\t",
        "\n",
        "\0",
        "\x7f",
        &"x".repeat(65),
    ] {
        let req = apn(s);
        assert!(matches!(req.encode_line(), Err(IpcError::Invalid(_))));
        let line = format!("{}\n", serde_json::to_string(&req).unwrap());
        assert!(matches!(
            IpcMessage::decode_line(line.as_bytes()),
            Err(IpcError::Invalid(_))
        ));
    }
}

#[test]
fn apn_profile_requests_validate_and_roundtrip() {
    use IpcRequest::*;
    let upsert: IpcRequest = serde_json::from_str(
        r#"{"op":"upsert_apn_profile","profile":{"id":"sim-1","name":"旅行","apn":"net","auth":"pap","password":"secret","ip_type":"ipv4"}}"#,
    ).unwrap();
    assert!(matches!(
        &upsert,
        UpsertApnProfile {
            activate: false,
            preserve_password: false,
            ..
        }
    ));
    roundtrip(request(upsert));
    for id in ["", "a b", "../", &"x".repeat(49), "sim-1"] {
        for req in [
            DeleteApnProfile { id: id.into() },
            SelectApnProfile {
                id: Some(id.into()),
            },
            UpsertApnProfile {
                profile: ApnProfile {
                    id: id.into(),
                    name: "旅行".into(),
                    apn: "cmnet".into(),
                    ..Default::default()
                },
                activate: true,
                preserve_password: true,
            },
        ] {
            if id == "sim-1" {
                roundtrip(request(req));
            } else {
                assert!(req.validate().is_err());
            }
        }
    }
    roundtrip(request(SelectApnProfile { id: None }));
}

#[test]
fn old_snapshots_default_missing_fields() {
    let mut value = serde_json::to_value(snapshot()).unwrap();
    let modem = value["modem"].as_object_mut().unwrap();
    for field in [
        "apn",
        "active_apn_id",
        "active_apn_name",
        "apn_profiles",
        "roaming_enabled",
        "high_speed_rail",
        "high_speed_rail_mode",
        "hst_detected",
        "roaming",
        "cell_id",
        "plmn",
        "tac",
    ] {
        modem.remove(field);
    }
    value["modem"]["primary"]
        .as_object_mut()
        .unwrap()
        .remove("rssi_dbm_x10");
    value["wifi"].as_object_mut().unwrap().remove("blacklist");
    value["proxy"].as_object_mut().unwrap().remove("configured");
    let old: TelemetrySnapshot = serde_json::from_value(value).unwrap();
    assert!(old.modem.connected);
    assert_eq!(old.modem.apn, None);
    assert_eq!(old.modem.active_apn_id, None);
    assert_eq!(old.modem.active_apn_name, None);
    assert!(old.modem.apn_profiles.is_empty());
    assert!(!old.modem.roaming_enabled);
    assert!(!old.modem.high_speed_rail);
    assert_eq!(old.modem.high_speed_rail_mode, HighSpeedRailMode::Off);
    assert!(!old.modem.hst_detected);
    assert_eq!(old.modem.roaming, None);
    assert_eq!(old.modem.primary.unwrap().rssi_dbm_x10, None);
    assert_eq!(
        (old.modem.cell_id, old.modem.plmn, old.modem.tac),
        (None, None, None)
    );
    assert!(old.wifi.blacklist.is_empty());
    assert!(old.proxy.running);
    assert!(!old.proxy.configured);
}

#[test]
fn validates_blacklist_mac_on_both_sides_of_the_wire() {
    for mac in [
        "",
        "00:00:00:00:00:00",
        "0a:00:00:00:00:0",
        "aa:bb:cc:dd:ee:ff\n",
        "01-02-03-04-05-06",
        "gg:11:22:33:44:55",
        "11:22:33:44:5:666",
    ] {
        for op in [
            IpcRequest::BlockWifiClient { mac: mac.into() },
            IpcRequest::UnblockWifiClient { mac: mac.into() },
        ] {
            let message = request(op);
            assert!(message.encode_line().is_err());
            let line = format!("{}\n", serde_json::to_string(&message).unwrap());
            assert!(IpcMessage::decode_line(line.as_bytes()).is_err());
        }
    }
}

#[test]
fn all_responses_and_events_roundtrip() {
    let slot = SimSlot::Slot1;
    let iccid = "8986001234567890123";
    let eid = "89049032000000000000000000000001";
    let message = SmsMessage {
        id: 7,
        slot,
        direction: SmsDirection::Incoming,
        number: "+8613800000000".into(),
        text: "带有\r\n换行与 \"引号\"".into(),
        timestamp_ms: None,
        read: false,
    };
    let slots = vec![
        SimSlotInfo {
            slot,
            kind: SimKind::RemovableEuicc,
            active: true,
            iccid: Some(iccid.into()),
            eid: Some(eid.into()),
            msisdn: Some("8617570617877".into()),
        },
        SimSlotInfo {
            slot: SimSlot::Slot2,
            kind: SimKind::EmbeddedEuicc,
            active: false,
            iccid: None,
            eid: None,
            msisdn: None,
        },
    ];
    let notification = EsimNotification {
        sequence: 5,
        operation: NotificationOperation::Enable,
        address: "smdp.example".into(),
        iccid: Some(iccid.into()),
    };
    for data in [
        IpcResponse::Ok,
        IpcResponse::WifiCredentials {
            ssid: "热点".into(),
            passphrase: Some("example-key".into()),
            band: WifiBand::Ghz5,
            channel: 149,
            bandwidth: WifiBandwidth::Eht80,
            enabled: true,
        },
        IpcResponse::TrafficHistory {
            history: TrafficHistory {
                total_rx_bytes: u64::MAX,
                daily: vec![DailyTraffic {
                    date: "2026-01-02".into(),
                    rx_bytes: 123,
                    tx_bytes: 321,
                }],
                ..Default::default()
            },
        },
        IpcResponse::DeviceIdentity {
            identity: DeviceIdentity {
                model: "MU5250".into(),
                ..Default::default()
            },
        },
        IpcResponse::Error {
            code: ErrorCode::Busy,
            message: "UIM 忙".into(),
        },
        IpcResponse::Status {
            snapshot: snapshot(),
        },
        IpcResponse::SmsList {
            messages: vec![message.clone()],
        },
        IpcResponse::SmsSent { id: Some(7) },
        IpcResponse::SmsForward {
            status: SmsForwardStatus {
                enabled: true,
                sendkey_configured: true,
                uid: Some("1234".into()),
                sendkey_masked: Some("scx-1234-****abcd".into()),
                tags: vec!["短信".into()],
                last_ok: Some(false),
                last_error: Some("转发失败".into()),
                last_at_ms: Some(123456),
                ..Default::default()
            },
        },
        IpcResponse::SmsForwardTested {
            pushid: "401".into(),
            message_id: "401".into(),
            request_id: Some("req-1".into()),
        },
        IpcResponse::SimSlots {
            slots: slots.clone(),
        },
        IpcResponse::EuiccInfo {
            info: EuiccInfo {
                slot,
                eid: eid.into(),
                sgp22_version: Some("2.6.1".into()),
                free_nvm_bytes: Some(1024),
            },
        },
        IpcResponse::EsimProfiles {
            slot,
            profiles: vec![EsimProfile {
                iccid: iccid.into(),
                isd_p_aid: "A0000005591010".into(),
                state: ProfileState::Enabled,
                provider: "运营商".into(),
                name: "主卡".into(),
                nickname: Some("工作".into()),
                class: ProfileClass::Operational,
            }],
        },
        IpcResponse::EsimInstalled {
            slot,
            iccid: iccid.into(),
        },
        IpcResponse::EsimNotifications {
            slot,
            notifications: vec![notification.clone()],
        },
        IpcResponse::ProxyGroups {
            groups: vec![ProxyGroupInfo {
                name: "🚀 节点选择".into(),
                kind: "Selector".into(),
                selectable: true,
                now: Some("港 / 1".into()),
                nodes: vec![
                    ProxyNodeItem {
                        name: "港 / 1".into(),
                        kind: "Shadowsocks".into(),
                        delay_ms: Some(42),
                    },
                    ProxyNodeItem {
                        name: "DIRECT".into(),
                        kind: "Direct".into(),
                        delay_ms: None,
                    },
                ],
            }],
        },
        IpcResponse::ProxyGroupDelays {
            group: "Auto / HK".into(),
            delays: vec![("NodeA".into(), 88), ("港 / 1".into(), 123)],
        },
    ] {
        roundtrip(IpcMessage::Response { id: 17, data });
    }
    for data in [
        IpcEvent::ScreenControl {
            brightness_percent: Some(65),
            power_on: Some(true),
        },
        IpcEvent::Telemetry {
            snapshot: snapshot(),
        },
        IpcEvent::SmsReceived { message },
        IpcEvent::SmsRead {
            slot,
            ids: vec![7, 1 << 31],
        },
        IpcEvent::SmsRead { slot, ids: vec![] },
        IpcEvent::SimSlotsChanged { slots },
        IpcEvent::EsimProfilesChanged { slot },
        IpcEvent::EsimNotificationPending { slot, notification },
        IpcEvent::EsimDownloadProgress {
            request_id: 42,
            slot,
            stage: DownloadStage::Installing,
        },
        IpcEvent::StockFallback {
            reason: "watchdog".into(),
        },
    ] {
        roundtrip(IpcMessage::Event { data });
    }
}

#[test]
fn wire_format_is_stable_across_partial_reads_and_adjacent_frames() {
    let first = request(IpcRequest::SetChargePolicy {
        policy: ChargePolicy::Bypass,
    });
    let second = IpcMessage::Response {
        id: 42,
        data: IpcResponse::Ok,
    };
    let encoded = first.encode_line().unwrap();
    assert_eq!(
        encoded,
        b"{\"type\":\"request\",\"id\":42,\"data\":{\"op\":\"set_charge_policy\",\"policy\":2}}\n"
    );
    let stream = [
        encoded,
        b"{\"type\":\"response\",\"id\":42,\"data\":{\"result\":\"ok\"}}\r\n".to_vec(),
    ]
    .concat();
    let mut reader = BufReader::with_capacity(3, Cursor::new(stream));
    assert_eq!(IpcMessage::read_from(&mut reader).unwrap(), Some(first));
    assert_eq!(IpcMessage::read_from(&mut reader).unwrap(), Some(second));
    assert_eq!(IpcMessage::read_from(&mut reader).unwrap(), None);
}

#[test]
fn malformed_lines_and_out_of_range_requests_are_rejected() {
    for line in [
        "",
        "\n",
        "{}\n",
        "{\n}\n",
        "{}\r{}\n",
        "{",
        "null\n",
        "{\"type\":\"request\"}\n",
    ] {
        assert!(
            IpcMessage::decode_line(line.as_bytes()).is_err(),
            "{line:?}"
        );
    }
    for op in [
        r#"{"op":"unknown"}"#,
        r#"{"op":"subscribe","interval_ms":0}"#,
        r#"{"op":"set_brightness","percent":101}"#,
        r#"{"op":"set_charge_policy","policy":3}"#,
        r#"{"op":"set_charge_policy","policy":1,"unexpected":0}"#,
        r#"{"op":"switch_sim_slot","slot":3}"#,
        r#"{"op":"lock_bands","bands":{}}"#,
        r#"{"op":"set_wifi_config","config":{"channel":0}}"#,
        r#"{"op":"download_and_install_esim_profile","slot":1,"activation_code":"LPA:1$bad$AB"}"#,
        r#"{"op":"download_and_install_esim_profile","slot":1,"activation_code":"LPA:1$smdp.example$AB$$1"}"#,
    ] {
        let line = format!("{{\"type\":\"request\",\"id\":7,\"data\":{op}}}\n");
        assert!(IpcMessage::decode_line(line.as_bytes()).is_err(), "{op}");
    }
    assert!(request(IpcRequest::SetBrightness { percent: 101 })
        .encode_line()
        .is_err());
}

#[test]
fn enforces_frame_limit_before_reading_an_unbounded_line() {
    let mut reader = Cursor::new(vec![b' '; MAX_FRAME_BYTES * 2]);
    assert!(matches!(
        IpcMessage::read_from(&mut reader),
        Err(IpcError::TooLarge)
    ));
    assert_eq!(reader.position(), (MAX_FRAME_BYTES + 1) as u64);
    let oversized = request(IpcRequest::SendSms {
        message: SendSmsRequest {
            slot: SimSlot::Slot1,
            to: "+123".into(),
            text: "a".repeat(MAX_FRAME_BYTES),
        },
    });
    assert!(matches!(oversized.encode_line(), Err(IpcError::TooLarge)));
    let mut exact = request(IpcRequest::Redial).encode_line().unwrap();
    exact.pop();
    exact.resize(MAX_FRAME_BYTES - 1, b' ');
    exact.push(b'\n');
    assert_eq!(
        IpcMessage::decode_line(&exact).unwrap(),
        request(IpcRequest::Redial)
    );
    assert!(matches!(
        IpcMessage::read_from(&mut Cursor::new(b"{}")),
        Err(IpcError::Framing)
    ));
}

#[test]
fn documented_ndjson_examples_are_valid_messages() {
    for markdown in [
        include_str!("../../../../README.md"),
        include_str!("../../../../docs/ARCHITECTURE.md"),
    ] {
        let mut count = 0;
        for block in markdown.split("```jsonl\n").skip(1) {
            let (lines, _) = block.split_once("```").unwrap();
            let mut reader = Cursor::new(lines);
            while let Some(message) = IpcMessage::read_from(&mut reader).unwrap() {
                roundtrip(message);
                count += 1;
            }
        }
        assert!(count > 0);
    }
}

#[test]
fn older_power_and_system_snapshots_default_new_fields() {
    let battery: BatteryTelemetry = serde_json::from_str(r#"{"level_percent":82}"#).unwrap();
    assert_eq!(
        battery,
        BatteryTelemetry {
            level_percent: Some(82),
            ..Default::default()
        }
    );
    let system: SystemTelemetry =
        serde_json::from_str(r#"{"boot_mode":"custom","uptime_secs":42}"#).unwrap();
    assert_eq!(
        system,
        SystemTelemetry {
            boot_mode: RunningMode::Custom,
            uptime_secs: 42,
            ..Default::default()
        }
    );
}

#[test]
fn sim_slot_info_msisdn_serializes_and_defaults_when_missing() {
    let with_msisdn = SimSlotInfo {
        slot: SimSlot::Slot1,
        kind: SimKind::Uicc,
        active: true,
        iccid: Some("89860123456789080001".into()),
        eid: None,
        msisdn: Some("8617570617877".into()),
    };
    let json = serde_json::to_string(&with_msisdn).unwrap();
    assert!(json.contains(r#""msisdn":"8617570617877""#));
    assert_eq!(
        serde_json::from_str::<SimSlotInfo>(&json).unwrap(),
        with_msisdn
    );

    let legacy_json =
        r#"{"slot":1,"kind":"uicc","active":true,"iccid":"89860123456789080001","eid":null}"#;
    let decoded: SimSlotInfo = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(decoded.msisdn, None);
    assert_eq!(decoded.slot, SimSlot::Slot1);
    assert_eq!(decoded.iccid.as_deref(), Some("89860123456789080001"));
}

#[test]
fn proxy_group_requests_and_defaults_validate_boundaries() {
    let node: ProxyNodeItem = serde_json::from_str(r#"{"name":"NodeA"}"#).unwrap();
    assert_eq!(
        node,
        ProxyNodeItem {
            name: "NodeA".into(),
            kind: String::new(),
            delay_ms: None,
        }
    );
    for (data, json) in [
        (IpcRequest::ListProxyGroups, r#"{"op":"list_proxy_groups"}"#),
        (
            IpcRequest::SelectProxyNode {
                group: "🚀 节点选择".into(),
                node: "港 / 1".into(),
            },
            r#"{"op":"select_proxy_node","group":"🚀 节点选择","node":"港 / 1"}"#,
        ),
        (
            IpcRequest::MeasureProxyGroupDelay {
                group: "Auto / HK".into(),
            },
            r#"{"op":"measure_proxy_group_delay","group":"Auto / HK"}"#,
        ),
    ] {
        assert_eq!(serde_json::to_string(&data).unwrap(), json);
        roundtrip(request(data));
    }
    for invalid in ["", ".", ".."] {
        for op in [
            IpcRequest::SelectProxyNode {
                group: invalid.into(),
                node: "NodeA".into(),
            },
            IpcRequest::SelectProxyNode {
                group: "Proxy".into(),
                node: invalid.into(),
            },
            IpcRequest::MeasureProxyGroupDelay {
                group: invalid.into(),
            },
        ] {
            let msg = request(op);
            assert!(matches!(msg.encode_line(), Err(IpcError::Invalid(_))));
            let line = format!("{}\n", serde_json::to_string(&msg).unwrap());
            assert!(matches!(
                IpcMessage::decode_line(line.as_bytes()),
                Err(IpcError::Invalid(_))
            ));
        }
    }
}
