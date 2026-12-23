use super::*;
use crate::{http, ipc, Action, App, AppConfig, IpcRequest, IpcResponse, Mode};
use axum::body::{to_bytes, Body};
use mu5250_qmi::{codec::TlvBuilder, mock::Mock};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};
use tower::ServiceExt;

fn app_with_inbox(dir: &Path, slot: SimSlot) -> (App, Mock) {
    let mut app = App::new(Mode::Monitor, dir.join("config.toml"), AppConfig::default()).unwrap();
    let io = mock_inbox(&mut app, slot);
    (app, io)
}

pub(crate) fn mock_inbox(app: &mut App, slot: SimSlot) -> Mock {
    let (wms, io) = Mock::pair();
    Arc::get_mut(&mut app.0).unwrap().sms.mock = Some((slot, wms));
    app.snapshot.send_modify(|s| s.modem.sim_slot = Some(slot));
    io
}

#[tokio::test]
async fn state_keeps_latest_marks_and_distinguishes_reused_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/sms_read.json");
    let sms = Sms::open(path.clone()).unwrap();
    let mut msg = SmsMessage {
        id: 0,
        slot: SimSlot::Slot1,
        direction: SmsDirection::Incoming,
        number: "10086".into(),
        text: "原短信".into(),
        timestamp_ms: None,
        read: false,
    };
    sms.update(|read| {
        for id in 0..=MAX_MARKS as u32 {
            msg.id = id;
            read.push(ReadMark::new(&msg).unwrap());
        }
    })
    .await
    .unwrap();
    let reopened = Sms::open(path).unwrap();
    let read = reopened.read.lock().await;
    assert_eq!(read.len(), MAX_MARKS);
    assert_eq!(read[0].id, 1);
    assert!(read.contains(&ReadMark::new(&msg).unwrap()));
    msg.text = "新短信".into();
    assert!(!read.contains(&ReadMark::new(&msg).unwrap()));
}

// 每次读取均返回原始标签。长短信 AB 的两片分别存在 UIM 和 NV。
pub(crate) async fn inbox(io: &mut Mock) {
    for (storage, parts) in [
        (
            0,
            &[
                (7u32, 1, "0040028121000842101000000023080500032A02010041"),
                (6, 1, "0000028121000842101000000023020043"),
                (8, 0, "0000028121000842101000000023020044"),
                (9, 1, "0001000281210008020045"),
            ][..],
        ),
        (
            1,
            &[(11, 1, "0040028121000842101000000023080500032A02020042")][..],
        ),
    ] {
        let mut list = (parts.len() as u32).to_le_bytes().to_vec();
        for &(index, tag, _) in parts {
            list.extend(index.to_le_bytes());
            list.push(tag);
        }
        let req = io.reply(0x31, TlvBuilder::new().put(1, list)).await;
        assert_eq!(req.tlvs.u8(1).unwrap(), storage);
        for &(_, tag, pdu) in parts {
            let data = hex::decode(pdu).unwrap();
            let mut raw = vec![tag, 6];
            raw.extend((data.len() as u16).to_le_bytes());
            raw.extend(data);
            io.reply(0x22, TlvBuilder::new().put(1, raw)).await;
        }
    }
}

pub(crate) async fn modify(io: &mut Mock, storage: u8, index: u8, rejected: bool) {
    let req = io.next().await;
    assert_eq!(req.msg_id, 0x25);
    assert_eq!(req.tlvs.require(1).unwrap(), [storage, index, 0, 0, 0, 0]);
    if rejected {
        io.emit(
            2,
            req.txn_id,
            req.msg_id,
            TlvBuilder::new().put(2, [1, 0, 94, 0]),
        );
    } else {
        io.ok(&req, TlvBuilder::new());
    }
}

pub(crate) async fn list(app: &App, io: &mut Mock, slot: SimSlot) -> Vec<SmsMessage> {
    let (response, ()) = tokio::join!(app.dispatch(2, IpcRequest::ListSms { slot }), inbox(io));
    let IpcResponse::SmsList { messages } = response else {
        panic!("{response:?}")
    };
    messages
}

