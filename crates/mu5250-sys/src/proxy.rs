use crate::{
    firewall::{CN4, CN6},
    Device, Services,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::{ProxyConfig, ProxyEngine, ProxyMode},
    telemetry::ProxyTelemetry,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    time::Duration,
};

pub const DIR: &str = "/data/mu5250_spring/proxy";
const MIHOMO: &str = "/data/mu5250_spring/bin/mihomo";
const SING: &str = "/data/mu5250_spring/bin/sing-box";
pub fn config_path(c: &ProxyConfig) -> Result<String> {
    let default = match c.engine {
        ProxyEngine::Mihomo => "config.yaml",
        ProxyEngine::SingBox => "config.json",
    };
    let name = c.config_path.as_deref().unwrap_or(default);
    let p = Path::new(name);
    let file = p
        .file_name()
        .and_then(|v| v.to_str())
        .context("代理配置路径无效")?;
    ensure!(
        name == file || name == format!("{DIR}/{file}"),
        "配置必须位于 {DIR}"
    );
    ensure!(
        file.ends_with(".yaml") || file.ends_with(".yml") || file.ends_with(".json"),
        "代理配置扩展名无效"
    );
    Ok(format!("{DIR}/{file}"))
}
pub fn start(d: &dyn Device, s: &mut Services, c: &ProxyConfig) -> Result<()> {
    let path = config_path(c)?;
    ensure!(d.exists(&path), "请先导入代理配置");
    match c.engine {
        ProxyEngine::Mihomo => s.start(
            d,
            "proxy",
            MIHOMO,
            &["-d", DIR, "-f", &path, "-ext-ctl", "127.0.0.1:9090"],
            &[],
        ),
        ProxyEngine::SingBox => s.start(d, "proxy", SING, &["run", "-D", DIR, "-c", &path], &[]),
    }
}
fn mode_name(m: ProxyMode) -> &'static str {
    match m {
        ProxyMode::Direct => "direct",
        ProxyMode::Rule => "rule",
        ProxyMode::Global => "global",
    }
}

