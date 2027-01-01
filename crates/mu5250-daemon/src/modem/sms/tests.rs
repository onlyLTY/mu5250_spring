use super::*;
use crate::{http, ipc, Action, App, AppConfig, IpcRequest, IpcResponse, Mode};
use axum::body::{to_bytes, Body};
use mu5250_qmi::{codec::TlvBuilder, mock::Mock};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};
use tower::ServiceExt;

pub(crate) struct Inbox {
    io: Mock,
    takeover: bool,
}

impl std::ops::Deref for Inbox {
    type Target = Mock;
    fn deref(&self) -> &Mock {
        &self.io
    }
}

impl std::ops::DerefMut for Inbox {
    fn deref_mut(&mut self) -> &mut Mock {
        &mut self.io
    }
}

fn app_with_inbox(dir: &Path, slot: SimSlot) -> (App, Inbox) {
    let mut app = App::new(Mode::Monitor, dir.join("config.toml"), AppConfig::default()).unwrap();
    let io = mock_inbox(&mut app, slot);
    (app, io)
}

pub(crate) fn mock_inbox(app: &mut App, slot: SimSlot) -> Inbox {
    let takeover = app.takeover();
    if takeover {
        // 转发测试故意让直传事务号 7 与另一条收件的本地 ID 相同。
        Arc::get_mut(&mut app.0)
            .unwrap()
            .sms
            .store
            .get_mut()
            .next_id = 7;
    }
    Inbox {
        io: attach_wms(app, slot),
        takeover,
    }
}

fn attach_wms(app: &mut App, slot: SimSlot) -> Mock {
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
pub(crate) async fn inbox(io: &mut Inbox) {
    if io.takeover {
        // 转发标已读无需再向基带查询。
        assert_idle(io).await;
    } else {
        reply_inbox(io).await;
    }
}

async fn reply_inbox(io: &mut Mock) {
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
    assert_eq!(req.msg_id, 0x23);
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
    let (response, ()) = tokio::join!(app.dispatch(2, IpcRequest::ListSms { slot }), async {
        reply_inbox(io).await;
        if app.takeover() {
            for _ in 0..5 {
                io.reply(0x24, TlvBuilder::new()).await;
            }
        }
    });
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

const SLOT: SimSlot = SimSlot::Slot1;
const NV: u32 = 1 << 31;
const SINGLE: &str = "0000028121000842101000000023020043";
const FIRST: &str = "0040028121000842101000000023080500032A02010041";
const LAST: &str = "0040028121000842101000000023080500032A02020042";

fn takeover(dir: &Path) -> (App, Wms, Mock) {
    let mut app = App::new(
        Mode::Takeover,
        dir.join("config.toml"),
        AppConfig::default(),
    )
    .unwrap();
    let io = attach_wms(&mut app, SLOT);
    let wms = app.sms.mock.as_ref().unwrap().1.clone();
    (app, wms, io)
}

fn incoming_message(text: &str) -> SmsMessage {
    SmsMessage {
        id: NV | 6,
        slot: SLOT,
        number: "12".into(),
        direction: SmsDirection::Incoming,
        text: text.into(),
        timestamp_ms: mu5250_qmi::wms::pdu::decode(&hex::decode(SINGLE).unwrap())
            .unwrap()
            .timestamp_ms,
        read: false,
    }
}

async fn assert_idle(io: &mut Mock) {
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), io.next())
            .await
            .is_err()
    );
}

async fn reply_parts(io: &mut Mock, parts: &[(u32, &str)]) {
    for storage in 0..=1 {
        let selected: Vec<_> = parts.iter().filter(|(id, _)| id >> 31 == storage).collect();
        let mut list = (selected.len() as u32).to_le_bytes().to_vec();
        for (id, _) in &selected {
            list.extend((id & !NV).to_le_bytes());
            list.push(1);
        }
        let req = io.reply(0x31, TlvBuilder::new().put(1, list)).await;
        assert_eq!(req.tlvs.u8(1).unwrap(), storage as u8);
        for &(id, pdu) in selected {
            let data = hex::decode(pdu).unwrap();
            let mut raw = vec![1, 6];
            raw.extend((data.len() as u16).to_le_bytes());
            raw.extend(data);
            let req = io.reply(0x22, TlvBuilder::new().put(1, raw)).await;
            assert_eq!(
                &req.tlvs.require(1).unwrap()[1..],
                &(id & !NV).to_le_bytes()
            );
        }
    }
}