async fn check_list(app: &App, io: &mut Mock, slot: SimSlot, long: bool, single: bool) {
    let messages = list(app, io, slot).await;
    assert_eq!(messages.len(), 4);
    let get = |id| messages.iter().find(|m| m.id == id).unwrap();
    assert_eq!(get(7).text, "AB");
    assert_eq!(get(7).read, long);
    assert_eq!(get(6).read, single);
    assert!(get(8).read);
    assert!(!get(9).read);
}

#[tokio::test]
async fn ipc_marks_all_parts_and_keeps_rejected_tags_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let slot = SimSlot::Slot1;
    let (app, mut io) = app_with_inbox(dir.path(), slot);
    let mut events = app.events.subscribe();
    let path = dir.path().join("ipc.sock");
    let service = tokio::spawn(ipc::serve(ipc::bind(&path).unwrap(), app.clone()));
    let request = tokio::task::spawn_blocking(move || {
        ipc::request(&path, IpcRequest::MarkSmsRead { slot, ids: vec![7] }).unwrap()
    });
    let (response, ()) = tokio::join!(request, async {
        inbox(&mut io).await;
        modify(&mut io, 0, 7, true).await;
        modify(&mut io, 1, 11, false).await;
    });
    assert_eq!(response.unwrap(), IpcResponse::Ok);
    assert_eq!(
        events.try_recv().unwrap(),
        IpcEvent::SmsRead { slot, ids: vec![7] }
    );
    check_list(&app, &mut io, slot, true, false).await;
    app.request_exit(Action::Exit);
    service.await.unwrap().unwrap();
    drop(app);

    let (other, mut other_io) = app_with_inbox(dir.path(), SimSlot::Slot2);
    check_list(&other, &mut other_io, SimSlot::Slot2, false, false).await;
    let (app, mut io) = app_with_inbox(dir.path(), slot);
    let mut events = app.events.subscribe();
    check_list(&app, &mut io, slot, true, false).await;
    let (response, ()) = tokio::join!(
        app.dispatch(3, IpcRequest::MarkSmsRead { slot, ids: vec![] }),
        async {
            inbox(&mut io).await;
            modify(&mut io, 0, 6, true).await;
        }
    );
    assert_eq!(response, IpcResponse::Ok);
    assert_eq!(
        events.try_recv().unwrap(),
        IpcEvent::SmsRead { slot, ids: vec![] }
    );
    check_list(&app, &mut io, slot, true, true).await;

    let (response, ()) = tokio::join!(
        app.dispatch(4, IpcRequest::DeleteSms { slot, id: 7 }),
        async {
            inbox(&mut io).await;
            for (storage, index) in [(1, 11), (0, 7)] {
                let req = io.reply(0x24, TlvBuilder::new()).await;
                assert_eq!(req.tlvs.u8(1).unwrap(), storage);
                assert_eq!(req.tlvs.u32(0x10).unwrap(), index);
            }
        }
    );
    assert_eq!(response, IpcResponse::Ok);
    let (restarted, mut io) = app_with_inbox(dir.path(), slot);
    check_list(&restarted, &mut io, slot, false, true).await;
}

#[tokio::test]
async fn http_mark_read_requires_login_and_defaults_to_active_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let slot = SimSlot::Slot2;
    let (app, mut io) = app_with_inbox(dir.path(), slot);
    let token = app.auth.login("mu5250".into()).await.unwrap();
    let routes = http::router(app.clone());
    let post = |body: Value, authenticated: bool| {
        let mut request = axum::extract::Request::builder()
            .method("POST")
            .uri("/api/sms/read")
            .header("host", "localhost");
        if authenticated {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        routes
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
    };
    assert_eq!(post(json!({}), false).await.unwrap().status(), 401);
    assert_eq!(
        post(json!({"ids": null}), true).await.unwrap().status(),
        400
    );
    for body in [json!({"slot": 2, "ids": [6]}), json!({})] {
        let all = body.get("ids").is_none();
        let (response, ()) = tokio::join!(post(body, true), async {
            inbox(&mut io).await;
            if all {
                modify(&mut io, 0, 7, false).await;
                modify(&mut io, 1, 11, false).await;
            } else {
                modify(&mut io, 0, 6, false).await;
            }
        });
        let response = response.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"ok": true})
        );
        check_list(&app, &mut io, slot, all, true).await;
    }
}
