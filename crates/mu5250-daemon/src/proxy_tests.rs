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
    connections: Option<Value>,
    fail_connections: bool,
    fail_close_ids: Vec<String>,
    requests: Vec<(Method, String)>,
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
    engine.requests.push((method.clone(), uri.to_string()));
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
        (Method::GET, "/proxies") => Json(json!({
            "proxies": {
                "DIRECT": {"type": "Direct"},
                "港 / 1": {"type": "Shadowsocks", "history": [{"delay": 42}]},
                "NodeA": {"type": "VMess", "history": [{"delay": 88}]},
                "Auto / HK": {
                    "type": "URLTest",
                    "now": "NodeA",
                    "all": ["NodeA", "港 / 1"]
                },
                "中 🚀": {
                    "type": "Selector",
                    "now": engine.selected,
                    "all": ["港 / 1", "NodeA"]
                },
                "GLOBAL": {
                    "type": "Selector",
                    "now": "中 🚀",
                    "all": ["Auto / HK", "中 🚀", "DIRECT"]
                }
            }
        }))
        .into_response(),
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
        (Method::GET, "/proxies/NodeA/delay") => Json(json!({"delay":88})).into_response(),
        (Method::GET, "/group/Auto%20%2F%20HK/delay") => Json(json!({
            "NodeA": 88, "香港": 0, "": 1, "negative": -3, "float": 1.5,
            "overflow": 4294967296_u64, "string": "52", "missing": null
        }))
        .into_response(),
        (Method::GET, "/group/empty/delay") => Json(json!({})).into_response(),
        (Method::GET, "/group/invalid/delay") => Json(json!([])).into_response(),
        (Method::GET, "/group/timeout/delay") => StatusCode::GATEWAY_TIMEOUT.into_response(),
        (Method::GET, "/group/rejected/delay") => StatusCode::BAD_REQUEST.into_response(),
        (Method::GET, "/connections") => {
            if engine.fail_connections {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            if let Some(conns) = &engine.connections {
                return Json(conns.clone()).into_response();
            }
            Json(json!({
                "downloadTotal": 4321, "uploadTotal": 1234, "memory": 4567,
                "connections": [{"id": "a/b", "metadata": {"host": "example.com"}}]
            }))
            .into_response()
        }
        (Method::DELETE, "/connections") | (Method::POST, "/cache/fakeip/flush") => {
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::DELETE, path) if path.starts_with("/connections/") => {
            let encoded_id = &path["/connections/".len()..];
            if engine.fail_close_ids.iter().any(|bad| bad == encoded_id) {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else if encoded_id == "a%2Fb" || engine.connections.is_some() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        (Method::GET, "/rules") => Json(json!({
            "rules": [{"type": "Domain", "payload": "example.com", "proxy": "DIRECT"}]
        }))
        .into_response(),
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
    let dns_conf = mock.read(DNS).unwrap();
    assert!(dns_conf.contains("server=2400:3200::1"));
    assert!(dns_conf.contains("cache-size=4000"));
    assert!(dns_conf.contains("dhcp-option=option6:dns-server,[::]"));
    assert_eq!(
        mock.0.lock().unwrap().dns_starts,
        [false, true, false, true, false, true, false, true, false]
    );
}

async fn client(app: &App) -> impl AsyncFn(&str, &str, String, bool) -> (u16, Value) {
    let token = app.auth.login("mu5250".into()).await.unwrap();
    let router = http::router(app.clone());
    async move |method, path, body, auth| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if auth {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let res = router
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = res.status().as_u16();
        let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
        (
            status,
            serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
        )
    }
}

async fn start_proxy(app: &App, mock: &Mock) {
    mock.save(CONFIG, b"proxies: []").unwrap();
    let mut c = app.config();
    c.proxy.enabled = true;
    app.configure(c).await.unwrap();
    mock.0.lock().unwrap().requests.clear();
}

#[tokio::test]
async fn controller_routes_require_login_and_running_proxy() {
    let (_dir, app, mock, _dns) = fixture().await;
    let call = client(&app).await;
    let routes = [
        ("GET", "/api/proxy/delay/NodeA"),
        ("GET", "/api/proxy/group/empty/delay"),
        ("GET", "/api/proxy/connections"),
        ("DELETE", "/api/proxy/connections"),
        ("DELETE", "/api/proxy/connections/a%2Fb"),
        ("GET", "/api/proxy/rules"),
        ("POST", "/api/proxy/flush-fakeip"),
    ];
    for (method, path) in routes {
        assert_eq!(call(method, path, String::new(), false).await.0, 401);
        let (status, err) = call(method, path, String::new(), true).await;
        assert_eq!(status, 409);
        assert_eq!(err["message"], "代理尚未运行，请先启动代理");
    }
    assert!(mock.0.lock().unwrap().requests.is_empty());
    start_proxy(&app, &mock).await;
    mock.0.lock().unwrap().offline = true;
    for (method, path) in routes {
        assert_eq!(call(method, path, String::new(), true).await.0, 502);
    }
}

#[tokio::test]
async fn delay_routes_forward_query_and_filter_group_results() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    let call = client(&app).await;
    let get = async |path: &str| call("GET", path, String::new(), true).await;
    const CUSTOM: &str = "http%3A%2F%2Fexample.com%2Fping%3Fa%3D1%26b%3D2";
    const DEFAULT: &str = "https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";
    assert_eq!(
        get(&format!("/api/proxy/delay/NodeA?url={CUSTOM}&timeout=2345")).await,
        (200, json!({"ok":true,"delay":88}))
    );
    assert_eq!(
        get(&format!(
            "/api/proxy/group/Auto%20%2F%20HK/delay?url={CUSTOM}&timeout=12000"
        ))
        .await,
        (200, json!({"ok":true,"delays":{"NodeA":88,"香港":0}}))
    );
    assert_eq!(get("/api/proxy/delay/NodeA?url=&timeout=1").await.0, 200);
    assert_eq!(
        get("/api/proxy/group/empty/delay").await,
        (200, json!({"ok":true,"delays":{}}))
    );
    assert_eq!(
        mock.0.lock().unwrap().requests,
        [
            (
                Method::GET,
                format!("/proxies/NodeA/delay?url={CUSTOM}&timeout=2345")
            ),
            (
                Method::GET,
                format!("/group/Auto%20%2F%20HK/delay?url={CUSTOM}&timeout=10000")
            ),
            (
                Method::GET,
                format!("/proxies/NodeA/delay?url={DEFAULT}&timeout=500")
            ),
            (
                Method::GET,
                format!("/group/empty/delay?url={DEFAULT}&timeout=5000")
            ),
        ]
    );
    for (group, message) in [
        ("timeout", "策略组测速超时"),
        ("rejected", "策略组测速请求被拒绝"),
        ("invalid", "策略组测速失败"),
    ] {
        let (status, err) = get(&format!("/api/proxy/group/{group}/delay")).await;
        assert_eq!(status, 502);
        assert!(err["message"].as_str().unwrap().contains(message));
    }
}

#[tokio::test]
async fn invalid_controller_parameters_do_not_reach_mihomo() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    let call = client(&app).await;
    for route in ["delay/NodeA", "group/empty/delay"] {
        for query in [
            "url=ftp://example.com",
            "url=https://",
            "url=http:example.com",
            "url=http:example.com/path://something",
            "url=https:///example.com",
            "url=http://bad%20host",
            &format!("url=https://example.com/{}", "x".repeat(237)),
            "timeout=abc",
            "timeout=-1",
        ] {
            let path = format!("/api/proxy/{route}?{query}");
            assert_eq!(
                call("GET", &path, String::new(), true).await.0,
                400,
                "{path}"
            );
        }
    }
    for (method, path) in [
        ("GET", "/api/proxy/group/./delay"),
        ("GET", "/api/proxy/group/%2E%2E/delay"),
        ("GET", "/api/proxy/delay/.."),
        ("DELETE", "/api/proxy/connections/%2E"),
        ("DELETE", "/api/proxy/connections/.."),
    ] {
        assert_eq!(call(method, path, String::new(), true).await.0, 400);
    }
    assert!(mock.0.lock().unwrap().requests.is_empty());
    let boundary = format!(
        "/api/proxy/delay/NodeA?url=https://example.com/{}",
        "x".repeat(236)
    );
    assert_eq!(call("GET", &boundary, String::new(), true).await.0, 200);
}

