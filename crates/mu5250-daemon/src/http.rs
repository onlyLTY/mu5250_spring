use super::*;
use crate::auth::{Failure, Token};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, FromRequestParts, OriginalUri, Path, Query, State,
    },
    http::{request::Parts, HeaderMap, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use mu5250_proto::esim::{ActivationCode, SimSlot};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tower::ServiceExt;

const POSTS: &[(&str, &str)] = &[
    ("/api/modem/redial", "redial"),
    ("/api/modem/roaming", "set_data_roaming"),
    ("/api/modem/high-speed-rail", "set_high_speed_rail"),
    ("/api/modem/apn", "set_apn"),
    ("/api/modem/apn/upsert", "upsert_apn_profile"),
    ("/api/modem/apn/delete", "delete_apn_profile"),
    ("/api/modem/apn/select", "select_apn_profile"),
    ("/api/modem/mode", "set_network_mode"),
    ("/api/modem/bands", "lock_bands"),
    ("/api/modem/unlock-bands", "unlock_bands"),
    ("/api/wifi/toggle", "set_wifi_enabled"),
    ("/api/wifi/blacklist/add", "block_wifi_client"),
    ("/api/wifi/blacklist/remove", "unblock_wifi_client"),
    ("/api/power/charge-policy", "set_charge_policy"),
    ("/api/power/typec-role", "swap_typec_power_role"),
    ("/api/power/powerbank", "set_powerbank_enabled"),
    ("/api/power/usb-mode", "set_usb_mode"),
    ("/api/screen/brightness", "set_brightness"),
    ("/api/screen/power", "set_screen_power"),
    ("/api/proxy/start", "start_proxy"),
    ("/api/proxy/stop", "stop_proxy"),
    ("/api/proxy/mode", "set_proxy_mode"),
    ("/api/sms/send", "send_sms"),
    ("/api/sms/read", "mark_sms_read"),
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
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_CONFIG_LIMIT: usize = 4 * 1024 * 1024;
const CONNECTIONS: usize = 64;
type Lease = Arc<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)>;

pub async fn serve(tcp: TcpListener, app: App) -> std::io::Result<()> {
    serve_limited(tcp, app, CONNECTIONS, READ_TIMEOUT).await
}
async fn serve_limited(
    tcp: TcpListener,
    app: App,
    limit: usize,
    deadline: Duration,
) -> std::io::Result<()> {
    let routes = router(app.clone());
    let slots = Arc::new(Semaphore::new(limit));
    // 为本机看门狗保留连接名额，升级后的 WebSocket 持有同一份许可。
    let remote = Arc::new(Semaphore::new(limit.saturating_sub(4)));
    let mut tasks = JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            _=app.stopped()=>break,
            result=tcp.accept()=>match result{
                Ok(pair)=>pair,
                Err(e)=>{tracing::warn!("HTTP 接受连接失败，{e}");tokio::time::sleep(Duration::from_millis(100)).await;continue;}
            },
            _=tasks.join_next(),if !tasks.is_empty()=>continue
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let lan = if peer.ip().is_loopback() {
            None
        } else {
            let Ok(slot) = remote.clone().try_acquire_owned() else {
                continue;
            };
            Some(slot)
        };
        let lease = Arc::new((slot, lan));
        let routes = routes.clone();
        let shared = app.clone();
        tasks.spawn(async move {
            let service = hyper::service::service_fn(
                move |mut req: hyper::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(lease.clone());
                    routes.clone().oneshot(req)
                },
            );
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new()).header_read_timeout(deadline);
            let connection = http
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                _=&mut connection=>{},
                _=shared.stopped()=>{
                    connection.as_mut().graceful_shutdown();
                    let _=connection.await;
                }
            }
        });
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

pub fn router(app: App) -> Router {
    let mut routes = Router::new()
        .route("/", get(async || Html(include_str!("../web/index.html"))))
        .route("/api/health", get(health))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/password", post(password))
        .route(
            "/api/status",
            get(async |State(a): State<App>| Json(a.status())),
        )
        .route("/api/ws", get(ws))
        .route("/api/config", get(config).put(save))
        .route("/api/esim/decode-qr", post(decode_qr))
        .route(
            "/api/traffic/history",
            get(async |State(a): State<App>| dispatch(&a, IpcRequest::GetTrafficHistory).await),
        )
        .route(
            "/api/device/identity",
            get(async |State(a): State<App>| dispatch(&a, IpcRequest::GetDeviceIdentity).await),
        )
        .route("/api/wifi/config", put(operation))
        .route(
            "/api/proxy/status",
            get(async |State(a): State<App>| Json(a.status().proxy)),
        )
        .route(
            "/api/proxy/subscription",
            post(subscription).delete(clear_subscription),
        )
        .route("/api/proxy/info", get(proxy_info))
        .route(
            "/api/proxy/config",
            get(proxy_config)
                .put(import_proxy)
                .layer(DefaultBodyLimit::max(PROXY_CONFIG_LIMIT)),
        )
        .route("/api/proxy/proxies", get(proxies))
        .route("/api/proxy/proxies/{group}", put(select_proxy))
        .route("/api/proxy/delay/{name}", get(delay))
        .route("/api/proxy/group/{name}/delay", get(group_delay))
        .route(
            "/api/proxy/connections",
            get(connections).delete(close_connections),
        )
        .route("/api/proxy/connections/{id}", delete(close_connection))
        .route("/api/proxy/rules", get(rules))
        .route("/api/proxy/flush-fakeip", post(flush_fakeip))
        .route("/api/sms/forward", get(get_forward).put(set_forward))
        .route("/api/sms/forward/test", post(test_forward))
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
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

fn allowed_host(host: &str, lan: std::net::Ipv4Addr) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !host.ends_with(']') => {
            if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
                return false;
            }
            name
        }
        _ => host,
    };
    matches!(name, "127.0.0.1" | "[::1]")
        || name.eq_ignore_ascii_case("localhost")
        || name == lan.to_string()
}
fn same_origin(headers: &HeaderMap, lan: std::net::Ipv4Addr) -> bool {
    let mut hosts = headers.get_all("host").iter();
    let Some(host) = hosts.next().and_then(|s| s.to_str().ok()) else {
        return false;
    };
    if hosts.next().is_some() || !allowed_host(host, lan) {
        return false;
    }
    let mut origins = headers.get_all("origin").iter();
    origins
        .next()
        .is_none_or(|o| o == &format!("http://{host}") || o == &format!("https://{host}"))
        && origins.next().is_none()
}
async fn guard(
    State(app): State<App>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = checked(&app, request, next).await;
    for (key, value) in [
        ("cache-control", "no-store"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
    ] {
        response
            .headers_mut()
            .insert(key, axum::http::HeaderValue::from_static(value));
    }
    response
}
async fn checked(
    app: &App,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !same_origin(request.headers(), app.config.borrow().lan.address) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = request.uri().path();
    let limit = if path.starts_with("/api/auth/") {
        8192
    } else if path == "/api/proxy/config" {
        PROXY_CONFIG_LIMIT
    } else {
        2 * 1024 * 1024
    };
    let public = matches!(
        (request.method(), path),
        (&Method::GET, "/" | "/api/health" | "/api/auth/status")
            | (&Method::POST, "/api/auth/login" | "/api/auth/logout")
    );
    if !public {
        let Some(token) = app.auth.identify(request.headers()) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message":"请登录管理控制台"})),
            )
                .into_response();
        };
        request.extensions_mut().insert(token);
    }
    let (parts, body) = request.into_parts();
    let body = match timeout(READ_TIMEOUT, to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    next.run(axum::extract::Request::from_parts(parts, Body::from(body)))
        .await
}