async fn deleted(io: &mut Mock, reject: bool) -> u32 {
    let req = io.next().await;
    assert_eq!(req.msg_id, 0x24);
    let id = u32::from(req.tlvs.u8(1).unwrap()) << 31 | req.tlvs.u32(0x10).unwrap();
    if reject {
        io.emit(
            2,
            req.txn_id,
            req.msg_id,
            TlvBuilder::new().put(2, [1, 0, 94, 0]),
        );
    } else {
        io.ok(&req, TlvBuilder::new());
    }
    id
}

fn on_disk(app: &App) -> SmsStore {
    serde_json::from_slice(&fs::read(&app.sms.store_path).unwrap()).unwrap()
}

#[tokio::test]
async fn takeover_migrates_read_state_before_draining_complete_messages_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let read = dir.path().join("state/sms_read.json");
    let mark = ReadMark::new(&SmsMessage {
        id: 99,
        ..incoming_message("AB")
    })
    .unwrap();
    let old = serde_json::to_vec(&[mark]).unwrap();
    save_private(&read, &old).unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let parts = [
        (7, FIRST),
        (NV | 11, LAST),
        (NV | 6, SINGLE),
        (NV | 8, "0040028121000842101000000023080500032B02010044"),
    ];
    let (result, ()) = tokio::join!(app.sms.sync_slot_with_wms(&wms, SLOT, true), async {
        reply_parts(&mut io, &parts).await;
        let mut ids = vec![deleted(&mut io, false).await];
        let stored = on_disk(&app);
        assert_eq!(stored.messages.len(), 2);
        assert_eq!(
            fs::metadata(&app.sms.store_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        ids.push(deleted(&mut io, false).await);
        ids.push(deleted(&mut io, false).await);
        ids.sort();
        assert_eq!(ids, [7, NV | 6, NV | 11]);
    });
    let messages = result.unwrap();
    assert_eq!(messages.len(), 3);
    assert!(messages.iter().any(|m| m.text == "D" && m.id == NV | 8));
    assert_idle(&mut io).await;
    assert_eq!(fs::read(&read).unwrap(), old);
    let reopened = Sms::open(read).unwrap();
    let local = reopened.local_messages(SLOT).await;
    assert_eq!(local.len(), 2);
    assert!(local.iter().any(|m| m.text == "AB" && m.read));
    assert!(local.iter().any(|m| m.text == "C" && !m.read));
    let mut other = App::new(
        Mode::Takeover,
        dir.path().join("config.toml"),
        AppConfig::default(),
    )
    .unwrap();
    let mut other_io = attach_wms(&mut other, SimSlot::Slot2);
    assert_eq!(
        other.dispatch(1, IpcRequest::ListSms { slot: SLOT }).await,
        IpcResponse::SmsList { messages: local }
    );
    assert_idle(&mut other_io).await;
}

#[tokio::test]
async fn failed_store_does_not_delete_or_publish_uncommitted_messages() {
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    fs::create_dir_all(&app.sms.store_path).unwrap();
    let (result, ()) = tokio::join!(
        app.sms.sync_from_modem(&wms, SLOT, true),
        reply_parts(&mut io, &[(NV | 6, SINGLE)])
    );
    assert!(result.is_err());
    assert!(app
        .sms
        .ingest_incoming(&wms, incoming_message("C"), vec![NV | 6])
        .await
        .is_err());
    assert_idle(&mut io).await;
    assert!(app.sms.local_messages(SLOT).await.is_empty());
    assert_eq!(app.sms.store.lock().await.next_id, 1);
}

#[tokio::test]
async fn retry_keeps_id_and_read_state_and_retains_newest_500() {
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    for reject in [true, false] {
        let (result, ()) = tokio::join!(app.sms.sync_slot_with_wms(&wms, SLOT, true), async {
            reply_parts(&mut io, &[(NV | 6, SINGLE)]).await;
            assert_eq!(deleted(&mut io, reject).await, NV | 6);
        });
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, 1);
        assert_eq!(messages[0].read, !reject);
        app.mark_inbox_read(SLOT, &[]).await.unwrap();
    }
    let mut next = on_disk(&app);
    assert_eq!(next.next_id, 2);
    let timestamp = incoming_message("C").timestamp_ms.unwrap();
    for i in (1..=503).rev() {
        let mut m = incoming_message("记录");
        m.timestamp_ms = Some(timestamp + i);
        next.merge(m, &[]).unwrap();
    }
    app.sms.commit(next).await.unwrap();
    let stored = on_disk(&app);
    assert_eq!(stored.messages.len(), 500);
    assert_eq!(
        stored.messages[0].timestamp_ms,
        Some(timestamp as i64 + 503)
    );
    assert_eq!(
        stored.messages.last().unwrap().timestamp_ms,
        Some(timestamp as i64 + 4)
    );
}