#[tokio::test]
async fn controller_lists_connections_and_rules_and_forwards_actions() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    let call = client(&app).await;
    let send = async |method: &str, path: &str| call(method, path, String::new(), true).await;
    assert_eq!(
        send("GET", "/api/proxy/connections").await,
        (
            200,
            json!({
                "downloadTotal": 4321, "uploadTotal": 1234, "memory": 4567,
                "connections": [{"id": "a/b", "metadata": {"host": "example.com"}}]
            })
        )
    );
    assert_eq!(
        send("GET", "/api/proxy/rules").await,
        (
            200,
            json!({"rules":[{"type":"Domain","payload":"example.com","proxy":"DIRECT"}]})
        )
    );
    for (method, path) in [
        ("DELETE", "/api/proxy/connections/a%2Fb"),
        ("DELETE", "/api/proxy/connections"),
        ("POST", "/api/proxy/flush-fakeip"),
    ] {
        assert_eq!(send(method, path).await, (200, json!({"ok":true})));
    }
    assert_eq!(
        mock.0.lock().unwrap().requests,
        [
            (Method::GET, "/connections".into()),
            (Method::GET, "/rules".into()),
            (Method::DELETE, "/connections/a%2Fb".into()),
            (Method::DELETE, "/connections".into()),
            (Method::POST, "/cache/fakeip/flush".into()),
        ]
    );
}