pub struct Controller {
    client: Client,
    base: String,
}
impl Controller {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()?,
            base: "http://127.0.0.1:9090".into(),
        })
    }
    pub async fn set_mode(&self, m: ProxyMode) -> Result<()> {
        self.client
            .patch(format!("{}/configs", self.base))
            .json(&json!({"mode":mode_name(m)}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
    pub async fn ready(&self, m: ProxyMode) -> Result<()> {
        for _ in 0..30 {
            if self.set_mode(m).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        anyhow::bail!("代理控制器未就绪")
    }
    pub async fn reload(&self, c: &ProxyConfig) -> Result<()> {
        self.client
            .put(format!("{}/configs?force=true", self.base))
            .json(&json!({"path":config_path(c)?}))
            .send()
            .await?
            .error_for_status()?;
        self.set_mode(c.mode).await
    }
    async fn get(&self, name: &str) -> Result<Value> {
        Ok(self
            .client
            .get(format!("{}/{name}", self.base))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    pub async fn status(&self, engine: ProxyEngine) -> Result<ProxyTelemetry> {
        let (cfg, proxies) = tokio::try_join!(self.get("configs"), self.get("proxies"))?;
        let mode: ProxyMode = serde_json::from_value(Value::String(
            cfg["mode"].as_str().context("缺少代理模式")?.to_lowercase(),
        ))?;
        let current_node = current(&proxies["proxies"], mode);
        Ok(ProxyTelemetry {
            running: true,
            engine: Some(engine),
            mode: Some(mode),
            current_node,
        })
    }
}
fn current(nodes: &Value, mode: ProxyMode) -> Option<String> {
    if mode == ProxyMode::Direct {
        return Some("DIRECT".into());
    }
    let map = nodes.as_object()?;
    let mut name = if mode == ProxyMode::Global {
        "GLOBAL"
    } else {
        map.iter()
            .find(|(k, v)| {
                k.as_str() != "GLOBAL" && v["type"] == "Selector" && v["now"].is_string()
            })
            .map(|(k, _)| k.as_str())
            .unwrap_or("GLOBAL")
    };
    for _ in 0..16 {
        if let Some(next) = nodes[name]["now"].as_str().filter(|s| !s.is_empty()) {
            name = next
        } else {
            return (name != "GLOBAL").then(|| name.to_owned());
        }
    }
    None
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
    let client = Client::builder()
        .https_only(true)
        .no_proxy()
        .timeout(Duration::from_secs(25))
        .build()?;
    let mut res = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.without_url())?
        .error_for_status()
        .map_err(|e| e.without_url())?;
    let mut data = vec![];
    while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url())? {
        ensure!(
            data.len() + chunk.len() <= 24 * 1024 * 1024,
            "下载内容超过 24 MiB"
        );
        data.extend(chunk);
    }
    ensure!(!data.is_empty(), "订阅内容为空");
    Ok(data)
}
fn normalize(c: &ProxyConfig, data: &[u8]) -> Result<Vec<u8>> {
    let mut cfg: Value = match c.engine {
        ProxyEngine::Mihomo => {
            serde_yaml_ng::from_slice(data).map_err(|_| anyhow::anyhow!("订阅 YAML 无效"))?
        }
        ProxyEngine::SingBox => serde_json::from_slice(data)?,
    };
    ensure!(cfg.is_object(), "代理配置格式无效");
    match c.engine {
        ProxyEngine::Mihomo => {
            ensure!(
                cfg["proxies"].is_array() || cfg["proxy-providers"].is_object(),
                "订阅缺少代理节点"
            );
            cfg["external-controller"] = json!("127.0.0.1:9090");
            cfg["secret"] = json!("");
            cfg["tproxy-port"] = json!(7895);
            cfg["mode"] = json!(mode_name(c.mode));
            if let Some(obj) = cfg.as_object_mut() {
                for key in [
                    "external-controller-tls",
                    "external-controller-unix",
                    "external-ui",
                    "external-ui-url",
                    "tun",
                    "iptables",
                    "routing-mark",
                ] {
                    obj.remove(key);
                }
            }
            Ok(serde_yaml_ng::to_string(&cfg)?.into_bytes())
        }
        ProxyEngine::SingBox => {
            ensure!(cfg["outbounds"].is_array(), "订阅缺少出站配置");
            ensure!(
                cfg["experimental"].is_null() || cfg["experimental"].is_object(),
                "experimental 配置无效"
            );
            cfg["experimental"]["clash_api"] =
                json!({"external_controller":"127.0.0.1:9090","default_mode":mode_name(c.mode)});
            if cfg["inbounds"].is_null() {
                cfg["inbounds"] = json!([])
            }
            let inbounds = cfg["inbounds"]
                .as_array_mut()
                .context("inbounds 配置无效")?;
            inbounds.retain(|v| v["type"] != "tun");
            if let Some(tp) = inbounds.iter_mut().find(|v| v["type"] == "tproxy") {
                tp["listen_port"] = json!(7895)
            } else {
                inbounds.push(json!({"type":"tproxy","listen":"::","listen_port":7895}))
            }
            Ok(serde_json::to_vec_pretty(&cfg)?)
        }
    }
}
pub async fn subscription(d: &dyn Device, c: &ProxyConfig, url: &str) -> Result<()> {
    let path = config_path(c)?;
    let bytes = normalize(c, &fetch(url).await?)?;
    d.mkdir(DIR)?;
    let staging = format!(
        "{DIR}/.check.{}",
        if c.engine == ProxyEngine::Mihomo {
            "yaml"
        } else {
            "json"
        }
    );
    d.save(&staging, &bytes)?;
    let result = match c.engine {
        ProxyEngine::Mihomo => d.run(MIHOMO, &["-t", "-d", DIR, "-f", &staging]),
        ProxyEngine::SingBox => d.run(SING, &["check", "-D", DIR, "-c", &staging]),
    };
    d.remove(&staging);
    ensure!(result.is_ok(), "引擎配置校验失败，请检查订阅和引擎文件");
    let old = d.read(&path);
    d.save(&path, &bytes)?;
    if c.enabled {
        let ctl = Controller::new()?;
        if let Err(e) = ctl.reload(c).await {
            if let Some(text) = old {
                d.save(&path, text.as_bytes())?;
                let _ = ctl.reload(c).await;
            } else {
                d.remove(&path)
            }
            return Err(e);
        }
    }
    Ok(())
}

// APNIC IPv4 allocation records carry a count, IPv6 records a prefix length.
fn allocations(text: &str) -> (String, String) {
    let mut v4 = String::new();
    let mut v6 = String::new();
    for s in text.lines().filter(|s| s.starts_with("apnic|CN|")) {
        let fields = s.split('|').collect::<Vec<_>>();
        if fields.len() < 7 || !matches!(fields[6], "allocated" | "assigned") {
            continue;
        }
        match fields[2] {
            "ipv4" => {
                if let (Ok(ip), Ok(n)) = (fields[3].parse::<Ipv4Addr>(), fields[4].parse::<u32>()) {
                    if n.is_power_of_two() {
                        v4.push_str(&format!("{ip}/{}\n", 32 - n.trailing_zeros()))
                    }
                }
            }
            "ipv6" => {
                if let (Ok(ip), Ok(n)) = (fields[3].parse::<Ipv6Addr>(), fields[4].parse::<u8>()) {
                    if (1..=128).contains(&n) {
                        v6.push_str(&format!("{ip}/{n}\n"))
                    }
                }
            }
            _ => {}
        }
    }
    (v4, v6)
}
pub async fn ensure_routes(d: &dyn Device, c: &ProxyConfig) -> Result<()> {
    if !c.enabled || c.mode != ProxyMode::Rule || (d.exists(CN4) && d.exists(CN6)) {
        return Ok(());
    }
    let data = fetch("https://ftp.apnic.net/stats/apnic/delegated-apnic-latest").await?;
    let (v4, v6) = allocations(std::str::from_utf8(&data)?);
    ensure!(!v4.is_empty() && !v6.is_empty(), "APNIC 数据缺少国内路由");
    d.mkdir(DIR)?;
    if !d.exists(CN4) {
        d.save(CN4, v4.as_bytes())?
    }
    if !d.exists(CN6) {
        d.save(CN6, v6.as_bytes())?
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subscription_cannot_take_over_routes() {
        let mut c = ProxyConfig::default();
        let v: Value = serde_yaml_ng::from_slice(
            &normalize(&c, b"proxies: []\niptables: {}\nrouting-mark: 88\ntun: {}").unwrap(),
        )
        .unwrap();
        for key in ["iptables", "routing-mark", "tun"] {
            assert!(v.get(key).is_none());
        }
        c.engine = ProxyEngine::SingBox;
        let v: Value = serde_json::from_slice(
            &normalize(
                &c,
                br#"{"outbounds":[],"inbounds":[{"type":"tun"},{"type":"socks"},{"type":"tun"}]}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["inbounds"].as_array().unwrap().len(), 2);
        assert_eq!(v["inbounds"][0]["type"], "socks");
        assert_eq!(v["inbounds"][1]["type"], "tproxy");
    }
    #[test]
    fn subscription_and_route_inputs() {
        let mut c = ProxyConfig::default();
        assert!(normalize(&c, b"invalid").is_err());
        let text = String::from_utf8(normalize(&c, b"proxies: []").unwrap()).unwrap();
        assert!(text.contains("tproxy-port: 7895"));
        c.engine = ProxyEngine::SingBox;
        let v: Value =
            serde_json::from_slice(&normalize(&c, br#"{"outbounds":[]}"#).unwrap()).unwrap();
        assert_eq!(v["inbounds"][0]["listen_port"], 7895);
        c.config_path = Some("/etc/config/network".into());
        assert!(config_path(&c).is_err());
        let (a, b) = allocations(
            "apnic|CN|ipv4|1.0.1.0|256|0|allocated\napnic|CN|ipv6|240e::|20|0|allocated",
        );
        assert_eq!((a.as_str(), b.as_str()), ("1.0.1.0/24\n", "240e::/20\n"));
        assert_eq!(
            current(
                &json!({"GLOBAL":{"now":"group"},"group":{"now":"node"}}),
                ProxyMode::Global
            )
            .unwrap(),
            "node"
        );
    }
}
