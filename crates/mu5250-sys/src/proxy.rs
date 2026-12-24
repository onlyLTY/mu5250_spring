use crate::{
    firewall::{self, CN4, CN6},
    Device, Services,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::{ProxyConfig, ProxyEngine, ProxyMode},
    telemetry::ProxyTelemetry,
};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    time::Duration,
};

pub const DIR: &str = "/data/mu5250_spring/proxy";
const MIHOMO: &str = "/data/mu5250_spring/bin/mihomo";
const SING: &str = "/data/mu5250_spring/bin/sing-box";

pub fn binary_info(d: &dyn Device, engine: ProxyEngine) -> (bool, Option<String>) {
    let program = match engine {
        ProxyEngine::Mihomo => MIHOMO,
        ProxyEngine::SingBox => SING,
    };
    if !d.exists(program) {
        return (false, None);
    }
    let version = d.run(program, &["-v"]).or_else(|e| match engine {
        ProxyEngine::SingBox => d.run(program, &["version"]),
        ProxyEngine::Mihomo => Err(e),
    });
    let version = version.ok().and_then(|output| {
        output
            .lines()
            .next()?
            .split_ascii_whitespace()
            .find(|part| {
                let number = part.trim_start_matches('v');
                number.starts_with(|c: char| c.is_ascii_digit()) && number.contains('.')
            })
            .map(str::to_owned)
    });
    (true, version)
}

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
        !matches!(file, ".check.yaml" | ".check.json"),
        "不能使用校验临时文件名"
    );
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

// sing-box 的现有配置只托管 TPROXY，不要求提供 Mihomo 的 DNS 监听。
pub fn uses_proxy_dns(c: &ProxyConfig) -> bool {
    c.engine == ProxyEngine::Mihomo && firewall::active(c)
}