#[tokio::test]
async fn subscription_refresh_preserves_private_settings_and_current_config() {
    const URL: &str = "https://example.com/sub?token=private";
    const SUB: &str = "/api/proxy/subscription";
    const FILE: &str = "/api/proxy/config";
    const INFO: &str = "/api/proxy/info";
    let (_dir, mut app, mock, _dns) = fixture().await;
    Arc::get_mut(&mut app.0).unwrap().subscription_source = Some(|url| {
        if url == URL {
            "proxies: []\nname: 香港".as_bytes()
        } else {
            b"invalid"
        }
    });
    let call = client(&app).await;
    let get = async |path: &str| call("GET", path, String::new(), true).await;
    let post = async |body: String| call("POST", SUB, body, true).await;
    let disk = || AppConfig::load(&app.path).unwrap();
    for (method, path) in [("GET", FILE), ("POST", SUB), ("DELETE", SUB)] {
        assert_eq!(call(method, path, String::new(), false).await.0, 401);
    }
    let (status, err) = get(FILE).await;
    assert_eq!(status, 404);
    assert_eq!(err["message"], "尚未导入代理配置");
    let (status, err) = post(String::new()).await;
    assert_eq!(status, 400);
    assert_eq!(err["message"], "请先填写订阅链接");

    assert_eq!(
        post(json!({"url":format!(" {URL} ")}).to_string()).await.0,
        200
    );
    let saved = disk().proxy;
    assert_eq!(saved.subscription_url, Some(URL.into()));
    assert!(saved.config_updated_at.is_some_and(|t| t > 0));
    let content = mock.read(CONFIG).unwrap();
    let info = get(INFO).await.1;
    assert_eq!(info["has_config"], true);
    assert_eq!(info["config_path"], CONFIG);
    assert_eq!(info["config_bytes"], content.len());
    assert_eq!(info["config_updated_at"], json!(saved.config_updated_at));
    assert_eq!(info["subscription_url"], URL);
    assert_eq!(
        info["subscription_url_masked"],
        "https://example.com/sub?***"
    );
    assert_eq!(
        get(FILE).await,
        (
            200,
            json!({"path":CONFIG,"bytes":content.len(),"content":content})
        )
    );

    let mut form = get("/api/config").await.1;
    assert!(form["proxy"].get("subscription_url").is_none());
    form["proxy"]["config_updated_at"] = json!(1);
    form["screen"]["timeout_secs"] = json!(90);
    assert_eq!(
        call("PUT", "/api/config", form.to_string(), true).await.0,
        200
    );
    assert_eq!(disk().screen.timeout_secs, 90);
    assert_eq!(disk().proxy, saved);
    assert_eq!(
        post(json!({"url":"https://example.com/invalid"}).to_string())
            .await
            .0,
        400
    );
    assert_eq!(disk().proxy, saved);
    assert_eq!(mock.read(CONFIG).unwrap(), content);

    for body in ["", "{}", r#"{"url":"  "}"#] {
        mock.remove(CONFIG);
        assert_eq!(post(body.into()).await.0, 200);
        assert_eq!(mock.read(CONFIG).unwrap(), content);
    }
    assert_eq!(call("PUT", FILE, "proxies: []".into(), true).await.0, 200);
    let imported = mock.read(CONFIG).unwrap();
    assert_ne!(imported, content);
    let updated = disk().proxy;
    assert_eq!(updated.subscription_url, saved.subscription_url);
    assert_eq!(
        call("DELETE", SUB, String::new(), true).await,
        (200, json!({"ok":true}))
    );
    assert_eq!(disk().proxy.subscription_url, None);
    assert_eq!(disk().proxy.config_updated_at, updated.config_updated_at);
    let info = get(INFO).await.1;
    assert_eq!(info.get("subscription_url"), Some(&Value::Null));
    assert_eq!(info.get("subscription_url_masked"), Some(&Value::Null));
    assert_eq!(post("{}".into()).await.0, 400);
    assert_eq!(get(FILE).await.1["content"], imported);
}

