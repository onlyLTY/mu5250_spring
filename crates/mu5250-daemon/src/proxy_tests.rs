use super::*;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{OriginalUri, Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use mu5250_sys::{firewall, Process};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex as StdMutex};
use tokio::net::TcpListener;
use tower::ServiceExt;

const CONFIG: &str = "/data/mu5250_spring/proxy/config.yaml";
const DNS: &str = "/tmp/mu5250/dnsmasq.conf";
const NFT: &str = "/tmp/mu5250/mu5250.nft";

#[derive(Clone, Default)]
struct Mock(Arc<StdMutex<Engine>>);

#[derive(Default)]
struct Engine {
    files: HashMap<String, String>,
    dns_starts: Vec<bool>,
    selected: String,
    mode: Value,
    reloads: usize,
    fail_reload: bool,
    offline: bool,
}

struct Running;
impl Process for Running {
    fn running(&mut self) -> bool {
        true
    }
    fn stop(&mut self) {}
}

impl Device for Mock {
    fn read(&self, path: &str) -> Option<String> {
        match path {
            "/data/mu5250_spring/bin/mihomo"
            | "/data/mu5250_spring/bin/dnsmasq"
            | firewall::CN4
            | firewall::CN6 => Some(String::new()),
            _ => self.0.lock().unwrap().files.get(path).cloned(),
        }
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn save(&self, path: &str, bytes: &[u8]) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .files
            .insert(path.to_owned(), std::str::from_utf8(bytes)?.to_owned());
        Ok(())
    }
    fn remove(&self, path: &str) {
        self.0.lock().unwrap().files.remove(path);
    }
    fn run(&self, _: &str, args: &[&str]) -> Result<String> {
        Ok(if args == ["-v"] {
            "Mihomo Meta v1.19.35 linux arm64"
        } else {
            ""
        }
        .into())
    }
    fn spawn(&self, path: &str, _: &[&str], _: &[(&str, &str)]) -> Result<Box<dyn Process>> {
        if path.ends_with("dnsmasq") {
            let mut engine = self.0.lock().unwrap();
            let proxy = engine.files[DNS].contains("server=127.0.0.1#1053");
            if proxy {
                assert!(engine.files[NFT].contains("tproxy to :7895"));
            }
            engine.dns_starts.push(proxy);
        }
        Ok(Box::new(Running))
    }
}

