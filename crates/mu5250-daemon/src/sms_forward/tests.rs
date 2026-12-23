use super::*;
use crate::modem::sms_tests::{inbox, list, mock_inbox, modify};
use crate::{http, AppConfig, IpcEvent, IpcRequest, Mode};
use axum::{routing::post, Json, Router};
use mu5250_proto::esim::SimSlot;
use serde_json::json;
use std::sync::Arc;
use tokio::net::TcpListener;

const KEY: &str = "scx-1234-0123456789ABabcd";

async fn serve(routes: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    format!("http://{addr}")
}

type Calls = Arc<Mutex<Vec<(Instant, Value)>>>;

async fn fixture(mode: Mode, codes: &[u16]) -> (tempfile::TempDir, App, Calls) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.sms_forward.enabled = true;
    config.sms_forward.sendkey = Some(KEY.into());
    let app = App::new(mode, dir.path().join("config.toml"), config).unwrap();
    app.snapshot
        .send_modify(|s| s.modem.carrier = Some("测试运营商".into()));
    let calls = Calls::default();
    let log = calls.clone();
    let codes = codes.to_vec();
    let routes = Router::new().route(
        "/v1/send",
        post(move |headers: header::HeaderMap, Json(body): Json<Value>| {
            let mut calls = log.lock().unwrap();
            let code = codes.get(calls.len()).copied().unwrap_or(500);
            assert!(headers[header::AUTHORIZATION] == format!("Bearer {KEY}"));
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
            assert_eq!(headers[header::USER_AGENT], "mu5250-spring/0.1");
            assert!(!body.to_string().contains(KEY));
            calls.push((Instant::now(), body));
            let request_id = format!("request-{}", calls.len());
            let reply = if code == 200 {
                json!({"pushid":"401","message_id":"402"})
            } else {
                json!({"code":"failed","error":format!("拒绝 Bearer {KEY}")})
            };
            async move {
                (
                    StatusCode::from_u16(code).unwrap(),
                    [("X-Request-ID", request_id), ("Retry-After", "1".into())],
                    Json(reply),
                )
            }
        }),
    );
    assert_eq!(
        app.sms_forward.endpoint("1234"),
        "https://1234.max.ft07.com/v1/send"
    );
    app.sms_forward.base_url.set(serve(routes).await).unwrap();
    (dir, app, calls)
}

fn message() -> SmsMessage {
    SmsMessage {
        id: 7,
        slot: SimSlot::Slot2,
        direction: SmsDirection::Incoming,
        number: "10086".into(),
        text: "消息".into(),
        timestamp_ms: Some(0),
        read: false,
    }
}

#[tokio::test]
async fn broadcast_is_immediate_and_forwarding_is_deduplicated_in_both_modes() {
    for mode in [Mode::Monitor, Mode::Takeover] {
        let (_dir, mut app, calls) = fixture(mode, &[200]).await;
        let mut sms = message();
        let mut io = mock_inbox(&mut app, sms.slot);
        sms.number = "号".repeat(120);
        sms.text = format!("预览\r\n  <b>文本</b>\t{}", "📨".repeat(12000));
        let mut events = app.events.subscribe();
        app.config.send_modify(|c| c.sms_forward.enabled = false);
        app.received_sms(message());
        app.config.send_modify(|c| {
            let cfg = &mut c.sms_forward;
            cfg.enabled = true;
            cfg.noip = true;
            cfg.tags = vec![
                " ".into(),
                " A ".into(),
                "A".into(),
                "推".repeat(40),
                "推".repeat(33),
            ];
            cfg.tags.extend((1..15).map(|n| n.to_string()));
        });
        app.received_sms(SmsMessage {
            direction: SmsDirection::Outgoing,
            ..message()
        });
        for _ in 0..2 {
            app.received_sms(sms.clone());
        }
        for _ in 0..4 {
            assert!(matches!(
                events.try_recv(),
                Ok(IpcEvent::SmsReceived { .. })
            ));
        }
        assert!(calls.lock().unwrap().is_empty());
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            IpcEvent::SmsRead {
                slot: sms.slot,
                ids: vec![sms.id]
            }
        );
        assert!(events.is_empty());
        // 直传短信与存储中的另一条短信同号，后者应保持未读。
        tokio::time::timeout(Duration::from_secs(3), async {
            inbox(&mut io).await;
            let messages = list(&app, &mut io, sms.slot).await;
            assert!(!messages.iter().find(|m| m.id == sms.id).unwrap().read);
        })
        .await
        .unwrap();
        let status = app.forward_status();
        assert_eq!(status.last_ok, Some(true));
        assert_eq!(status.last_pushid.as_deref(), Some("401"));
        assert_eq!(status.last_request_id.as_deref(), Some("request-1"));
        assert!(status.last_at_ms.unwrap() > 0);
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 1);
        let body = &log[0].1;
        let title = body["title"].as_str().unwrap();
        assert!(title.starts_with("短信 · 号"));
        assert_eq!(title.chars().count(), 100);
        let short = body["short"].as_str().unwrap();
        assert!(short.starts_with("预览 <b>文本</b> 📨"));
        assert_eq!(short.chars().count(), 200);
        let desp = body["desp"].as_str().unwrap();
        assert!((32765..=32768).contains(&desp.len()));
        assert!(!desp.contains('<'));
        for part in [
            "发件人",
            "SIM 2",
            "测试运营商",
            "当地时间",
            "---",
            "&lt;b&gt;文本",
            "📨",
        ] {
            assert!(desp.contains(part));
        }
        assert_eq!(
            body["tags"],
            json!(["A", "推".repeat(32), "1", "2", "3", "4", "5", "6", "7", "8"])
        );
        assert_eq!(body["noip"], true);
    }
}