#[tokio::test]
async fn proxy_routes_guard_upload_reload_select_and_measure() {
    let (_dir, app, mock, _dns) = fixture().await;
    let request = client(&app).await;
    let call = async |method: &str, path: &str, body: String, auth: bool| {
        request(method, &format!("/api/proxy/{path}"), body, auth).await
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
    assert!(AppConfig::load(&app.path)
        .unwrap()
        .proxy
        .config_updated_at
        .is_some());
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
        (200, json!({"ok":true,"closed_connections":0}))
    );
    assert_eq!(app.status().proxy.current_node.as_deref(), Some("港 / 1"));
    assert_eq!(get(NODE).await, (200, json!({"ok":true,"delay":123})));
    mock.0.lock().unwrap().offline = true;
    assert_eq!(get("proxies").await.0, 502);
    assert_eq!(get(NODE).await.0, 502);
}

#[tokio::test]
async fn ipc_tracks_proxy_configured_lifecycle_and_initial_state() {
    let (_dir, app, mock, _dns) = fixture().await;
    assert_eq!(app.status().proxy, ProxyTelemetry::default());

    app.import_proxy(Bytes::from_static(b"proxies: []"))
        .await
        .unwrap();
    assert_eq!(
        app.status().proxy,
        ProxyTelemetry {
            running: false,
            configured: true,
            engine: Some(ProxyEngine::Mihomo),
            mode: Some(ProxyMode::Rule),
            current_node: None,
        }
    );

    assert_eq!(
        app.dispatch(
            1,
            IpcRequest::StartProxy {
                engine: ProxyEngine::Mihomo,
            },
        )
        .await,
        IpcResponse::Ok
    );
    let running = app.status().proxy;
    assert!(running.running);
    assert!(running.configured);
    assert_eq!(running.engine, Some(ProxyEngine::Mihomo));
    assert_eq!(running.mode, Some(ProxyMode::Rule));

    assert_eq!(
        app.dispatch(2, IpcRequest::StopProxy).await,
        IpcResponse::Ok
    );
    assert_eq!(
        app.status().proxy,
        ProxyTelemetry {
            running: false,
            configured: true,
            engine: Some(ProxyEngine::Mihomo),
            mode: Some(ProxyMode::Rule),
            current_node: None,
        }
    );

    // 接管模式重启时若配置已存在，初始快照即标记 configured = true。
    let restart_dir = tempfile::tempdir().unwrap();
    let restarted = App::new_with_device(
        Mode::Takeover,
        restart_dir.path().join("config.toml"),
        AppConfig::default(),
        Box::new(mock),
    )
    .unwrap();
    assert_eq!(
        restarted.status().proxy,
        ProxyTelemetry {
            running: false,
            configured: true,
            engine: Some(ProxyEngine::Mihomo),
            mode: Some(ProxyMode::Rule),
            current_node: None,
        }
    );
}

