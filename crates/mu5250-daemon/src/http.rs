use super::*;
use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        OriginalUri, Path, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use mu5250_proto::esim::SimSlot;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

const POSTS: &[(&str, &str)] = &[
    ("/api/modem/redial", "redial"),
    ("/api/modem/mode", "set_network_mode"),
    ("/api/modem/bands", "lock_bands"),
    ("/api/modem/unlock-bands", "unlock_bands"),
    ("/api/wifi/toggle", "set_wifi_enabled"),
    ("/api/power/charge-policy", "set_charge_policy"),
    ("/api/screen/brightness", "set_brightness"),
    ("/api/screen/power", "set_screen_power"),
    ("/api/proxy/start", "start_proxy"),
    ("/api/proxy/stop", "stop_proxy"),
    ("/api/proxy/mode", "set_proxy_mode"),
    ("/api/sms/send", "send_sms"),
    ("/api/sim/switch", "switch_sim_slot"),
    ("/api/esim/enable", "enable_esim_profile"),
    ("/api/esim/disable", "disable_esim_profile"),
    ("/api/esim/rename", "rename_esim_profile"),
    ("/api/esim/delete", "delete_esim_profile"),
    ("/api/esim/download", "download_and_install_esim_profile"),
    ("/api/esim/notifications/report", "report_esim_notification"),
    ("/api/system/switch-stock", "switch_to_stock"),
    ("/api/system/reboot", "reboot"),
    ("/api/system/shutdown", "shutdown"),
];
const QUERIES: &[(&str, &str)] = &[
    ("/api/sms", "list_sms"),
    ("/api/esim/info", "get_euicc_info"),
    ("/api/esim/profiles", "list_esim_profiles"),
    ("/api/esim/notifications", "list_esim_notifications"),
];
pub fn router(app: App) -> Router {
    let mut routes = Router::new()
        .route("/", get(async || Html(include_str!("../web/index.html"))))
        .route("/api/health", get(health))
        .route(
            "/api/status",
            get(async |State(a): State<App>| Json(a.status())),
        )
        .route("/api/ws", get(ws))
        .route("/api/config", get(config).put(save))
        .route("/api/wifi/config", put(operation))
        .route(
            "/api/proxy/status",
            get(async |State(a): State<App>| Json(a.status().proxy)),
        )
        .route("/api/proxy/subscription", post(subscription))
        .route("/api/sms/{slot}/{id}", delete(remove_sms))
        .route(
            "/api/sim/slots",
            get(async |State(a): State<App>| dispatch(&a, IpcRequest::ListSimSlots).await),
        );
    for &(path, _) in POSTS {
        routes = routes.route(path, post(operation))
    }
    for &(path, _) in QUERIES {
        routes = routes.route(path, get(query))
    }
    routes
        .layer(axum::middleware::from_fn(same_origin))
        .with_state(app)
}
async fn same_origin(
    headers: HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if let Some(origin) = headers.get("origin") {
        let host = headers
            .get("host")
            .and_then(|s| s.to_str().ok())
            .unwrap_or("");
        if origin != &format!("http://{host}") && origin != &format!("https://{host}") {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}
async fn health(State(app): State<App>) -> impl IntoResponse {
    let ok = *app.ready.borrow() && !app.stopping();
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"ok":ok,"mode":if app.takeover(){"takeover"}else{"monitor"}})),
    )
}
async fn config(State(app): State<App>) -> Json<AppConfig> {
    let mut c = app.config();
    c.wifi.passphrase = None;
    Json(c)
}
fn reply(data: IpcResponse) -> Response {
    let status = match data {
        IpcResponse::Error {
            code: ErrorCode::Unsupported | ErrorCode::Busy,
            ..
        } => StatusCode::CONFLICT,
        IpcResponse::Error {
            code: ErrorCode::InvalidRequest,
            ..
        } => StatusCode::BAD_REQUEST,
        IpcResponse::Error { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::OK,
    };
    (status, Json(data)).into_response()
}
fn done(result: Result<()>) -> Response {
    reply(match result {
        Ok(()) => IpcResponse::Ok,
        Err(e) => error(ErrorCode::InvalidRequest, e),
    })
}
async fn save(State(app): State<App>, Json(c): Json<AppConfig>) -> Response {
    done(app.configure(c).await)
}
#[derive(Deserialize)]
struct Subscription {
    url: String,
}
async fn subscription(State(app): State<App>, Json(s): Json<Subscription>) -> Response {
    done(app.subscribe_proxy(&s.url).await)
}
async fn dispatch(app: &App, req: IpcRequest) -> Response {
    static IDS: AtomicU64 = AtomicU64::new(1);
    reply(app.dispatch(IDS.fetch_add(1, Ordering::Relaxed), req).await)
}
async fn decode(app: &App, value: Value) -> Response {
    match serde_json::from_value::<IpcRequest>(value) {
        Ok(req) => dispatch(app, req).await,
        Err(_) => reply(error(ErrorCode::InvalidRequest, "请求参数无效")),
    }
}
async fn operation(State(app): State<App>, OriginalUri(uri): OriginalUri, body: Bytes) -> Response {
    let op = if uri.path() == "/api/wifi/config" {
        "set_wifi_config"
    } else {
        POSTS
            .iter()
            .find(|(path, _)| *path == uri.path())
            .unwrap()
            .1
    };
    let mut v = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => return reply(error(ErrorCode::InvalidRequest, "请求体需要 JSON 对象")),
        }
    };
    match op {
        "lock_bands" if v.get("bands").is_none() => v = json!({"bands":v}),
        "set_wifi_config" if v.get("config").is_none() => v = json!({"config":v}),
        "send_sms" if v.get("message").is_none() => v = json!({"message":v}),
        "start_proxy" if v.get("engine").is_none() => {
            v["engine"] = json!(app.config().proxy.engine)
        }
        _ => {}
    }
    v["op"] = json!(op);
    decode(&app, v).await
}
#[derive(Deserialize)]
struct SlotQuery {
    slot: Option<u8>,
}
async fn query(
    State(app): State<App>,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<SlotQuery>,
) -> Response {
    let op = QUERIES
        .iter()
        .find(|(path, _)| *path == uri.path())
        .unwrap()
        .1;
    let slot = query.slot.unwrap_or_else(|| {
        app.status()
            .modem
            .sim_slot
            .unwrap_or(app.config().esim.preferred_slot) as u8
    });
    decode(&app, json!({"op":op,"slot":slot})).await
}
async fn remove_sms(State(app): State<App>, Path((slot, id)): Path<(u8, u32)>) -> Response {
    let slot = match slot {
        1 => SimSlot::Slot1,
        2 => SimSlot::Slot2,
        _ => return reply(error(ErrorCode::InvalidRequest, "无效 SIM 槽位")),
    };
    dispatch(&app, IpcRequest::DeleteSms { slot, id }).await
}
async fn ws(State(app): State<App>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| events(socket, app))
}
async fn events(mut socket: WebSocket, app: App) {
    let mut rx = app.events.subscribe();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let data = tokio::select! {
            _=app.stopped()=>return,
            _=tick.tick()=>IpcEvent::Telemetry{snapshot:Box::new(app.status())},
            event=rx.recv()=>match event{Ok(e)=>e,Err(broadcast::error::RecvError::Lagged(_))=>continue,Err(_)=>return},
            incoming=socket.recv()=>match incoming{Some(Ok(Message::Close(_)))|None|Some(Err(_))=>return,_=>continue},
        };
        let Ok(text) = serde_json::to_string(&data) else {
            return;
        };
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn http_and_websocket() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = app.clone();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(shared)).await.unwrap() });
        let c = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = |path: &str| format!("http://{addr}{path}");
        for route in [
            "/",
            "/api/health",
            "/api/status",
            "/api/config",
            "/api/proxy/status",
        ] {
            assert!(
                c.get(url(route))
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .is_success(),
                "{route}"
            );
        }
        let mut cfg = app.config();
        cfg.screen.timeout_secs = 99;
        assert_eq!(
            c.put(url("/api/config"))
                .json(&cfg)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(AppConfig::load(&app.path).unwrap().screen.timeout_secs, 99);
        let check = c
            .post(url("/api/screen/brightness"))
            .json(&json!({"percent":101}))
            .send()
            .await
            .unwrap();
        assert_eq!(check.status(), 400);
        assert_eq!(
            c.post(url("/api/modem/redial"))
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        assert_eq!(
            c.post(url("/api/system/shutdown"))
                .header("Origin", "https://example.com")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            c.delete(url("/api/sms/3/4")).send().await.unwrap().status(),
            400
        );
        for &(route, _) in POSTS {
            assert_eq!(
                c.post(url(route)).body("[]").send().await.unwrap().status(),
                400,
                "{route}"
            );
        }
        for &(route, _) in QUERIES {
            assert_eq!(
                c.get(url(&format!("{route}?slot=3")))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                400,
                "{route}"
            );
        }
        let (mut sock, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws"))
            .await
            .unwrap();
        let event = |m: tokio_tungstenite::tungstenite::Message| {
            serde_json::from_slice::<IpcEvent>(&m.into_data()).unwrap()
        };
        assert!(matches!(
            event(sock.next().await.unwrap().unwrap()),
            IpcEvent::Telemetry { .. }
        ));
        let change = IpcEvent::EsimProfilesChanged {
            slot: SimSlot::Slot1,
        };
        app.emit(change.clone());
        assert_eq!(event(sock.next().await.unwrap().unwrap()), change);
        server.abort()
    }
}