#[tokio::test]
async fn stored_and_transfer_share_local_ids_across_events_read_forward_and_delete() {
    use crate::modem::{deliver_sms, CompletedSms};
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let mut events = app.events.subscribe();
    let slot = SLOT;
    for (id, stored) in [(1, true), (2, false)] {
        let completed = CompletedSms::single(
            incoming_message(if stored { "stored" } else { "transfer" }),
            stored,
        );
        let (result, ()) = tokio::join!(deliver_sms(&app, &wms, completed), async {
            if stored {
                assert_eq!(deleted(&mut io, false).await, NV | 6);
                assert_eq!(on_disk(&app).messages[0].id, id);
            }
        });
        result.unwrap();
        let IpcEvent::SmsReceived { message } = events.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(message.id, id);
        let (response, ()) = tokio::join!(
            app.dispatch(1, IpcRequest::ListSms { slot }),
            reply_parts(&mut io, &[])
        );
        assert_eq!(
            response,
            IpcResponse::SmsList {
                messages: vec![message.clone()]
            }
        );
        if stored {
            assert_eq!(
                app.dispatch(
                    2,
                    IpcRequest::MarkSmsRead {
                        slot,
                        ids: vec![id]
                    }
                )
                .await,
                IpcResponse::Ok
            );
        } else {
            app.mark_forwarded_sms_read(&SmsMessage { id: 99, ..message })
                .await
                .unwrap();
        }
        assert_eq!(
            events.try_recv().unwrap(),
            IpcEvent::SmsRead {
                slot,
                ids: vec![id]
            }
        );
        assert!(on_disk(&app).messages[0].read);
        assert_eq!(
            app.dispatch(3, IpcRequest::DeleteSms { slot, id }).await,
            IpcResponse::Ok
        );
        assert!(on_disk(&app).messages.is_empty());
    }
    assert_idle(&mut io).await;
}

#[tokio::test]
async fn oldest_orphans_are_saved_until_35_nv_slots_remain() {
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let pdus: Vec<_> = (0..42)
        .map(|n| {
            let seconds = (n % 10) * 16 + n / 10;
            format!(
                "004002812100084210100000{seconds:02X}2308050003{n:02X}0201{:04X}",
                65 + n
            )
        })
        .collect();
    let mut parts: Vec<_> = pdus
        .iter()
        .enumerate()
        .map(|(i, p)| (NV | (42 - i as u32), p.as_str()))
        .collect();
    parts.push((5, FIRST));
    let (result, ()) = tokio::join!(app.sms.sync_from_modem(&wms, SLOT, true), async {
        reply_parts(&mut io, &parts).await;
        for i in 0..7 {
            assert_eq!(deleted(&mut io, false).await, NV | (42 - i));
        }
    });
    let pending = result.unwrap();
    assert_eq!(pending.iter().filter(|m| m.id >> 31 == 1).count(), 35);
    assert_eq!(pending.len(), 36);
    let stored = on_disk(&app);
    assert_eq!(stored.messages.len(), 7);
    assert_eq!(stored.messages[0].text, "G");
    assert_eq!(stored.messages[6].text, "A");
    assert_idle(&mut io).await;
}