#[tokio::test]
async fn ipc_proxy_groups_select_and_group_delay_commands() {
    let (_dir, app, mock, _dns) = fixture().await;
    for (id, req) in [
        (1, IpcRequest::ListProxyGroups),
        (
            2,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        ),
        (
            3,
            IpcRequest::MeasureProxyGroupDelay {
                group: "Auto / HK".into(),
            },
        ),
    ] {
        let res = app.dispatch(id, req).await;
        assert!(
            matches!(
                res,
                IpcResponse::Error {
                    code: ErrorCode::Busy,
                    ref message,
                } if message == "代理尚未运行，请先启动代理"
            ),
            "unexpected stopped response: {res:?}"
        );
    }

    start_proxy(&app, &mock).await;

    match app.dispatch(4, IpcRequest::ListProxyGroups).await {
        IpcResponse::ProxyGroups { groups } => {
            let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
            assert_eq!(names, vec!["中 🚀", "Auto / HK", "GLOBAL"]);
            assert!(groups[0].selectable);
            assert_eq!(groups[0].nodes.len(), 2);
            assert_eq!(groups[0].nodes[0].name, "港 / 1");
            assert_eq!(groups[0].nodes[0].kind, "Shadowsocks");
            assert_eq!(groups[0].nodes[0].delay_ms, Some(42));
            assert!(!groups[1].selectable);
            assert_eq!(groups[1].now.as_deref(), Some("NodeA"));
        }
        other => panic!("unexpected list groups response: {other:?}"),
    }

    assert_eq!(
        app.dispatch(
            5,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        )
        .await,
        IpcResponse::Ok
    );
    let snap = app.status().proxy;
    assert!(snap.running);
    assert!(snap.configured);
    assert_eq!(snap.current_node.as_deref(), Some("港 / 1"));

    assert_eq!(
        app.dispatch(
            6,
            IpcRequest::MeasureProxyGroupDelay {
                group: "Auto / HK".into(),
            },
        )
        .await,
        IpcResponse::ProxyGroupDelays {
            group: "Auto / HK".into(),
            delays: vec![("NodeA".into(), 88)],
        }
    );
    assert!(mock.0.lock().unwrap().requests.iter().any(|(m, u)| {
        *m == Method::GET
            && u == "/group/Auto%20%2F%20HK/delay?url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204&timeout=5000"
    }));
}

#[tokio::test]
async fn monitor_mode_rejects_select_proxy_node_as_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(
        Mode::Monitor,
        dir.path().join("config.toml"),
        AppConfig::default(),
    )
    .unwrap();
    assert!(!app.status().proxy.configured);
    assert!(matches!(
        app.dispatch(
            1,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        )
        .await,
        IpcResponse::Error {
            code: ErrorCode::Unsupported,
            ..
        }
    ));
}

fn sample_group_connections() -> Value {
    json!({
        "downloadTotal": 100,
        "uploadTotal": 200,
        "memory": 300,
        "connections": [
            {
                "id": "old/1",
                "chains": ["NodeA", "中 🚀", "🐟 漏网之鱼"]
            },
            {
                "id": "old-2",
                "chains": ["NodeA", "中 🚀"]
            },
            {
                "id": "already-new",
                "chains": ["港 / 1", "中 🚀"]
            },
            {
                "id": "direct-conn",
                "chains": ["DIRECT", "🎯 全球直连"]
            },
            {
                "id": "other-group",
                "chains": ["NodeA", "Auto / HK"]
            },
            {
                "id": "..",
                "chains": ["NodeA", "中 🚀"]
            },
            {
                "id": "missing-chains"
            }
        ]
    })
}