fn session_cookie(token: &str) -> String {
    format!(
        "mu5250_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        auth::SESSION_MAX_AGE_SECS
    )
}
async fn auth_status(State(app): State<App>, headers: HeaderMap) -> Response {
    let cookie = app.auth.identify_cookie(&headers);
    let authenticated = cookie.is_some() || app.auth.identify(&headers).is_some();
    let body = Json(json!({
        "authenticated": authenticated,
        "default_password": app.auth.is_default()
    }));
    match cookie {
        Some(token) => ([("set-cookie", session_cookie(&token.encode()))], body).into_response(),
        None => body.into_response(),
    }
}
#[derive(Deserialize)]
struct Login {
    password: String,
}
#[derive(Deserialize)]
struct Change {
    #[serde(alias = "old_password")]
    current_password: String,
    new_password: String,
}
fn auth_error(err: Failure) -> Response {
    let (status, message) = match err {
        Failure::Invalid => (StatusCode::UNAUTHORIZED, "当前口令错误"),
        Failure::Throttled => (StatusCode::TOO_MANY_REQUESTS, "请稍后再试"),
        Failure::Weak => (StatusCode::BAD_REQUEST, "请设置非空且不同于默认值的新口令"),
        Failure::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "管理口令操作失败"),
    };
    (status, Json(json!({"message":message}))).into_response()
}
async fn login(State(app): State<App>, Json(input): Json<Login>) -> Response {
    let result = tokio::spawn(async move { app.auth.login(input.password).await })
        .await
        .unwrap_or(Err(Failure::Internal));
    match result {
        Ok(token) => (
            [("set-cookie", session_cookie(&token))],
            Json(json!({"token":token,"authenticated":true})),
        )
            .into_response(),
        Err(e) => auth_error(e),
    }
}
fn clear_cookie() -> Response {
    (
        [(
            "set-cookie",
            "mu5250_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
        )],
        Json(json!({"ok":true})),
    )
        .into_response()
}
async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Some(token) = app.auth.identify(&headers) {
        app.auth.logout(token);
    }
    clear_cookie()
}
async fn password(State(app): State<App>, Json(input): Json<Change>) -> Response {
    let result = tokio::spawn(async move {
        app.auth
            .change(input.current_password, input.new_password)
            .await
    })
    .await
    .unwrap_or(Err(Failure::Internal));
    match result {
        Ok(()) => clear_cookie(),
        Err(e) => auth_error(e),
    }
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
fn extract_lpa(raw: &str) -> Option<String> {
    const PREFIX: &str = "LPA:1$";
    let raw = raw.trim();
    let start = raw
        .as_bytes()
        .windows(PREFIX.len())
        .position(|s| s.eq_ignore_ascii_case(PREFIX.as_bytes()))?;
    let body = raw[start + PREFIX.len()..].lines().next()?.trim_end();
    let code = format!("{PREFIX}{body}");
    // 只有地址时，用空 MatchingID 校验域名，保留二维码里的原始字段。
    if body.contains('$') {
        ActivationCode::parse(&code).ok()?;
    } else {
        ActivationCode::parse(&format!("{code}$")).ok()?;
    }
    Some(code)
}

fn read_qr(width: usize, height: usize, pixels: &[u8]) -> Option<(String, Option<String>)> {
    let mut fallback = None;
    for inverted in [false, true] {
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| {
            let p = pixels[y * width + x];
            if inverted {
                255 - p
            } else {
                p
            }
        });
        for grid in image.detect_grids() {
            if let Ok((_, raw)) = grid.decode() {
                if let Some(lpa) = extract_lpa(&raw) {
                    return Some((raw, Some(lpa)));
                }
                fallback.get_or_insert(raw);
            }
        }
        if fallback.is_some() {
            break;
        }
    }
    fallback.map(|raw| (raw, None))
}

async fn decode_qr(body: Bytes) -> Response {
    let invalid =
        |message: &str| (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response();
    let Some((&[a, b, c, d, e, f, g, h], pixels)) = body.split_first_chunk::<8>() else {
        return invalid("灰度帧缺少宽度或高度");
    };
    let width = u32::from_le_bytes([a, b, c, d]) as usize;
    let height = u32::from_le_bytes([e, f, g, h]) as usize;
    if !(16..=1600).contains(&width)
        || !(16..=1600).contains(&height)
        || pixels.len() != width * height
    {
        return invalid("灰度帧宽高须为 16 至 1600，像素字节数须等于宽度乘以高度");
    }
    match tokio::task::spawn_blocking(move || read_qr(width, height, &body[8..])).await {
        Ok(Some((raw, lpa))) => Json(json!({"ok":true, "raw":raw, "lpa":lpa})).into_response(),
        Ok(None) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error":"未识别到二维码，请对准二维码重新拍摄或裁切后重试"})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"二维码解码失败"})),
        )
            .into_response(),
    }
}