pub struct Controller {
    client: Client,
    base: String,
    dns_port: u16,
}
impl Controller {
    pub fn new() -> Result<Self> {
        Self::loopback(9090, 1053)
    }
    pub fn loopback(api_port: u16, dns_port: u16) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()?,
            base: format!("http://127.0.0.1:{api_port}"),
            dns_port,
        })
    }
    pub async fn check_dns(&self, c: &ProxyConfig) -> Result<()> {
        if !uses_proxy_dns(c) {
            return Ok(());
        }
        // 启动或重载期间，控制器可能比 DNS 监听端口更早就绪。
        let addr = (Ipv4Addr::LOCALHOST, self.dns_port);
        tokio::time::timeout(Duration::from_secs(1), async {
            while tokio::net::TcpStream::connect(addr).await.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("Mihomo DNS 未就绪，请检查配置中的 DNS 监听端口")?;
        Ok(())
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
        self.set_mode(c.mode).await?;
        self.check_dns(c).await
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
    pub async fn proxies(&self) -> Result<Value> {
        self.get("proxies").await
    }
    fn proxy_url(&self, name: &str) -> Result<Url> {
        ensure!(!matches!(name, "" | "." | ".."), "代理名称无效");
        let mut url = Url::parse(&self.base)?;
        url.path_segments_mut().unwrap().extend(["proxies", name]);
        Ok(url)
    }
    pub async fn select_proxy(&self, group: &str, name: &str) -> Result<()> {
        self.client
            .put(self.proxy_url(group)?)
            .json(&json!({"name": name}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
    pub async fn delay(&self, name: &str) -> Result<u32> {
        let mut url = self.proxy_url(name)?;
        url.path_segments_mut().unwrap().push("delay");
        url.query_pairs_mut()
            .append_pair("url", "https://www.gstatic.com/generate_204")
            .append_pair("timeout", "5000");
        let result = self
            .client
            .get(url)
            .timeout(Duration::from_secs(7))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        result["delay"]
            .as_u64()
            .and_then(|ms| ms.try_into().ok())
            .context("节点测速结果无效")
    }
    pub async fn status(&self, engine: ProxyEngine) -> Result<ProxyTelemetry> {
        let (cfg, proxies) = tokio::try_join!(self.get("configs"), self.proxies())?;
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
fn normalize_dns(dns: &mut Value, geosite: bool) -> Result<()> {
    ensure!(dns.is_null() || dns.is_object(), "dns 配置无效");
    dns["enable"] = json!(true);
    dns["listen"] = json!("127.0.0.1:1053");
    dns["ipv6"] = json!(true);
    dns["enhanced-mode"] = json!("fake-ip");
    dns["fake-ip-range"] = json!("198.18.0.1/16");
    dns["fake-ip-range6"] = json!("2001:2::/48");
    if dns["default-nameserver"].is_null() {
        dns["default-nameserver"] = json!(["223.5.5.5", "119.29.29.29"]);
    }
    if dns["nameserver"].is_null() {
        dns["nameserver"] = json!([
            "https://dns.alidns.com/dns-query",
            "https://doh.pub/dns-query"
        ]);
    }
    if dns["nameserver-policy"].is_null() {
        dns["nameserver-policy"] = json!({});
    }
    let servers = dns["nameserver"].clone();
    dns["nameserver-policy"]
        .as_object_mut()
        .context("nameserver-policy 配置无效")?
        .entry("+.cn")
        .or_insert(servers);
    if dns["fake-ip-filter"].is_null() {
        dns["fake-ip-filter"] = json!([]);
    }
    let rules = dns["fake-ip-filter-mode"] == "rule";
    // whitelist 仅向匹配项发放 Fake-IP，追加局域网域名会产生相反效果。
    if dns["fake-ip-filter-mode"] == "whitelist" {
        return Ok(());
    }
    let filter = dns["fake-ip-filter"]
        .as_array_mut()
        .context("fake-ip-filter 配置无效")?;
    // 国内域名下发真实地址，让 nft 的国内地址集和 IPA 能识别直连流量。
    // 缺少本地 geosite.dat 时避免触发引擎下载。
    let defaults = [
        "*.lan",
        "*.local",
        "localhost",
        "localhost.ptlogin2.qq.com",
        "time.*.com",
        "ntp.*.com",
        "captive.apple.com",
        "connect.rom.miui.com",
        "www.msftconnecttest.com",
        "dns.msftncsi.com",
        "+.cn",
    ]
    .into_iter()
    .chain(geosite.then_some("geosite:cn"));
    let mut additions = Vec::new();
    for pattern in defaults {
        let entry = if rules {
            match pattern {
                "geosite:cn" => json!("GEOSITE,cn,real-ip"),
                "+.cn" => json!("DOMAIN-SUFFIX,cn,real-ip"),
                name if name.contains('*') => json!(format!("DOMAIN-WILDCARD,{name},real-ip")),
                name => json!(format!("DOMAIN,{name},real-ip")),
            }
        } else {
            json!(pattern)
        };
        if !filter.contains(&entry) {
            additions.push(entry);
        }
    }
    // rule 模式中 MATCH 可能提前终止匹配。
    filter.splice(..0, additions);
    Ok(())
}

fn normalize(c: &ProxyConfig, data: &[u8], geosite: bool) -> Result<Vec<u8>> {
    let mut cfg: Value = match c.engine {
        ProxyEngine::Mihomo => serde_yaml_ng::from_slice(data)
            .map_err(|_| anyhow::anyhow!("代理 YAML 或 JSON 无效"))?,
        ProxyEngine::SingBox => serde_json::from_slice(data)?,
    };
    ensure!(cfg.is_object(), "代理配置格式无效");
    match c.engine {
        ProxyEngine::Mihomo => {
            ensure!(
                cfg["proxies"].is_array() || cfg["proxy-providers"].is_object(),
                "配置缺少代理节点"
            );
            cfg["external-controller"] = json!("127.0.0.1:9090");
            cfg["secret"] = json!("");
            cfg["tproxy-port"] = json!(7895);
            cfg["mode"] = json!(mode_name(c.mode));
            cfg["allow-lan"] = json!(true);
            cfg["ipv6"] = json!(true);
            cfg["unified-delay"] = json!(true);
            cfg["geo-auto-update"] = json!(false);
            normalize_dns(&mut cfg["dns"], geosite)?;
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
pub fn import_config(d: &dyn Device, c: &ProxyConfig, raw: &[u8]) -> Result<()> {
    let path = config_path(c)?;
    let bytes = normalize(c, raw, d.exists(&format!("{DIR}/geosite.dat")))?;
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
    ensure!(result.is_ok(), "引擎配置校验失败，请检查配置和引擎文件");
    d.save(&path, &bytes)
}

pub async fn reload_or_restore(
    d: &dyn Device,
    c: &ProxyConfig,
    ctl: &Controller,
    old: Option<String>,
) -> Result<()> {
    if let Err(e) = ctl.reload(c).await {
        let path = config_path(c)?;
        if let Some(text) = old {
            d.save(&path, text.as_bytes())?;
            let _ = ctl.reload(c).await;
        } else {
            d.remove(&path)
        }
        return Err(e.context("代理配置热重载失败"));
    }
    Ok(())
}

pub async fn subscription(d: &dyn Device, c: &ProxyConfig, url: &str) -> Result<()> {
    let path = config_path(c)?;
    let data = fetch(url).await?;
    let old = d.read(&path);
    import_config(d, c, &data)?;
    if c.enabled {
        reload_or_restore(d, c, &Controller::new()?, old).await?;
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
    use crate::mock::Fake;

    #[test]
    fn mihomo_dns_defaults_and_overrides() {
        let c = ProxyConfig::default();
        let raw = br#"{"proxies":[],"allow-lan":false,"ipv6":false,"geo-auto-update":true,
            "dns":{"enable":false,"listen":"0.0.0.0:53","enhanced-mode":"redir-host",
                   "fake-ip-filter":["*.internal","*.lan"],"nameserver-policy":{"corp.example":"10.0.0.2"}}}"#;
        let bytes = normalize(&c, raw, true).unwrap();
        let cfg: Value = serde_yaml_ng::from_slice(&bytes).unwrap();
        for key in ["allow-lan", "ipv6", "unified-delay"] {
            assert_eq!(cfg[key], true);
        }
        assert_eq!(cfg["geo-auto-update"], false);
        assert_eq!(cfg["external-controller"], "127.0.0.1:9090");
        assert_eq!(cfg["secret"], "");
        let dns = &cfg["dns"];
        assert_eq!(dns["enable"], true);
        assert_eq!(dns["ipv6"], true);
        assert_eq!(dns["listen"], "127.0.0.1:1053");
        assert_eq!(dns["enhanced-mode"], "fake-ip");
        assert_eq!(dns["fake-ip-range"], "198.18.0.1/16");
        assert_eq!(dns["fake-ip-range6"], "2001:2::/48");
        assert_eq!(
            dns["default-nameserver"],
            json!(["223.5.5.5", "119.29.29.29"])
        );
        assert_eq!(
            dns["nameserver"],
            json!([
                "https://dns.alidns.com/dns-query",
                "https://doh.pub/dns-query"
            ])
        );
        assert_eq!(dns["nameserver-policy"]["corp.example"], "10.0.0.2");
        for item in [
            "*.internal",
            "*.lan",
            "*.local",
            "localhost.ptlogin2.qq.com",
            "time.*.com",
            "ntp.*.com",
            "captive.apple.com",
            "connect.rom.miui.com",
            "geosite:cn",
        ] {
            assert_eq!(
                dns["fake-ip-filter"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| **v == item)
                    .count(),
                1
            );
        }
        assert_eq!(normalize(&c, &bytes, true).unwrap(), bytes);
        let custom = br#"{"proxies":[],"dns":{"nameserver":["1.1.1.1"],"default-nameserver":["8.8.8.8"],"nameserver-policy":{"+.cn":"10.1.1.1"}}}"#;
        let cfg: Value = serde_yaml_ng::from_slice(&normalize(&c, custom, false).unwrap()).unwrap();
        assert_eq!(cfg["dns"]["nameserver"], json!(["1.1.1.1"]));
        assert_eq!(cfg["dns"]["default-nameserver"], json!(["8.8.8.8"]));
        assert_eq!(cfg["dns"]["nameserver-policy"]["+.cn"], "10.1.1.1");
        for value in ["false", "{fake-ip-filter: 1}", "{nameserver-policy: []}"] {
            assert!(normalize(&c, format!("proxies: []\ndns: {value}").as_bytes(), false).is_err());
        }
    }

    #[test]
    fn import_validates_before_publishing_and_cleans_staging() {
        let d = Fake::default();
        let c = ProxyConfig::default();
        let path = config_path(&c).unwrap();
        let staging = format!("{DIR}/.check.yaml");
        d.put(&path, "old");
        assert!(import_config(&d, &c, b"missing: proxies").is_err());
        assert!(d.take().is_empty());
        d.put(&format!("fail:{MIHOMO}"), "");
        assert!(import_config(&d, &c, b"proxies: []").is_err());
        assert_eq!(d.read(&path).unwrap(), "old");
        assert!(!d.exists(&staging));
        assert_eq!(d.take(), [format!("{MIHOMO} -t -d {DIR} -f {staging}")]);
        d.remove(&format!("fail:{MIHOMO}"));
        import_config(&d, &c, br#"{"proxies":[]}"#).unwrap();
        assert!(!d.exists(&staging));
        let data = d.read(&path).unwrap();
        assert!(data.contains("allow-lan: true") && data.contains("127.0.0.1:1053"));
    }

    #[test]
    fn engine_versions_and_installed_state() {
        let d = Fake::default();
        assert_eq!(binary_info(&d, ProxyEngine::Mihomo), (false, None));
        for (exe, engine, line, expected) in [
            (
                MIHOMO,
                ProxyEngine::Mihomo,
                "Mihomo Meta v1.19.35 linux arm64\nBuild x",
                "v1.19.35",
            ),
            (
                SING,
                ProxyEngine::SingBox,
                "sing-box version 1.12.1\nother",
                "1.12.1",
            ),
        ] {
            d.put(exe, "");
            assert_eq!(binary_info(&d, engine), (true, None));
            d.put(&format!("{exe} -v"), line);
            assert_eq!(binary_info(&d, engine), (true, Some(expected.into())));
        }
    }

    #[test]
    fn proxy_path_uses_one_encoded_segment() {
        let ctl = Controller::new().unwrap();
        assert_eq!(
            ctl.proxy_url("中 🚀/%?#").unwrap().path(),
            "/proxies/%E4%B8%AD%20%F0%9F%9A%80%2F%25%3F%23"
        );
        assert!(ctl.proxy_url("..").is_err());
    }

    #[test]
    fn subscription_cannot_take_over_routes() {
        let mut c = ProxyConfig::default();
        let v: Value = serde_yaml_ng::from_slice(
            &normalize(
                &c,
                b"proxies: []\niptables: {}\nrouting-mark: 88\ntun: {}",
                false,
            )
            .unwrap(),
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
                false,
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
        assert!(normalize(&c, b"invalid", false).is_err());
        let text = String::from_utf8(normalize(&c, b"proxies: []", false).unwrap()).unwrap();
        assert!(text.contains("tproxy-port: 7895"));
        c.engine = ProxyEngine::SingBox;
        let v: Value =
            serde_json::from_slice(&normalize(&c, br#"{"outbounds":[]}"#, false).unwrap()).unwrap();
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