#[tokio::test]
async fn sent_sms_is_read_and_a_failed_save_does_not_change_send_result() {
    use mu5250_proto::sms::SendSmsRequest;
    for fail in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, _, mut io) = takeover(dir.path());
        if fail {
            fs::create_dir_all(&app.sms.store_path).unwrap();
        }
        let request = IpcRequest::SendSms {
            message: SendSmsRequest {
                slot: SLOT,
                to: "10086".into(),
                text: "查询".into(),
            },
        };
        let (response, _) = tokio::join!(
            app.dispatch(1, request),
            io.reply(0x20, TlvBuilder::new().put(1, [42, 0]))
        );
        assert_eq!(response, IpcResponse::SmsSent { id: Some(42) });
        if fail {
            assert!(app.sms.local_messages(SLOT).await.is_empty());
        } else {
            let stored = on_disk(&app);
            let m = &stored.messages[0];
            assert_eq!(m.direction, SmsDirection::Outgoing);
            assert!(m.read);
            assert!(m.timestamp_ms.unwrap() > 0);
            assert_eq!(m.number, "10086");
            assert_eq!(m.text, "查询");
        }
    }
}

#[tokio::test]
async fn deleting_pending_uim_part_does_not_delete_same_numbered_local_sms() {
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let slot = SLOT;
    let local = app
        .sms
        .ingest_incoming(&wms, incoming_message("local"), vec![])
        .await
        .unwrap();
    assert_eq!(local.id, 1);
    let (response, ()) = tokio::join!(
        app.dispatch(1, IpcRequest::ListSms { slot }),
        reply_parts(&mut io, &[(1, FIRST)])
    );
    let IpcResponse::SmsList { messages } = response else {
        panic!()
    };
    let id = messages.iter().find(|m| m.text == "A").unwrap().id;
    assert_ne!(id, local.id);
    let (response, ()) = tokio::join!(app.dispatch(2, IpcRequest::DeleteSms { slot, id }), async {
        reply_parts(&mut io, &[(1, FIRST)]).await;
        assert_eq!(deleted(&mut io, false).await, 1);
    });
    assert_eq!(response, IpcResponse::Ok);
    assert_eq!(app.sms.local_messages(slot).await, [local]);
}

#[tokio::test]
async fn timed_out_part_is_saved_once_and_reused_index_is_protected() {
    use crate::modem::{expire_sms, CompletedSms};
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let completed = || CompletedSms::single(incoming_message("A"), true);
    let (result, ()) = tokio::join!(expire_sms(&app, &wms, completed()), async {
        reply_parts(&mut io, &[(NV | 6, FIRST)]).await;
        assert_eq!(deleted(&mut io, false).await, NV | 6);
    });
    result.unwrap();
    assert_eq!(on_disk(&app).messages[0].text, "A");
    let (result, ()) = tokio::join!(
        expire_sms(&app, &wms, completed()),
        reply_parts(&mut io, &[(NV | 6, LAST)])
    );
    result.unwrap();
    assert_idle(&mut io).await;
}

#[tokio::test(start_paused = true)]
async fn transfer_is_retried_after_write_failure_and_repeated_events_are_suppressed() {
    use crate::modem::{deliver_sms, CompletedSms};
    let dir = tempfile::tempdir().unwrap();
    let (app, wms, mut io) = takeover(dir.path());
    let mut events = app.events.subscribe();
    let transfer = || CompletedSms::single(incoming_message("直传"), false);
    fs::create_dir_all(&app.sms.store_path).unwrap();
    assert!(deliver_sms(&app, &wms, transfer()).await.is_err());
    assert!(events.is_empty());
    fs::remove_dir(&app.sms.store_path).unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    let IpcEvent::SmsReceived { message } = event else {
        panic!()
    };
    assert_eq!(message.id, 1);
    assert_eq!(on_disk(&app).messages[0].message(), message);
    deliver_sms(&app, &wms, transfer()).await.unwrap();
    assert!(events.is_empty());
    assert_eq!(on_disk(&app).messages.len(), 1);
    assert_idle(&mut io).await;
}