async fn config(State(app): State<App>) -> Json<Value> {
    let current = app.config.borrow();
    let mut value = json!(current.redacted());
    for (i, profile) in current.modem.apn_profiles.iter().enumerate() {
        let view = &mut value["modem"]["apn_profiles"][i];
        view.as_object_mut().unwrap().remove("password");
        view["has_password"] = json!(profile.password.is_some());
    }
    Json(value)
}
async fn get_forward(State(app): State<App>) -> Json<Value> {
    Json(json!({"forward":app.forward_status()}))
}
async fn set_forward(State(app): State<App>, body: Bytes) -> Response {
    let Ok(update) = serde_json::from_slice::<sms_forward::Update>(&body) else {
        return reply(error(ErrorCode::InvalidRequest, "短信转发参数无效"));
    };
    match app.update_forward(update).await {
        IpcResponse::SmsForward { status } => {
            Json(json!({"ok":true,"forward":status})).into_response()
        }
        other => reply(other),
    }
}
async fn test_forward(State(app): State<App>) -> Response {
    match app.dispatch(0, IpcRequest::TestSmsForward).await {
        IpcResponse::SmsForwardTested {
            pushid,
            message_id,
            request_id,
        } => {
            Json(json!({"ok":true,"pushid":pushid,"message_id":message_id,"request_id":request_id}))
                .into_response()
        }
        other => reply(other),
    }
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
async fn save(State(app): State<App>, Json(mut value): Json<Value>) -> Response {
    if let Some(profiles) = value
        .pointer_mut("/modem/apn_profiles")
        .and_then(Value::as_array_mut)
    {
        for profile in profiles.iter_mut().filter_map(Value::as_object_mut) {
            profile.remove("has_password");
        }
    }
    let keep_forward = value.get("sms_forward").is_none();
    let Ok(c) = serde_json::from_value(value) else {
        return reply(error(ErrorCode::InvalidRequest, "配置参数无效"));
    };
    done(app.configure_inner(c, keep_forward).await)
}
#[derive(Deserialize)]
struct Subscription {
    #[serde(default)]
    url: Option<String>,
}
async fn subscription(State(app): State<App>, body: Bytes) -> Response {
    let url = if body.is_empty() {
        None
    } else {
        let Ok(s) = serde_json::from_slice::<Subscription>(&body) else {
            return reply(error(ErrorCode::InvalidRequest, "订阅参数无效"));
        };
        s.url
    };
    done(
        app.subscribe_proxy(url.as_deref().unwrap_or_default())
            .await,
    )
}
async fn clear_subscription(State(app): State<App>) -> Response {
    match app.clear_proxy_subscription().await {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(e) => reply(error(ErrorCode::Device, e)),
    }
}

async fn proxy_info(State(app): State<App>) -> Response {
    match tokio::task::spawn_blocking(move || {
        let c = app.config().proxy;
        let (installed, version) = proxy::binary_info(&*app.device, c.engine);
        let path = proxy::config_path(&c).ok();
        let bytes = path
            .as_deref()
            .and_then(|p| app.device.read(p))
            .map(|s| s.len());
        let has_config = bytes.is_some() || path.as_deref().is_some_and(|p| app.device.exists(p));
        let updated_at = c.config_updated_at.or_else(|| {
            let path = path.as_ref().filter(|_| has_config)?;
            let modified = std::fs::metadata(path).ok()?.modified().ok()?;
            Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
        });
        let url = c.subscription_url.as_ref().map(SecretString::expose);
        Json(json!({
            "installed": installed,
            "version": version,
            "has_config": has_config,
            "config_path": path,
            "config_bytes": bytes,
            "config_updated_at": updated_at,
            "subscription_url": url,
            "subscription_url_masked": url.map(mask_subscription_url),
            "status": app.snapshot.borrow().proxy,
        }))
    })
    .await
    {
        Ok(info) => info.into_response(),
        Err(_) => reply(error(ErrorCode::Device, "读取代理信息失败")),
    }
}

#[derive(serde::Serialize)]
struct ProxyDocument {
    path: String,
    bytes: usize,
    content: String,
}
async fn proxy_config(State(app): State<App>) -> Response {
    let path = match proxy::config_path(&app.config().proxy) {
        Ok(path) => path,
        Err(e) => return reply(error(ErrorCode::InvalidRequest, e)),
    };
    match tokio::task::spawn_blocking(move || {
        if let Some(content) = app.device.read(&path) {
            Json(ProxyDocument {
                path,
                bytes: content.len(),
                content,
            })
            .into_response()
        } else if app.device.exists(&path) {
            reply(error(ErrorCode::Device, "读取代理配置失败"))
        } else {
            (
                StatusCode::NOT_FOUND,
                Json(error(ErrorCode::InvalidRequest, "尚未导入代理配置")),
            )
                .into_response()
        }
    })
    .await
    {
        Ok(response) => response,
        Err(_) => reply(error(ErrorCode::Device, "读取代理配置失败")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProxyUpload {
    content: String,
}
async fn import_proxy(State(app): State<App>, body: Bytes) -> Response {
    let raw = match serde_json::from_slice::<ProxyUpload>(&body) {
        Ok(upload) => Bytes::from(upload.content),
        Err(_) => body,
    };
    match app.import_proxy(raw).await {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(e) => reply(error(ErrorCode::InvalidRequest, e)),
    }
}

fn proxy_stopped() -> Response {
    reply(error(ErrorCode::Busy, "代理尚未运行，请先启动代理"))
}
struct RunningProxy(App);
impl FromRequestParts<App> for RunningProxy {
    type Rejection = Response;

    async fn from_request_parts(_: &mut Parts, app: &App) -> Result<Self, Response> {
        if !app.snapshot.borrow().proxy.running {
            return Err(proxy_stopped());
        }
        Ok(Self(app.clone()))
    }
}
fn controller_reply(result: Result<Value>, message: &str) -> Response {
    match result {
        Ok(data) => Json(data).into_response(),
        Err(_) => reply(error(ErrorCode::Device, message)),
    }
}
async fn proxies(RunningProxy(app): RunningProxy) -> Response {
    controller_reply(
        app.controller.proxies().await,
        "读取代理节点失败，请检查代理控制器",
    )
}
#[derive(Deserialize)]
struct Selection {
    name: String,
}
async fn select_proxy(
    State(app): State<App>,
    Path(group): Path<String>,
    Json(input): Json<Selection>,
) -> Response {
    let _guard = app.state.lock().await;
    if !app.snapshot.borrow().proxy.running {
        return proxy_stopped();
    }
    if app
        .controller
        .select_proxy(&group, &input.name)
        .await
        .is_err()
    {
        return reply(error(
            ErrorCode::Device,
            "切换节点失败，请检查策略组和节点名称",
        ));
    }
    let closed = app
        .controller
        .close_group_connections(&group, &input.name)
        .await;
    match app.controller.status(app.config().proxy.engine).await {
        Ok(status) => {
            app.snapshot.send_modify(|s| s.proxy = status);
            Json(json!({"ok":true,"closed_connections":closed})).into_response()
        }
        Err(_) => reply(error(ErrorCode::Device, "已切换节点，但刷新代理状态失败")),
    }
}
#[derive(Deserialize)]
struct DelayQuery {
    url: Option<String>,
    timeout: Option<u32>,
}
struct DelayRequest {
    name: String,
    url: String,
    timeout: u32,
}
fn valid_delay_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !rest.starts_with('/')
        && url.chars().count() <= 256
        && !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
        && reqwest::Url::parse(url).is_ok_and(|u| u.has_host())
}
impl FromRequestParts<App> for DelayRequest {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Response> {
        let Path(name) = Path::<String>::from_request_parts(parts, app)
            .await
            .map_err(IntoResponse::into_response)?;
        if !proxy::valid_controller_name(&name) {
            return Err(reply(error(
                ErrorCode::InvalidRequest,
                "节点或策略组名称无效",
            )));
        }
        let Query(query) = Query::<DelayQuery>::try_from_uri(&parts.uri).map_err(|_| {
            reply(error(
                ErrorCode::InvalidRequest,
                "测速参数无效，超时应为非负整数毫秒",
            ))
        })?;
        let url = query
            .url
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://www.gstatic.com/generate_204".into());
        if !valid_delay_url(&url) {
            return Err(reply(error(
                ErrorCode::InvalidRequest,
                "测速地址须为不超过 256 个字符的有效 HTTP 或 HTTPS URL",
            )));
        }
        Ok(Self {
            name,
            url,
            timeout: query.timeout.unwrap_or(5000).clamp(500, 10000),
        })
    }
}
async fn delay(RunningProxy(app): RunningProxy, req: DelayRequest) -> Response {
    match app.controller.delay(&req.name, &req.url, req.timeout).await {
        Ok(ms) => Json(json!({"ok":true,"delay":ms})).into_response(),
        Err(_) => reply(error(ErrorCode::Device, "节点测速失败，请检查节点是否可用")),
    }
}
async fn group_delay(RunningProxy(app): RunningProxy, req: DelayRequest) -> Response {
    match app
        .controller
        .group_delay(&req.name, &req.url, req.timeout)
        .await
    {
        Ok(delays) => Json(json!({"ok":true,"delays":delays})).into_response(),
        Err(e) => {
            let message = match e.downcast_ref::<reqwest::Error>() {
                Some(err)
                    if err.is_timeout() || err.status() == Some(StatusCode::GATEWAY_TIMEOUT) =>
                {
                    "策略组测速超时，请检查节点或调整超时时间"
                }
                Some(err) if err.status() == Some(StatusCode::BAD_REQUEST) => {
                    "策略组测速请求被拒绝，请检查策略组和测速地址"
                }
                _ => "策略组测速失败，请检查代理控制器和策略组名称",
            };
            reply(error(ErrorCode::Device, message))
        }
    }
}
async fn connections(RunningProxy(app): RunningProxy) -> Response {
    controller_reply(
        app.controller.connections().await,
        "读取代理连接失败，请检查代理控制器",
    )
}
fn controller_done(result: Result<()>, message: &str) -> Response {
    controller_reply(result.map(|()| json!({"ok":true})), message)
}
async fn close_connections(RunningProxy(app): RunningProxy) -> Response {
    controller_done(
        app.controller.close_connections(None).await,
        "关闭全部代理连接失败",
    )
}
async fn close_connection(RunningProxy(app): RunningProxy, Path(id): Path<String>) -> Response {
    if !proxy::valid_controller_name(&id) {
        return reply(error(ErrorCode::InvalidRequest, "连接 ID 无效"));
    }
    controller_done(
        app.controller.close_connections(Some(&id)).await,
        "关闭代理连接失败，请检查连接 ID",
    )
}
async fn rules(RunningProxy(app): RunningProxy) -> Response {
    controller_reply(
        app.controller.rules().await,
        "读取分流规则失败，请检查代理控制器",
    )
}
async fn flush_fakeip(RunningProxy(app): RunningProxy) -> Response {
    controller_done(
        app.controller.flush_fakeip().await,
        "清理 Fake-IP 缓存失败，请检查代理控制器",
    )
}
async fn dispatch(app: &App, req: IpcRequest) -> Response {
    if matches!(req, IpcRequest::GetWifiCredentials) {
        return StatusCode::FORBIDDEN.into_response();
    }
    static IDS: AtomicU64 = AtomicU64::new(1);
    let simple_ok = matches!(
        req,
        IpcRequest::MarkSmsRead { .. }
            | IpcRequest::SwapTypecPowerRole { .. }
            | IpcRequest::SetPowerbankEnabled { .. }
            | IpcRequest::SetUsbMode { .. }
    );
    match app.dispatch(IDS.fetch_add(1, Ordering::Relaxed), req).await {
        IpcResponse::Ok if simple_ok => Json(json!({"ok": true})).into_response(),
        response => reply(response),
    }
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
        "mark_sms_read" => {
            if v.get("slot").is_none() {
                v["slot"] = json!(current_slot(&app));
            }
            if v.get("ids").is_none() {
                v["ids"] = json!([]);
            }
        }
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
fn current_slot(app: &App) -> SimSlot {
    app.status()
        .modem
        .sim_slot
        .unwrap_or(app.config().esim.preferred_slot)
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
    let slot = query.slot.unwrap_or_else(|| current_slot(&app) as u8);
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
async fn ws(
    State(app): State<App>,
    Extension(token): Extension<Token>,
    lease: Option<Extension<Lease>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            let _lease = lease;
            events(socket, app, token).await
        })
}
async fn events(mut socket: WebSocket, app: App, token: Token) {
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
        if !app.auth.valid(token) {
            return;
        }
        let Ok(text) = serde_json::to_string(&data) else {
            return;
        };
        if !matches!(
            timeout(READ_TIMEOUT, socket.send(Message::Text(text.into()))).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WireMessage};

    async fn api_request(
        routes: &Router,
        token: &str,
        method: &str,
        path: &str,
        body: impl Into<Body>,
    ) -> (u16, Value) {
        let mut req = axum::extract::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost");
        if !token.is_empty() {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        if method == "PUT" {
            req = req.header("content-type", "application/json");
        }
        let res = routes
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = res.status().as_u16();
        let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            },
        )
    }

    fn qr_frame(raw: &str, inverted: bool) -> Vec<u8> {
        let qr = qrcode::QrCode::new(raw).unwrap();
        let size = (qr.width() + 8) * 6;
        let mut frame = (size as u32).to_le_bytes().repeat(2);
        for y in 0..size {
            for x in 0..size {
                let inside = 4..qr.width() + 4;
                let dark = inside.contains(&(x / 6))
                    && inside.contains(&(y / 6))
                    && qr[(x / 6 - 4, y / 6 - 4)] == qrcode::Color::Dark;
                frame.push(if dark ^ inverted { 0 } else { 255 });
            }
        }
        frame
    }

    #[test]
    fn lpa_prefix_is_normalized_without_changing_matching_id() {
        assert_eq!(
            extract_lpa("  lPa:1$smdp.example.com$Test-Case \n").as_deref(),
            Some("LPA:1$smdp.example.com$Test-Case")
        );
        assert_eq!(
            extract_lpa("LPA:1$smdp.example.com").as_deref(),
            Some("LPA:1$smdp.example.com")
        );
        for invalid in [
            "",
            "LPA:1$",
            "LPA:1$$token",
            "LPA:1$ $foo",
            "LPA:2$smdp.example.com$foo",
        ] {
            assert_eq!(extract_lpa(invalid), None);
        }
    }

    #[tokio::test]
    async fn esim_qr_decodes_canvas_frames_offline() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app);
        let path = "/api/esim/decode-qr";
        let post = |frame| api_request(&routes, &token, "POST", path, frame);
        let code = "LPA:1$smdp.example.com$TEST-MATCHING-ID";
        assert_eq!(
            api_request(&routes, "", "POST", path, qr_frame(code, false))
                .await
                .0,
            401
        );
        for inverted in [false, true] {
            assert_eq!(
                post(qr_frame(code, inverted)).await,
                (200, json!({"ok":true, "raw":code, "lpa":code}))
            );
        }
        let raw = "https://example.com/info";
        assert_eq!(
            post(qr_frame(raw, false)).await,
            (200, json!({"ok":true, "raw":raw, "lpa":null}))
        );
        let mut blank = 64u32.to_le_bytes().repeat(2);
        blank.resize(8 + 64 * 64, 255);
        assert_eq!(
            post(blank.clone()).await,
            (
                422,
                json!({"error":"未识别到二维码，请对准二维码重新拍摄或裁切后重试"})
            )
        );
        blank.pop();
        for invalid in [
            vec![0; 7],
            15u32.to_le_bytes().repeat(2),
            1601u32.to_le_bytes().repeat(2),
            blank,
        ] {
            let (status, value) = post(invalid).await;
            assert_eq!(status, 400);
            assert!(value["error"].is_string());
        }
        assert_eq!(post(vec![0; 2 * 1024 * 1024 + 1]).await.0, 413);
    }

    #[tokio::test]
    async fn apn_profile_routes_persist_switch_and_redact_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let app = App::new(Mode::Takeover, path.clone(), AppConfig::default()).unwrap();
        app.snapshot.send_modify(|s| s.modem.roaming = Some(true));
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        let post = |path: &'static str, data: Value| {
            api_request(&routes, &token, "POST", path, data.to_string())
        };
        let upsert = "/api/modem/apn/upsert";
        let select = "/api/modem/apn/select";
        let delete = "/api/modem/apn/delete";
        let mut p = json!({"id":"a","name":"移动","apn":"cmnet","username":"user","password":"secret","auth":"both","ip_type":"ipv6"});
        assert_eq!(
            post(upsert, json!({"profile":p,"activate":true})).await.0,
            200
        );
        assert_eq!(app.status().modem.active_apn_name.as_deref(), Some("移动"));
        assert_eq!(
            post(
                upsert,
                json!({"profile":{"id":"b","name":"联通","apn":"3gnet"}})
            )
            .await
            .0,
            200
        );
        let (status, view) =
            api_request(&routes, &token, "GET", "/api/config", Body::empty()).await;
        assert_eq!(status, 200);
        let profiles = &view["modem"]["apn_profiles"];
        assert_eq!(profiles[0]["has_password"], true);
        assert_eq!(profiles[1]["has_password"], false);
        assert!(profiles[0].get("password").is_none() && !view.to_string().contains("secret"));
        assert_eq!(
            api_request(&routes, &token, "PUT", "/api/config", view.to_string())
                .await
                .0,
            200
        );
        p["name"] = json!("移动 2");
        p.as_object_mut().unwrap().remove("password");
        assert_eq!(
            post(upsert, json!({"profile":p, "preserve_password":true}))
                .await
                .0,
            200
        );
        let saved = AppConfig::load(&path).unwrap();
        let opt = modem::dial_options(&saved.modem);
        assert_eq!(opt.apn.as_deref(), Some("cmnet"));
        assert_eq!(opt.username.as_deref(), Some("user"));
        assert_eq!(opt.password.as_deref(), Some("secret"));
        assert_eq!((opt.auth, opt.ip_type), (ApnAuth::Both, ApnIpType::Ipv6));
        let reloaded = App::new(Mode::Monitor, path.clone(), saved).unwrap();
        let m = reloaded.status().modem;
        assert_eq!(m.active_apn_name.as_deref(), Some("移动 2"));
        assert_eq!(m.active_apn_id.as_deref(), Some("a"));
        assert_eq!(m.apn.as_deref(), Some("cmnet"));
        for req in [
            IpcRequest::SelectApnProfile { id: None },
            IpcRequest::DeleteApnProfile { id: "a".into() },
            IpcRequest::UpsertApnProfile {
                profile: serde_json::from_value(p.clone()).unwrap(),
                activate: false,
                preserve_password: false,
            },
        ] {
            assert!(matches!(
                reloaded.dispatch(1, req).await,
                IpcResponse::Error {
                    code: ErrorCode::Unsupported,
                    ..
                }
            ));
        }
        let mut config = reloaded.config();
        config.modem.apn_profiles[0].name = "changed".into();
        assert!(reloaded.configure(config).await.is_err());
        assert_eq!(post(upsert, json!({"profile":p})).await.0, 200);
        assert!(app.config().modem.apn_profiles[0].password.is_none());
        for route in [delete, select] {
            let (status, error) = post(route, json!({"id":"missing"})).await;
            assert_eq!(status, 400);
            assert_eq!(error["message"], "未找到该 APN 配置");
        }
        assert_eq!(post(select, json!({"id":"b"})).await.0, 200);
        assert_eq!(app.status().modem.apn.as_deref(), Some("3gnet"));
        assert_eq!(post("/api/modem/apn", json!({"apn":"quick"})).await.0, 200);
        assert!(app.status().modem.active_apn_id.is_none());
        assert_eq!(post(select, json!({"id":null})).await.0, 200);
        assert!(app.status().modem.apn.is_none());
        assert_eq!(post(select, json!({"id":"a"})).await.0, 200);
        assert_eq!(post(delete, json!({"id":"a"})).await.0, 200);
        let saved = AppConfig::load(&path).unwrap();
        assert_eq!(saved.modem.apn_profiles.len(), 1);
        assert!(saved.modem.active_apn_id.is_none());
        assert!(app.status().modem.apn.is_none());
    }

    #[tokio::test]
    async fn power_routes_authenticate_validate_and_publish_live_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let (app, _) = power_control::tests::fixture(path.clone(), AppConfig::default());
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        let post = |op: &str, body: Value, auth: bool| {
            let mut request = axum::extract::Request::builder()
                .method("POST")
                .uri(format!("/api/power/{op}"))
                .header("host", "localhost");
            if auth {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            routes
                .clone()
                .oneshot(request.body(Body::from(body.to_string())).unwrap())
        };
        for (op, body) in [
            ("typec-role", json!({"to_source": true})),
            ("powerbank", json!({"enabled": true})),
            ("usb-mode", json!({"mode": "charging"})),
        ] {
            assert_eq!(post(op, body.clone(), false).await.unwrap().status(), 401);
            assert_eq!(post(op, json!({}), true).await.unwrap().status(), 400);
            let response = post(op, body, true).await.unwrap();
            assert_eq!(response.status(), 200);
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"ok":true})
            );
            if op == "typec-role" {
                assert!(!path.exists());
                assert_eq!(
                    app.status().battery.typec_power_role,
                    mu5250_proto::telemetry::TypecPowerRole::Source
                );
            }
        }
        let response = post("usb-mode", json!({"mode":"debug"}), true)
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["message"],
            "请先关闭充电宝模式"
        );
        assert_eq!(
            post("usb-mode", json!({"mode":"invalid"}), true)
                .await
                .unwrap()
                .status(),
            400
        );
        let power = AppConfig::load(&path).unwrap().power;
        assert!(power.powerbank_enabled);
        assert_eq!(power.usb_mode, Some(UsbMode::Charging));
        assert_eq!(
            post("powerbank", json!({"enabled":false}), true)
                .await
                .unwrap()
                .status(),
            200
        );
        for mode in [UsbMode::Auto, UsbMode::Rndis, UsbMode::Debug] {
            assert_eq!(
                post("usb-mode", json!({"mode":mode}), true)
                    .await
                    .unwrap()
                    .status(),
                200
            );
            assert_eq!(app.status().battery.usb_mode, Some(mode));
            assert_eq!(AppConfig::load(&path).unwrap().power.usb_mode, Some(mode));
        }
    }

    #[tokio::test]
    async fn wifi_acl_updates_persist_and_roll_back_without_restarting_ap() {
        struct Hotspot(Arc<std::sync::Mutex<Vec<String>>>);
        impl Device for Hotspot {
            fn read(&self, path: &str) -> Option<String> {
                match path {
                    "/tmp/mu5250/hostapd/wlan2" => Some(String::new()),
                    "/data/vendor/wifi/hostapd-wlan2.conf" => {
                        Some("ssid=Factory\nwpa_passphrase=factory-key\n".into())
                    }
                    _ => None,
                }
            }
            fn mkdir(&self, _: &str) -> Result<()> {
                Ok(())
            }
            fn save(&self, path: &str, data: &[u8]) -> Result<()> {
                assert_eq!(path, "/tmp/mu5250/hostapd.deny");
                self.0
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(data.to_owned())?);
                Ok(())
            }
            fn run(&self, p: &str, args: &[&str]) -> Result<String> {
                assert_eq!(p, "hostapd_cli");
                self.0.lock().unwrap().push(args[4..].join(" "));
                Ok("OK\n".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let path = dir.path().join("config.toml");
        let app = App::new_with_device(
            Mode::Takeover,
            path.clone(),
            AppConfig::default(),
            Box::new(Hotspot(log.clone())),
        )
        .unwrap();
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        let post = |op, mac: &str| {
            let request = axum::extract::Request::builder()
                .method("POST")
                .uri(format!("/api/wifi/blacklist/{op}"))
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(json!({"mac":mac}).to_string()))
                .unwrap();
            routes.clone().oneshot(request)
        };
        let mac = "02:03:04:05:aa:bb";
        assert_eq!(
            post("add", "00:00:00:00:00:00").await.unwrap().status(),
            400
        );
        assert_eq!(
            post("add", &mac.to_uppercase()).await.unwrap().status(),
            200
        );
        assert_eq!(post("add", mac).await.unwrap().status(), 200);
        assert_eq!(AppConfig::load(&path).unwrap().wifi.blacklist, [mac]);
        assert_eq!(app.status().wifi.blacklist, [mac]);
        assert_eq!(post("remove", mac).await.unwrap().status(), 200);
        assert!(app.status().wifi.blacklist.is_empty());
        assert!(AppConfig::load(&path).unwrap().wifi.blacklist.is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            [
                format!("{mac}\n"),
                format!("deny_acl ADD_MAC {mac}"),
                format!("deauthenticate {mac}"),
                format!("disassociate {mac}"),
                String::new(),
                format!("deny_acl DEL_MAC {mac}"),
            ]
        );
        std::fs::write(&path, "[invalid").unwrap();
        assert_eq!(post("add", mac).await.unwrap().status(), 502);
        assert!(app.config().wifi.blacklist.is_empty());
        assert!(log
            .lock()
            .unwrap()
            .ends_with(&[String::new(), format!("deny_acl DEL_MAC {mac}")]));
        assert!(
            matches!(app.dispatch(1,IpcRequest::GetWifiCredentials).await,
            IpcResponse::WifiCredentials { ssid, passphrase: Some(pass), .. }
                if ssid == "Factory" && pass == "factory-key")
        );
        assert_eq!(
            dispatch(&app, IpcRequest::GetWifiCredentials)
                .await
                .status(),
            403
        );
        let request = axum::extract::Request::builder()
            .uri("/api/config")
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = routes.oneshot(request).await.unwrap();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        assert!(serde_json::from_slice::<AppConfig>(&bytes)
            .unwrap()
            .wifi
            .passphrase
            .is_none());
    }

    async fn expect_radio(io: &mut mu5250_qmi::mock::Mock, mode: u16, lte: &[u16], nr: &[u16]) {
        use mu5250_qmi::codec::TlvBuilder;

        let pref = io.reply(0x33, TlvBuilder::new()).await;
        assert_eq!(pref.tlvs.u16(0x11).unwrap(), mode);
        let bands = io.reply(0x33, TlvBuilder::new()).await;
        for (tag, expected) in [(0x24, lte), (0x2f, nr), (0x30, nr)] {
            let mask = bands.tlvs.require(tag).unwrap();
            let actual: Vec<_> = (0..mask.len() * 8)
                .filter(|i| mask[i / 8] & (1 << (i % 8)) != 0)
                .map(|i| i as u16 + 1)
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn high_speed_rail_restores_bands_and_yields_to_manual_radio_changes() {
        use mu5250_qmi::{
            mock::Mock,
            nas::{DEFAULT_LTE, DEFAULT_NR},
        };

        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.modem.network_mode = NetworkMode::LteOnly;
        let (mut app, device) =
            power_control::tests::fixture(dir.path().join("config.toml"), config);
        let (nas, mut io) = Mock::pair::<3>();
        Arc::get_mut(&mut app.0).unwrap().radio_client = Some(nas);
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        let rail = "high-speed-rail";
        let enable = || {
            (
                rail,
                json!({"mode": "on"}),
                0x58,
                ModemConfig::HSR_LTE_BANDS,
                ModemConfig::HSR_NR_BANDS,
            )
        };
        for (op, body, mode, lte, nr) in [
            enable(),
            (rail, json!({"mode": "off"}), 0x10, DEFAULT_LTE, DEFAULT_NR),
            enable(),
            (rail, json!({"mode": "auto"}), 0x10, DEFAULT_LTE, DEFAULT_NR),
            enable(),
            ("mode", json!({"mode": "5g"}), 0x40, DEFAULT_LTE, DEFAULT_NR),
            enable(),
            ("bands", json!({"lte": [3], "nr": [78]}), 0x40, &[3], &[78]),
            enable(),
            ("unlock-bands", json!({}), 0x40, DEFAULT_LTE, DEFAULT_NR),
        ] {
            let before = app.config().modem;
            let request = axum::extract::Request::builder()
                .method("POST")
                .uri(format!("/api/modem/{op}"))
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap();
            let radio = expect_radio(&mut io, mode, lte, nr);
            let (response, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(routes.clone().oneshot(request), radio)
            })
            .await
            .unwrap();
            assert_eq!(response.unwrap().status(), 200, "{op}");
            let enabled = mode == 0x58;
            let saved = AppConfig::load(&app.path).unwrap().modem;
            assert_eq!(saved, app.config().modem);
            let expected = if enabled {
                HighSpeedRailMode::On
            } else if body["mode"] == "auto" {
                HighSpeedRailMode::Auto
            } else {
                HighSpeedRailMode::Off
            };
            assert_eq!(saved.high_speed_rail, expected);
            assert_eq!(app.status().modem.high_speed_rail_mode, expected);
            assert_eq!(app.status().modem.high_speed_rail, enabled);
            assert_eq!(
                device.number("/proc/sys/net/ipv4/tcp_keepalive_time"),
                Some(if enabled { 45 } else { 120 })
            );
            assert_eq!(
                device.number("/proc/sys/net/ipv4/tcp_retries2"),
                Some(if enabled { 8 } else { 15 })
            );
            if op == rail {
                assert_eq!(saved.network_mode, before.network_mode);
                assert_eq!(saved.bands, before.bands);
                let (restarted, _) = power_control::tests::fixture(
                    app.path.clone(),
                    AppConfig::load(&app.path).unwrap(),
                );
                assert_eq!(restarted.status().modem.high_speed_rail_mode, expected);
                assert_eq!(restarted.status().modem.high_speed_rail, enabled);
            }
        }
        assert_eq!(app.config().modem.network_mode, NetworkMode::NrOnly);
        assert_eq!(app.config().modem.bands, BandSelection::default());
    }

    #[tokio::test]
    async fn hsr_auto_retries_nas_and_restores_active_state_after_failed_save() {
        use mu5250_proto::telemetry::CellTelemetry;
        use mu5250_qmi::{codec::TlvBuilder, mock::Mock};

        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.modem.network_mode = NetworkMode::LteOnly;
        config.modem.bands = BandSelection {
            lte: vec![3],
            nr: vec![78],
        };
        let (mut app, device) =
            power_control::tests::fixture(dir.path().join("config.toml"), config);
        let (nas, mut io) = Mock::pair::<3>();
        Arc::get_mut(&mut app.0).unwrap().radio_client = Some(nas);
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        let post = |mode: &str| {
            let request = axum::extract::Request::builder()
                .method("POST")
                .uri("/api/modem/high-speed-rail")
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(json!({"mode":mode}).to_string()))
                .unwrap();
            routes.clone().oneshot(request)
        };
        assert_eq!(post("auto").await.unwrap().status(), 200);
        let c = app.config().modem;
        let start = Instant::now();
        let tick = async |s, hst, pci| {
            app.snapshot.send_modify(|snapshot| {
                snapshot.modem.hst_detected = hst;
                snapshot.modem.primary = Some(CellTelemetry {
                    pci: Some(pci),
                    ..Default::default()
                });
            });
            app.state
                .lock()
                .await
                .tick_hsr(&app, &c, start + Duration::from_secs(s))
                .await;
        };
        let check = |active| {
            let modem = app.status().modem;
            assert_eq!(modem.high_speed_rail_mode, HighSpeedRailMode::Auto);
            assert_eq!(modem.high_speed_rail, active);
            assert_eq!(app.config().modem, c);
            assert_eq!(
                device.number("/proc/sys/net/ipv4/tcp_retries2"),
                Some(if active { 8 } else { 15 })
            );
        };
        let rail = ModemConfig::HSR_LTE_BANDS;
        let nr = ModemConfig::HSR_NR_BANDS;
        timeout(Duration::from_secs(5), async {
            tick(0, true, 1).await;
            tick(30, true, 2).await;
            // 频段下发失败时先恢复制式，下一轮继续重试。
            tokio::join!(tick(60, true, 3), async {
                let pref = io.reply(0x33, TlvBuilder::new()).await;
                assert_eq!(pref.tlvs.u16(0x11).unwrap(), 0x58);
                let bands = io.next().await;
                io.emit(
                    2,
                    bands.txn_id,
                    bands.msg_id,
                    TlvBuilder::new().put(2, [1, 0, 3, 0]),
                );
                let restored = io.reply(0x33, TlvBuilder::new()).await;
                assert_eq!(restored.tlvs.u16(0x11).unwrap(), 0x10);
            });
            assert!(!app.status().modem.high_speed_rail);
            assert_eq!(device.number("/proc/sys/net/ipv4/tcp_retries2"), None);
            tokio::join!(tick(62, true, 3), expect_radio(&mut io, 0x58, rail, nr));
            assert_eq!(post("auto").await.unwrap().status(), 200);
            check(true);
            tick(70, false, 4).await;
            std::fs::write(&app.path, "[invalid").unwrap();
            let (response, ()) = tokio::join!(post("off"), async {
                expect_radio(&mut io, 0x10, &[3], &[78]).await;
                expect_radio(&mut io, 0x58, rail, nr).await;
            });
            assert_eq!(response.unwrap().status(), 502);
            check(true);
            tick(309, false, 4).await;
            check(true);
            tokio::join!(
                tick(310, false, 4),
                expect_radio(&mut io, 0x10, &[3], &[78])
            );
            check(false);
            app.config().save(&app.path).unwrap();
            assert_eq!(
                app.dispatch(
                    1,
                    IpcRequest::SetNetworkMode {
                        mode: c.network_mode
                    }
                )
                .await,
                IpcResponse::Ok
            );
            assert_eq!(
                app.status().modem.high_speed_rail_mode,
                HighSpeedRailMode::Off
            );
            assert_eq!(
                AppConfig::load(&app.path).unwrap().modem.high_speed_rail,
                HighSpeedRailMode::Off
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn modem_settings_are_saved_and_published_while_roaming_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = AppConfig::default();
        c.modem.apn = Some("initial".into());
        c.modem.roaming = true;
        let app = App::new(Mode::Takeover, dir.path().join("config.toml"), c).unwrap();
        assert_eq!(app.status().modem.apn.as_deref(), Some("initial"));
        assert!(app.status().modem.roaming_enabled);
        app.snapshot.send_modify(|s| {
            s.modem.roaming = Some(true);
            s.modem.connected = true;
            s.modem.ipv4 = Some([192, 0, 2, 1].into());
        });
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let routes = router(app.clone());
        for (path, body, expected) in [
            ("roaming", json!({"enabled":false}), Some("initial")),
            ("apn", json!({"apn":"cmnet"}), Some("cmnet")),
            ("apn", json!({"apn":"cmnet"}), Some("cmnet")),
            ("apn", json!({"apn":null}), None),
        ] {
            let req = axum::extract::Request::builder()
                .method("POST")
                .uri(format!("/api/modem/{path}"))
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap();
            assert_eq!(routes.clone().oneshot(req).await.unwrap().status(), 200);
            let m = app.status().modem;
            assert_eq!(m.apn.as_deref(), expected);
            assert_eq!(m.roaming, Some(true));
            assert!(!m.roaming_enabled && !m.connected && m.ipv4.is_none());
            let saved = AppConfig::load(&app.path).unwrap().modem;
            assert_eq!(saved, app.config().modem);
            assert_eq!(saved.apn, m.apn);
            assert!(!saved.roaming);
            assert!(app.state.lock().await.last_dial.is_none());
        }
    }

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
        let server = tokio::spawn(serve(listener, shared));
        let token = app.auth.login("mu5250".into()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let c = reqwest::Client::builder()
            .no_proxy()
            .default_headers(headers)
            .build()
            .unwrap();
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
        let history: Value = c
            .get(url("/api/traffic/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(history["result"], "traffic_history");
        assert_eq!(history["history"]["daily"], json!([]));
        let device: Value = c
            .get(url("/api/device/identity"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(device["result"], "device_identity");
        assert_eq!(device["identity"]["model"], "MU5250");
        assert_eq!(device["identity"]["rated_wh"], "38.32Wh");
        assert_eq!(
            c.get(url("/api/wifi/credentials"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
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
        for (route, body, expected) in [
            (
                "/api/wifi/blacklist/add",
                json!({"mac":"02:00:00:00:00:01"}),
                409,
            ),
            (
                "/api/wifi/blacklist/remove",
                json!({"mac":"02:00:00:00:00:01"}),
                409,
            ),
            ("/api/modem/redial", json!({}), 409),
            ("/api/modem/roaming", json!({"enabled":true}), 409),
            ("/api/modem/roaming", json!({"enabled":"on"}), 400),
            ("/api/modem/high-speed-rail", json!({"mode":"on"}), 409),
            ("/api/modem/high-speed-rail", json!({"mode":"auto"}), 409),
            ("/api/modem/high-speed-rail", json!({"mode":"off"}), 409),
            ("/api/modem/high-speed-rail", json!({"mode":"other"}), 400),
            ("/api/modem/high-speed-rail", json!({"mode":true}), 400),
            ("/api/modem/high-speed-rail", json!({"enabled":true}), 400),
            ("/api/modem/high-speed-rail", json!({}), 400),
            ("/api/modem/apn", json!({"apn":null}), 409),
            ("/api/modem/apn", json!({"apn":"bad apn"}), 400),
        ] {
            assert_eq!(
                c.post(url(route))
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                expected,
                "{route}"
            );
        }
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
        let unauthenticated = tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws")).await;
        assert!(
            matches!(unauthenticated, Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
        );
        let mut req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        req.headers_mut()
            .insert("cookie", format!("mu5250_session={token}").parse().unwrap());
        let (mut sock, _) = tokio_tungstenite::connect_async(req).await.unwrap();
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
        sock.send(WireMessage::Binary(vec![0; 65537].into()))
            .await
            .unwrap();
        let result = timeout(Duration::from_secs(2), sock.next()).await.unwrap();
        assert!(matches!(
            result,
            None | Some(Err(_)) | Some(Ok(WireMessage::Close(_)))
        ));
        server.abort()
    }

    fn test_app(dir: &tempfile::TempDir) -> App {
        App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn strict_host_origin_public_routes_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(&dir);
        app.config
            .send_modify(|c| c.lan.address = [10, 7, 1, 1].into());
        let routes = router(app);
        let check = |host: &str, path: &str, method: &str, expect: u16| {
            let routes = routes.clone();
            let mut req = axum::extract::Request::builder().method(method).uri(path);
            if !host.is_empty() {
                req = req.header("host", host);
            }
            let req = req.body(Body::empty()).unwrap();
            async move {
                let r = routes.oneshot(req).await.unwrap();
                assert_eq!(r.status(), expect);
                assert_eq!(r.headers()["x-frame-options"], "DENY");
                assert_eq!(r.headers()["x-content-type-options"], "nosniff");
                assert_eq!(r.headers()["referrer-policy"], "no-referrer");
            }
        };
        for host in [
            "localhost",
            "127.0.0.1:80",
            "[::1]",
            "[::1]:8080",
            "10.7.1.1",
        ] {
            for p in ["/", "/api/health", "/api/auth/status"] {
                check(host, p, "GET", 200).await;
            }
            for p in ["/api/traffic/history", "/api/device/identity"] {
                check(host, p, "GET", 401).await;
            }
            for p in ["/api/wifi/blacklist/add", "/api/wifi/blacklist/remove"] {
                check(host, p, "POST", 401).await;
            }
        }
        for bad in [
            "",
            "localhost.",
            "localhost:",
            "localhost:65536",
            "::1",
            "192.168.0.1",
            "localhost.invalid",
            "127.0.0.2",
            "user@localhost",
            "[::1]:80:80",
        ] {
            check(bad, "/", "GET", 403).await;
        }
        let mut headers = HeaderMap::new();
        headers.append("host", "localhost".parse().unwrap());
        headers.append("host", "localhost".parse().unwrap());
        assert!(!same_origin(&headers, [10, 7, 1, 1].into()));
        check("localhost", "/api/auth/logout", "POST", 200).await;
        for (p, m) in [
            ("/api/config", "PUT"),
            ("/api/status", "GET"),
            ("/api/ws", "GET"),
            ("/api/auth/password", "POST"),
            ("/api/health", "POST"),
            ("/api/future", "GET"),
        ] {
            check("localhost", p, m, 401).await;
        }
    }
    #[tokio::test]
    async fn session_cookie_bearer_logout_password_rotation_and_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(&dir);
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(serve(tcp, app));
        let c = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = |p: &str| format!("http://{addr}/api/{p}");
        let state_res = c.get(url("auth/status")).send().await.unwrap();
        assert!(state_res.headers().get("set-cookie").is_none());
        let state = state_res.json::<Value>().await.unwrap();
        assert_eq!(
            state,
            json!({"authenticated":false,"default_password":true})
        );
        let login = |pw: &str| {
            c.post(url("auth/login"))
                .json(&json!({"password":pw}))
                .send()
        };
        assert_eq!(login("bad").await.unwrap().status(), 401);
        assert_eq!(login("bad").await.unwrap().status(), 429);
        tokio::time::sleep(Duration::from_millis(260)).await;
        let r = login("mu5250").await.unwrap();
        let cookie = r.headers()["set-cookie"].to_str().unwrap().to_owned();
        assert!(cookie.ends_with("; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000"));
        let cookie = cookie.split(';').next().unwrap();
        let token = r.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(cookie, format!("mu5250_session={token}"));
        let status_with_cookie = c
            .get(url("auth/status"))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            status_with_cookie.headers()["set-cookie"].to_str().unwrap(),
            format!("mu5250_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000")
        );
        assert_eq!(
            status_with_cookie.json::<Value>().await.unwrap(),
            json!({"authenticated":true,"default_password":true})
        );
        let status_with_bearer = c
            .get(url("auth/status"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert!(status_with_bearer.headers().get("set-cookie").is_none());
        assert_eq!(
            status_with_bearer.json::<Value>().await.unwrap(),
            json!({"authenticated":true,"default_password":true})
        );
        let status = || c.get(url("status")).bearer_auth(&token).send();
        assert_eq!(status().await.unwrap().status(), 200);
        assert_eq!(
            c.get(url("status"))
                .header("cookie", cookie)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let logout_res = c
            .post(url("auth/logout"))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(logout_res.status(), 200);
        assert_eq!(
            logout_res.headers()["set-cookie"].to_str().unwrap(),
            "mu5250_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"
        );
        assert_eq!(status().await.unwrap().status(), 401);
        let token = login("mu5250")
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let change = |pw: &str| {
            c.post(url("auth/password"))
                .bearer_auth(&token)
                .json(&json!({"current_password":pw,"new_password":"changed-secret"}))
                .send()
        };
        assert_eq!(change("bad").await.unwrap().status(), 401);
        tokio::time::sleep(Duration::from_millis(260)).await;
        assert_eq!(change("mu5250").await.unwrap().status(), 200);
        assert_eq!(
            c.get(url("status"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            c.get(url("auth/status"))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["default_password"],
            false
        );
        let saved = std::fs::read_to_string(dir.path().join("state/admin_password")).unwrap();
        assert!(!saved.contains("changed-secret"));
        let reloaded = test_app(&dir);
        assert!(!reloaded.auth.is_default());
        let mut old_headers = HeaderMap::new();
        old_headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(reloaded.auth.identify(&old_headers).is_none());
        let fresh = reloaded.auth.login("changed-secret".into()).await.unwrap();
        let reloaded_again = test_app(&dir);
        let mut fresh_headers = HeaderMap::new();
        fresh_headers.insert("cookie", format!("mu5250_session={fresh}").parse().unwrap());
        assert!(reloaded_again.auth.identify(&fresh_headers).is_some());
        assert!(reloaded_again.auth.login("mu5250".into()).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_limit_and_partial_header_deadline() {
        use tokio::net::TcpStream;
        let dir = tempfile::tempdir().unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(serve_limited(
            tcp,
            test_app(&dir),
            1,
            Duration::from_millis(500),
        ));
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
        let mut extra = TcpStream::connect(addr).await.unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), extra.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(
            timeout(Duration::from_secs(2), slow.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let r = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        server.abort();
    }
}