async fn clash(
    State(mock): State<Mock>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let mut engine = mock.0.lock().unwrap();
    if engine.offline {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let data = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    match (method, uri.path()) {
        (Method::GET, "/configs") => Json(json!({"mode":engine.mode})).into_response(),
        (Method::PATCH, "/configs") => {
            engine.mode = data["mode"].clone();
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::PUT, "/configs") => {
            assert_eq!(uri.query(), Some("force=true"));
            assert_eq!(data, json!({"path":CONFIG}));
            engine.reloads += 1;
            if std::mem::take(&mut engine.fail_reload) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::GET, "/proxies") => {
            Json(json!({"proxies":{"中 🚀":{"type":"Selector","now":engine.selected}}}))
                .into_response()
        }
        (Method::PUT, "/proxies/%E4%B8%AD%20%F0%9F%9A%80") => {
            assert_eq!(data, json!({"name":"港 / 1"}));
            engine.selected = data["name"].as_str().unwrap().to_owned();
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::GET, "/proxies/%E6%B8%AF%20%2F%201/delay") => {
            assert_eq!(
                uri.query(),
                Some("url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204&timeout=5000")
            );
            Json(json!({"delay":123})).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn fixture() -> (tempfile::TempDir, App, Mock, TcpListener) {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::default();
    let mut app = App::new_with_device(
        Mode::Takeover,
        dir.path().join("config.toml"),
        AppConfig::default(),
        Box::new(mock.clone()),
    )
    .unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let dns = TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::get_mut(&mut app.0).unwrap().controller =
        proxy::Controller::loopback(port, dns.local_addr().unwrap().port()).unwrap();
    let router = Router::new().fallback(clash).with_state(mock.clone());
    tokio::spawn(async move { axum::serve(tcp, router).await.unwrap() });
    (dir, app, mock, dns)
}

#[tokio::test]
async fn listening_controller_alone_does_not_keep_proxy_dns_active() {
    let (_dir, app, mock, dns) = fixture().await;
    let mut c = app.config();
    mock.save(CONFIG, b"proxies: []").unwrap();
    c.proxy.enabled = true;
    app.configure(c.clone()).await.unwrap();
    drop(dns);
    let mut rt = app.state.lock().await;
    let err = rt.supervise_proxy(&app, &c).await.unwrap_err();
    assert!(err.to_string().contains("Mihomo DNS"));
    assert_eq!(mock.0.lock().unwrap().dns_starts, [true, false]);
    assert!(!app.status().proxy.running);
    assert!(!mock.read(NFT).unwrap().contains("tproxy"));
    assert!(mock.read(DNS).unwrap().contains("server=223.5.5.5"));
}

#[tokio::test]
async fn dns_tracks_ready_proxy_stop_crash_and_controller_failure() {
    let (_dir, app, mock, _dns) = fixture().await;
    let mut c = app.config();
    mock.save(CONFIG, b"proxies: []").unwrap();
    app.state
        .lock()
        .await
        .sync_dns(&app, &c.lan, false)
        .unwrap();
    c.proxy.enabled = true;
    app.configure(c.clone()).await.unwrap();
    for _ in 0..3 {
        app.state
            .lock()
            .await
            .supervise_proxy(&app, &c)
            .await
            .unwrap();
    }
    c.proxy.mode = ProxyMode::Global;
    app.configure(c.clone()).await.unwrap();
    assert_eq!(mock.0.lock().unwrap().dns_starts, [false, true]);
    c.proxy.mode = ProxyMode::Direct;
    app.configure(c.clone()).await.unwrap();
    assert!(app.status().proxy.running);
    assert!(mock.read(DNS).unwrap().contains("cache-size=4000"));
    c.proxy.mode = ProxyMode::Rule;
    app.configure(c.clone()).await.unwrap();
    c.proxy.enabled = false;
    app.configure(c.clone()).await.unwrap();
    assert!(!app.status().proxy.running);
    assert_eq!(
        mock.0.lock().unwrap().dns_starts,
        [false, true, false, true, false]
    );
    c.proxy.enabled = true;
    app.configure(c.clone()).await.unwrap();
    let mut rt = app.state.lock().await;
    rt.services.stop("proxy");
    mock.remove(CONFIG);
    assert!(rt.supervise_proxy(&app, &c).await.is_err());
    assert!(mock.read(DNS).unwrap().contains("server=223.5.5.5"));
    assert!(!mock.read(NFT).unwrap().contains("tproxy"));
    mock.save(CONFIG, b"proxies: []").unwrap();
    rt.supervise_proxy(&app, &c).await.unwrap();
    assert!(mock.read(DNS).unwrap().contains("#1053"));
    mock.0.lock().unwrap().offline = true;
    assert!(rt.supervise_proxy(&app, &c).await.is_err());
    assert!(!rt.services.running("proxy"));
    assert!(!app.status().proxy.running);
    assert!(!mock.read(NFT).unwrap().contains("tproxy"));
    assert!(mock
        .read(DNS)
        .unwrap()
        .contains("dns-server,[2400:3200::1]"));
    assert_eq!(
        mock.0.lock().unwrap().dns_starts,
        [false, true, false, true, false, true, false, true, false]
    );
}

#[tokio::test]
async fn proxy_routes_guard_upload_reload_select_and_measure() {
    let (_dir, app, mock, _dns) = fixture().await;
    let token = app.auth.login("mu5250".into()).await.unwrap();
    let router = http::router(app.clone());
    let call = |method: &str, path: &str, body: String, auth: bool| {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/proxy/{path}"))
            .header("host", "localhost")
            .header("content-type", "application/json");
        if auth {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap());
        async move {
            let res = response.await.unwrap();
            let status = res.status().as_u16();
            let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    const GROUP: &str = "proxies/%E4%B8%AD%20%F0%9F%9A%80";
    const NODE: &str = "delay/%E6%B8%AF%20%2F%201";
    for (method, path) in [
        ("GET", "info"),
        ("GET", "status"),
        ("PUT", "config"),
        ("GET", "proxies"),
        ("PUT", GROUP),
        ("GET", NODE),
    ] {
        assert_eq!(call(method, path, String::new(), false).await.0, 401);
    }
    let get = |path| call("GET", path, String::new(), true);
    let upload = |body| call("PUT", "config", body, true);
    let info = get("info").await.1;
    assert_eq!(info["installed"], true);
    assert_eq!(info["version"], "v1.19.35");
    assert_eq!(info["has_config"], false);
    assert_eq!(info["status"], get("status").await.1);
    assert_eq!(get("proxies").await.0, 409);
    assert_eq!(get(NODE).await.0, 409);
    assert_eq!(upload("a".repeat(4 * 1024 * 1024 + 1)).await.0, 413);
    assert_eq!(upload("invalid".into()).await.0, 400);
    let mut large = String::from("proxies: []\n#");
    large.push_str(&"x".repeat(4 * 1024 * 1024 - large.len()));
    assert_eq!(upload(large).await, (200, json!({"ok":true})));
    assert_eq!(get("info").await.1["has_config"], true);
    assert_eq!(mock.0.lock().unwrap().reloads, 0);
    let mut c = app.config();
    c.proxy.enabled = true;
    app.configure(c).await.unwrap();
    assert_eq!(
        upload(json!({"content":"proxies: []\nlog-level: info"}).to_string())
            .await
            .0,
        200
    );
    assert_eq!(mock.0.lock().unwrap().reloads, 1);
    let old = mock.read(CONFIG).unwrap();
    mock.0.lock().unwrap().fail_reload = true;
    assert_eq!(upload(json!({"proxies":[]}).to_string()).await.0, 400);
    assert_eq!(mock.read(CONFIG).unwrap(), old);
    assert_eq!(mock.0.lock().unwrap().reloads, 3);
    assert_eq!(
        get("proxies").await.1["proxies"]["中 🚀"]["type"],
        "Selector"
    );
    assert_eq!(
        call("PUT", GROUP, json!({"name":"港 / 1"}).to_string(), true).await,
        (200, json!({"ok":true}))
    );
    assert_eq!(app.status().proxy.current_node.as_deref(), Some("港 / 1"));
    assert_eq!(get(NODE).await, (200, json!({"ok":true,"delay":123})));
    mock.0.lock().unwrap().offline = true;
    assert_eq!(get("proxies").await.0, 502);
    assert_eq!(get(NODE).await.0, 502);
}