#[tokio::test]
async fn http_select_proxy_closes_only_matching_old_group_connections() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    mock.0.lock().unwrap().connections = Some(sample_group_connections());

    let call = client(&app).await;
    let res = call(
        "PUT",
        "/api/proxy/proxies/%E4%B8%AD%20%F0%9F%9A%80",
        json!({"name": "港 / 1"}).to_string(),
        true,
    )
    .await;
    assert_eq!(res, (200, json!({"ok": true, "closed_connections": 2})));
    assert_eq!(app.status().proxy.current_node.as_deref(), Some("港 / 1"));

    let deletes: Vec<String> = mock
        .0
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, _)| *m == Method::DELETE)
        .map(|(_, u)| u.clone())
        .collect();
    assert_eq!(deletes, vec!["/connections/old%2F1", "/connections/old-2"]);
}

#[tokio::test]
async fn ipc_select_proxy_closes_only_matching_old_group_connections() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    mock.0.lock().unwrap().connections = Some(sample_group_connections());

    assert_eq!(
        app.dispatch(
            1,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        )
        .await,
        IpcResponse::Ok
    );
    assert_eq!(app.status().proxy.current_node.as_deref(), Some("港 / 1"));

    let deletes: Vec<String> = mock
        .0
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, _)| *m == Method::DELETE)
        .map(|(_, u)| u.clone())
        .collect();
    assert_eq!(deletes, vec!["/connections/old%2F1", "/connections/old-2"]);
}

#[tokio::test]
async fn select_proxy_succeeds_when_connections_list_or_close_fails() {
    let (_dir, app, mock, _dns) = fixture().await;
    start_proxy(&app, &mock).await;
    let call = client(&app).await;

    // /connections 接口异常时，HTTP 与 IPC 切节点仍成功
    mock.0.lock().unwrap().fail_connections = true;
    assert_eq!(
        call(
            "PUT",
            "/api/proxy/proxies/%E4%B8%AD%20%F0%9F%9A%80",
            json!({"name": "港 / 1"}).to_string(),
            true,
        )
        .await,
        (200, json!({"ok": true, "closed_connections": 0}))
    );
    assert_eq!(
        app.dispatch(
            1,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        )
        .await,
        IpcResponse::Ok
    );

    // 单条 DELETE 失败时，忽略该条并继续关闭其余匹配连接，返回实际成功条数
    {
        let mut engine = mock.0.lock().unwrap();
        engine.fail_connections = false;
        engine.connections = Some(sample_group_connections());
        engine.fail_close_ids = vec!["old%2F1".into()];
        engine.requests.clear();
    }
    assert_eq!(
        call(
            "PUT",
            "/api/proxy/proxies/%E4%B8%AD%20%F0%9F%9A%80",
            json!({"name": "港 / 1"}).to_string(),
            true,
        )
        .await,
        (200, json!({"ok": true, "closed_connections": 1}))
    );
    let deletes: Vec<String> = mock
        .0
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, _)| *m == Method::DELETE)
        .map(|(_, u)| u.clone())
        .collect();
    assert_eq!(deletes, vec!["/connections/old%2F1", "/connections/old-2"]);

    mock.0.lock().unwrap().requests.clear();
    assert_eq!(
        app.dispatch(
            2,
            IpcRequest::SelectProxyNode {
                group: "中 🚀".into(),
                node: "港 / 1".into(),
            },
        )
        .await,
        IpcResponse::Ok
    );
    let ipc_deletes: Vec<String> = mock
        .0
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, _)| *m == Method::DELETE)
        .map(|(_, u)| u.clone())
        .collect();
    assert_eq!(
        ipc_deletes,
        vec!["/connections/old%2F1", "/connections/old-2"]
    );
}