#[tokio::test]
async fn accepted_sms_is_read_even_when_wms_rejects_tags_or_is_unavailable() {
    let slot = SimSlot::Slot2;
    for available in [true, false] {
        let (dir, mut app, _) = fixture(Mode::Monitor, &[200]).await;
        let mut io = mock_inbox(&mut app, slot);
        let sms = list(&app, &mut io, slot)
            .await
            .into_iter()
            .find(|m| m.id == 7)
            .unwrap();
        assert!(!sms.read);
        if !available {
            // 转发期间切卡，原卡槽的 WMS 已经无法连接。
            io = mock_inbox(&mut app, SimSlot::Slot1);
        }
        let mut events = app.events.subscribe();
        app.received_sms(sms.clone());
        assert!(matches!(
            events.try_recv(),
            Ok(IpcEvent::SmsReceived { .. })
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!(
                events.recv().await.unwrap(),
                IpcEvent::SmsRead {
                    slot,
                    ids: vec![sms.id]
                }
            );
            assert!(dir.path().join("state/sms_read.json").is_file());
            if available {
                inbox(&mut io).await;
                modify(&mut io, 0, 7, true).await;
                modify(&mut io, 1, 11, true).await;
            }
        })
        .await
        .unwrap();
        let mut restarted =
            App::new(Mode::Monitor, app.path.clone(), AppConfig::default()).unwrap();
        let mut io = mock_inbox(&mut restarted, slot);
        let messages = list(&restarted, &mut io, slot).await;
        assert!(messages.iter().find(|m| m.id == sms.id).unwrap().read);
        assert!(!messages.iter().find(|m| m.id == 6).unwrap().read);
    }
}

#[tokio::test]
async fn disabled_or_failed_forwarding_preserves_unread_sms() {
    let slot = SimSlot::Slot2;
    for (enabled, code, attempts) in [
        (false, 200, 0),
        (true, 401, 1),
        (true, 500, 3),
        (true, 429, 3),
    ] {
        let (dir, mut app, calls) = fixture(Mode::Monitor, &[code; 3]).await;
        let mut io = mock_inbox(&mut app, slot);
        app.config.send_modify(|c| c.sms_forward.enabled = enabled);
        let mut events = app.events.subscribe();
        let sms = list(&app, &mut io, slot)
            .await
            .into_iter()
            .find(|m| m.id == 7)
            .unwrap();
        assert!(!sms.read);
        app.received_sms(sms.clone());
        assert!(matches!(
            events.try_recv(),
            Ok(IpcEvent::SmsReceived { .. })
        ));
        if enabled {
            tokio::time::timeout(Duration::from_secs(12), async {
                while app.forward_status().last_ok.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(app.forward_status().last_ok, Some(false));
        }
        assert!(list(&app, &mut io, slot).await.contains(&sms));
        assert_eq!(calls.lock().unwrap().len(), attempts);
        assert!(!dir.path().join("state/sms_read.json").exists());
        assert!(events.is_empty());
    }
}

#[test]
fn empty_sender_optional_fields_and_retry_limits() {
    let config = SmsForwardConfig {
        tags: vec![],
        ..Default::default()
    };
    let sms = SmsMessage {
        number: String::new(),
        ..message()
    };
    let body = serde_json::to_value(Push::sms(&config, &sms, "移动")).unwrap();
    assert_eq!(body["title"], "收到新短信");
    assert!(body.get("noip").is_none() && body.get("tags").is_none());
    let mut headers = header::HeaderMap::new();
    for (input, expected) in [("0", 1), ("bad", 1), ("50", 50), ("999", 60)] {
        headers.insert(header::RETRY_AFTER, input.parse().unwrap());
        assert_eq!(retry_after(&headers), expected);
    }
}

#[tokio::test]
async fn rate_limit_stops_after_two_retries() {
    let (_dir, app, calls) = fixture(Mode::Monitor, &[429, 429, 429, 200]).await;
    let response = app.dispatch(1, IpcRequest::TestSmsForward).await;
    assert!(matches!(response, IpcResponse::Error { .. }));
    let status = app.forward_status();
    assert_eq!(status.last_ok, Some(false));
    assert_eq!(status.last_request_id.as_deref(), Some("request-3"));
    assert!(status.last_error.unwrap().contains("429"));
    let log = calls.lock().unwrap();
    assert_eq!(log.len(), 3);
    for pair in log.windows(2) {
        assert!(pair[1].0.duration_since(pair[0].0) >= Duration::from_secs(1));
    }
}

#[tokio::test]
async fn server_errors_back_off_and_recover() {
    let (_dir, app, calls) = fixture(Mode::Monitor, &[500, 503, 200]).await;
    assert_eq!(
        app.dispatch(1, IpcRequest::TestSmsForward).await,
        IpcResponse::SmsForwardTested {
            pushid: "401".into(),
            message_id: "402".into(),
            request_id: Some("request-3".into()),
        }
    );
    let log = calls.lock().unwrap();
    assert_eq!(log.len(), 3);
    assert!(log[1].0.duration_since(log[0].0) >= Duration::from_secs(2));
    assert!(log[2].0.duration_since(log[1].0) >= Duration::from_secs(6));
}

#[tokio::test]
async fn permanent_errors_do_not_retry_or_echo_key() {
    let (_dir, app, calls) = fixture(Mode::Monitor, &[400, 401, 403]).await;
    for (n, code) in [400, 401, 403].into_iter().enumerate() {
        let response = app.dispatch(1, IpcRequest::TestSmsForward).await;
        assert!(!format!("{response:?}").contains(KEY));
        let IpcResponse::Error { message, .. } = response else {
            panic!()
        };
        assert_eq!(calls.lock().unwrap().len(), n + 1);
        for part in [
            &code.to_string(),
            "failed",
            "拒绝",
            &format!("request-{}", n + 1),
        ] {
            assert!(message.contains(part));
        }
        let status = app.dispatch(2, IpcRequest::GetSmsForward).await;
        assert!(!serde_json::to_string(&status).unwrap().contains(KEY));
        assert!(
            matches!(status, IpcResponse::SmsForward { status } if status.last_error == Some(message))
        );
    }
}

async fn checked(request: reqwest::RequestBuilder, expected_status: u16) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(!text.contains(KEY));
    assert_eq!(status, expected_status, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn http_auth_config_persistence_redaction_and_test_in_both_modes() {
    for mode in [Mode::Monitor, Mode::Takeover] {
        let (_dir, app, calls) = fixture(mode, &[200, 401]).await;
        let reset = IpcRequest::SetSmsForward {
            enabled: false,
            sendkey: None,
            clear_sendkey: true,
            tags: vec![],
            noip: false,
        };
        assert!(
            matches!(app.dispatch(1, reset).await, IpcResponse::SmsForward { status } if !status.sendkey_configured)
        );
        let base = serve(http::router(app.clone())).await;
        let url = format!("{base}/api/sms/forward");
        let test_url = format!("{url}/test");
        let config_url = format!("{base}/api/config");
        let client = Client::builder().no_proxy().build().unwrap();
        for request in [
            client.get(&url),
            client.put(&url),
            client.post(&test_url),
            client.get(&config_url),
        ] {
            checked(request, 401).await;
        }
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let put = |body: Value| client.put(&url).bearer_auth(&token).json(&body);
        let get = |url: &str| client.get(url).bearer_auth(&token);
        let test = || client.post(&test_url).bearer_auth(&token);
        checked(test(), 400).await;
        checked(put(json!({"enabled":true})), 400).await;
        checked(
            put(json!({"enabled":false,"sendkey":format!("{KEY}+")})),
            400,
        )
        .await;
        checked(put(json!({"enabled":false,"sendkey":KEY,"noip":KEY})), 400).await;
        assert!(calls.lock().unwrap().is_empty());
        let saved = checked(
            put(json!({"enabled":true,"sendkey":KEY,"tags":[" A ","A"],"noip":true})),
            200,
        )
        .await;
        assert_eq!(saved["ok"], true);
        let status = &saved["forward"];
        assert_eq!(status["sendkey_configured"], true);
        assert_eq!(status["sendkey_masked"], "scx-1234-****abcd");
        assert_eq!(status["uid"], "1234");
        assert_eq!(status["tags"], json!(["A"]));
        assert_eq!(checked(get(&url), 200).await["forward"], *status);
        let mut public = checked(get(&config_url), 200).await;
        assert!(public["sms_forward"]["sendkey"].is_null());
        for _ in 0..2 {
            public["screen"]["timeout_secs"] =
                json!(public["screen"]["timeout_secs"].as_u64().unwrap() + 1);
            checked(
                client.put(&config_url).bearer_auth(&token).json(&public),
                200,
            )
            .await;
            assert_eq!(checked(get(&url), 200).await["forward"], *status);
            public.as_object_mut().unwrap().remove("sms_forward");
        }
        checked(put(json!({"enabled":true, "clear_sendkey":true})), 400).await;
        for body in [
            json!({"enabled":true,"sendkey":""}),
            json!({"enabled":false}),
        ] {
            let result = checked(put(body), 200).await;
            assert_eq!(result["forward"]["noip"], true);
            assert_eq!(result["forward"]["tags"], json!(["A"]));
            assert!(AppConfig::load(&app.path).unwrap().sms_forward.key() == Some(KEY));
        }
        assert_eq!(
            checked(test(), 200).await,
            json!({"ok":true,"pushid":"401","message_id":"402","request_id":"request-1"})
        );
        let body = calls.lock().unwrap()[0].1.clone();
        assert_eq!(body["title"], "MU5250 短信转发测试");
        for item in ["MU5250", "测试运营商", "当地时间"] {
            assert!(body["desp"].as_str().unwrap().contains(item));
        }
        checked(test(), 502).await;
        let failed = checked(get(&url), 200).await;
        assert_eq!(failed["forward"]["last_ok"], false);
        assert_eq!(failed["forward"]["last_request_id"], "request-2");
        assert!(failed["forward"]["last_pushid"].is_null());
        let cleared = checked(put(json!({"enabled":false,"clear_sendkey":true})), 200).await;
        assert_eq!(cleared["forward"]["sendkey_configured"], false);
        assert!(AppConfig::load(&app.path)
            .unwrap()
            .sms_forward
            .sendkey
            .is_none());
    }
}

#[tokio::test]
async fn disconnected_request_retries_and_success_fields_are_redacted() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let forwarder = ServerChanForwarder::new().unwrap();
    forwarder
        .base_url
        .set(format!("http://{}", listener.local_addr().unwrap()))
        .unwrap();
    let routes = Router::new().route(
        "/v1/send",
        post(async || {
            (
                [("X-Request-ID", KEY)],
                Json(json!({"pushid":KEY,"message_id":KEY})),
            )
        }),
    );
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(stream);
        axum::serve(listener, routes).await.unwrap();
    });
    let config = SmsForwardConfig {
        sendkey: Some(KEY.into()),
        ..Default::default()
    };
    let started = Instant::now();
    let delivery = forwarder
        .send(&config, Push::sms(&config, &message(), "移动"))
        .await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    let receipt = delivery.result.unwrap();
    for value in [
        delivery.request_id.unwrap(),
        receipt.pushid,
        receipt.message_id,
    ] {
        assert!(!value.contains(KEY));
    }
    assert!(!format!("{:?}", forwarder.status(&config)).contains(KEY));
}
