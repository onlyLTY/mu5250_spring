use crate::{
    firewall::{self, CN4, CN6},
    Device, Services,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::{ProxyConfig, ProxyEngine, ProxyMode},
    ipc::{ProxyGroupInfo, ProxyNodeItem},
    telemetry::ProxyTelemetry,
};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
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
        ProxyEngine::Mihomo => {
            if let Some(raw) = d.read(&path) {
                ensure!(!raw.trim().is_empty(), "代理配置为空");
                let normalized =
                    normalize(c, raw.as_bytes(), d.exists(&format!("{DIR}/geosite.dat")))?;
                if normalized != raw.as_bytes() {
                    d.save(&path, &normalized)?;
                }
            }
            s.start(
                d,
                "proxy",
                MIHOMO,
                &["-d", DIR, "-f", &path, "-ext-ctl", "127.0.0.1:9090"],
                &[("GOMEMLIMIT", "192MiB"), ("GOGC", "100")],
            )
        }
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

pub fn valid_controller_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
}

pub fn matching_connection_ids(connections: &Value, group: &str, new_node: &str) -> Vec<String> {
    let Some(items) = connections.get("connections").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|conn| {
            let id = conn.get("id").and_then(Value::as_str)?;
            if !valid_controller_name(id) {
                return None;
            }
            let chains = conn.get("chains").and_then(Value::as_array)?;
            let in_group = chains.iter().any(|c| c.as_str() == Some(group));
            let on_new_node = chains.iter().any(|c| c.as_str() == Some(new_node));
            (in_group && !on_new_node).then(|| id.to_owned())
        })
        .collect()
}

fn delay_ms(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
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
    fn item_url(&self, resource: &str, name: &str) -> Result<Url> {
        ensure!(valid_controller_name(name), "控制器资源名称无效");
        let mut url = Url::parse(&self.base)?;
        url.path_segments_mut().unwrap().extend([resource, name]);
        Ok(url)
    }
    pub async fn select_proxy(&self, group: &str, name: &str) -> Result<()> {
        self.client
            .put(self.item_url("proxies", group)?)
            .json(&json!({"name": name}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
    async fn measure(
        &self,
        resource: &str,
        name: &str,
        target: &str,
        timeout: u32,
    ) -> Result<Value> {
        let mut url = self.item_url(resource, name)?;
        url.path_segments_mut().unwrap().push("delay");
        url.query_pairs_mut()
            .append_pair("url", target)
            .append_pair("timeout", &timeout.to_string());
        Ok(self
            .client
            .get(url)
            .timeout(Duration::from_secs(12))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    pub async fn delay(&self, name: &str, target: &str, timeout: u32) -> Result<u32> {
        let result = self.measure("proxies", name, target, timeout).await?;
        delay_ms(&result["delay"]).context("节点测速结果无效")
    }
    pub async fn group_delay(&self, name: &str, target: &str, timeout: u32) -> Result<Value> {
        let mut result = self.measure("group", name, target, timeout).await?;
        result
            .as_object_mut()
            .context("策略组测速结果无效")?
            .retain(|name, ms| valid_controller_name(name) && delay_ms(ms).is_some());
        Ok(result)
    }
    pub async fn connections(&self) -> Result<Value> {
        self.get("connections").await
    }
    pub async fn close_connections(&self, id: Option<&str>) -> Result<()> {
        let url = match id {
            Some(id) => self.item_url("connections", id)?,
            None => Url::parse(&format!("{}/connections", self.base))?,
        };
        self.client.delete(url).send().await?.error_for_status()?;
        Ok(())
    }
    pub async fn close_group_connections(&self, group: &str, new_node: &str) -> usize {
        let Ok(data) = self.connections().await else {
            return 0;
        };
        let mut closed = 0;
        for id in matching_connection_ids(&data, group, new_node) {
            if self.close_connections(Some(&id)).await.is_ok() {
                closed += 1;
            }
        }
        closed
    }
    pub async fn rules(&self) -> Result<Value> {
        self.get("rules").await
    }
    pub async fn flush_fakeip(&self) -> Result<()> {
        self.client
            .post(format!("{}/cache/fakeip/flush", self.base))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
    pub async fn status(&self, engine: ProxyEngine) -> Result<ProxyTelemetry> {
        let (cfg, proxies) = tokio::try_join!(self.get("configs"), self.proxies())?;
        let mode: ProxyMode = serde_json::from_value(Value::String(
            cfg["mode"].as_str().context("缺少代理模式")?.to_lowercase(),
        ))?;
        let current_node = current(&proxies["proxies"], mode);
        Ok(ProxyTelemetry {
            running: true,
            configured: true,
            engine: Some(engine),
            mode: Some(mode),
            current_node,
        })
    }
}

fn is_policy_group_type(kind: &str) -> bool {
    matches!(kind, "Selector" | "URLTest" | "Fallback" | "LoadBalance")
}

fn is_builtin_proxy_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
    )
}

fn is_primary_selector_name(name: &str) -> bool {
    let stripped = name
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        stripped.as_str(),
        "proxy"
            | "select"
            | "main"
            | "节点选择"
            | "手动选择"
            | "手动切换"
            | "选择节点"
            | "代理选择"
            | "默认代理"
            | "默认节点"
    )
}

fn latest_history_delay(obj: &Value) -> Option<u32> {
    let history = obj.get("history")?.as_array()?;
    let last_delay = history
        .iter()
        .rev()
        .find_map(|entry| entry.get("delay").filter(|v| v.is_number()))?;
    delay_ms(last_delay).filter(|&d| d > 0)
}

pub fn parse_groups(raw: &Value) -> Vec<ProxyGroupInfo> {
    let Some(map) = raw.get("proxies").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut global_order = HashMap::new();
    if let Some(all) = map
        .get("GLOBAL")
        .and_then(|g| g.get("all"))
        .and_then(Value::as_array)
    {
        for (idx, item) in all.iter().enumerate() {
            if let Some(name) = item.as_str() {
                global_order.entry(name).or_insert(idx);
            }
        }
    }

    let mut groups = Vec::new();
    for (name, obj) in map {
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            continue;
        };
        if !is_policy_group_type(kind) || is_builtin_proxy_name(name) {
            continue;
        }
        let now = obj
            .get("now")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let nodes = obj
            .get("all")
            .and_then(Value::as_array)
            .map(|all| {
                all.iter()
                    .filter_map(Value::as_str)
                    .map(|node_name| {
                        let node_obj = map.get(node_name);
                        ProxyNodeItem {
                            name: node_name.to_owned(),
                            kind: node_obj
                                .and_then(|v| v.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            delay_ms: node_obj.and_then(latest_history_delay),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        groups.push(ProxyGroupInfo {
            name: name.clone(),
            kind: kind.to_owned(),
            selectable: kind == "Selector",
            now,
            nodes,
        });
    }

    groups.sort_by(|a, b| {
        let a_global = a.name == "GLOBAL";
        let b_global = b.name == "GLOBAL";
        a_global.cmp(&b_global).then_with(|| {
            match (
                global_order.get(a.name.as_str()),
                global_order.get(b.name.as_str()),
            ) {
                (Some(ai), Some(bi)) => ai.cmp(bi),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.name.cmp(&b.name),
            }
        })
    });

    let primary_idx = groups
        .iter()
        .position(|g| g.selectable && g.name != "GLOBAL" && is_primary_selector_name(&g.name))
        .or_else(|| {
            groups
                .iter()
                .position(|g| g.selectable && g.name != "GLOBAL")
        });
    if let Some(idx) = primary_idx {
        if idx > 0 {
            let primary = groups.remove(idx);
            groups.insert(0, primary);
        }
    }

    groups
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

fn normalize_sniffer(sniffer: &mut Value) -> Result<()> {
    ensure!(sniffer.is_null() || sniffer.is_object(), "sniffer 配置无效");
    if sniffer.is_null() {
        *sniffer = json!({});
    }
    sniffer["enable"] = json!(true);
    sniffer["parse-pure-ip"] = json!(true);
    sniffer["override-destination"] = json!(true);
    if sniffer["sniff"].is_null() {
        sniffer["sniff"] = json!({});
    }
    let sniff = sniffer["sniff"]
        .as_object_mut()
        .context("sniffer.sniff 配置无效")?;
    for (proto, defaults) in [
        (
            "HTTP",
            [
                ("ports", json!([80, "8080-8880"])),
                ("override-destination", json!(true)),
            ]
            .as_slice(),
        ),
        ("TLS", [("ports", json!([443, 8443]))].as_slice()),
        ("QUIC", [("ports", json!([443, 8443]))].as_slice()),
    ] {
        let entry = sniff.entry(proto).or_insert_with(|| json!({}));
        if entry.is_null() {
            *entry = json!({});
        }
        let map = entry
            .as_object_mut()
            .with_context(|| format!("sniffer.sniff.{proto} 配置无效"))?;
        for (key, value) in defaults {
            if map.get(*key).is_none_or(Value::is_null) {
                map.insert((*key).to_owned(), value.clone());
            }
        }
    }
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
            // 透明代理转发的是局域网客户端流量，无需查找路由器上的进程。
            cfg["find-process-mode"] = json!("off");
            cfg["tcp-concurrent"] = json!(true);
            cfg["log-level"] = json!("warning");
            for key in ["keep-alive-idle", "keep-alive-interval"] {
                if cfg[key].as_u64().unwrap_or(0) == 0 {
                    cfg[key] = json!(15);
                }
            }
            normalize_dns(&mut cfg["dns"], geosite)?;
            normalize_sniffer(&mut cfg["sniffer"])?;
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
    fn mihomo_connection_defaults_and_keep_alive_overrides() {
        let c = ProxyConfig::default();
        for (settings, idle, interval) in [
            ("", 15, 15),
            ("keep-alive-idle: null\nkeep-alive-interval: 0", 15, 15),
            ("keep-alive-idle: 0\nkeep-alive-interval: 9", 15, 9),
            ("keep-alive-idle: 45\nkeep-alive-interval: null", 45, 15),
            (
                "keep-alive-idle: 45\nkeep-alive-interval: 9\n\
                 find-process-mode: always\ntcp-concurrent: false\nlog-level: info",
                45,
                9,
            ),
        ] {
            let raw = format!("proxies: []\n{settings}");
            let bytes = normalize(&c, raw.as_bytes(), false).unwrap();
            let cfg: Value = serde_yaml_ng::from_slice(&bytes).unwrap();
            assert_eq!(cfg["find-process-mode"], "off");
            assert_eq!(cfg["tcp-concurrent"], true);
            assert_eq!(cfg["log-level"], "warning");
            assert_eq!(cfg["keep-alive-idle"], idle);
            assert_eq!(cfg["keep-alive-interval"], interval);
            assert_eq!(normalize(&c, &bytes, false).unwrap(), bytes);
        }
    }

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
    fn mihomo_sniffer_defaults_and_preserves_custom_fields() {
        let c = ProxyConfig::default();
        let bytes = normalize(&c, b"proxies: []", false).unwrap();
        let cfg: Value = serde_yaml_ng::from_slice(&bytes).unwrap();
        let sniffer = &cfg["sniffer"];
        assert_eq!(sniffer["enable"], true);
        assert_eq!(sniffer["parse-pure-ip"], true);
        assert_eq!(sniffer["override-destination"], true);
        assert_eq!(sniffer["sniff"]["HTTP"]["ports"], json!([80, "8080-8880"]));
        assert_eq!(sniffer["sniff"]["HTTP"]["override-destination"], true);
        assert_eq!(sniffer["sniff"]["TLS"]["ports"], json!([443, 8443]));
        assert_eq!(sniffer["sniff"]["QUIC"]["ports"], json!([443, 8443]));
        assert_eq!(normalize(&c, &bytes, false).unwrap(), bytes);

        let custom = br#"{
            "proxies": [],
            "sniffer": {
                "enable": false,
                "parse-pure-ip": false,
                "override-destination": false,
                "skip-domain": ["Mijia Cloud", "+.push.apple.com"],
                "sniff": {
                    "HTTP": {"ports": [80, 8080], "custom-flag": true},
                    "TLS": {"custom-tls": "keep"}
                }
            }
        }"#;
        let cfg: Value = serde_yaml_ng::from_slice(&normalize(&c, custom, false).unwrap()).unwrap();
        let sniffer = &cfg["sniffer"];
        assert_eq!(sniffer["enable"], true);
        assert_eq!(sniffer["parse-pure-ip"], true);
        assert_eq!(sniffer["override-destination"], true);
        assert_eq!(
            sniffer["skip-domain"],
            json!(["Mijia Cloud", "+.push.apple.com"])
        );
        assert_eq!(sniffer["sniff"]["HTTP"]["ports"], json!([80, 8080]));
        assert_eq!(sniffer["sniff"]["HTTP"]["override-destination"], true);
        assert_eq!(sniffer["sniff"]["HTTP"]["custom-flag"], true);
        assert_eq!(sniffer["sniff"]["TLS"]["ports"], json!([443, 8443]));
        assert_eq!(sniffer["sniff"]["TLS"]["custom-tls"], "keep");
        assert_eq!(sniffer["sniff"]["QUIC"]["ports"], json!([443, 8443]));

        for value in ["false", "{sniff: []}", "{sniff: {HTTP: 1}}"] {
            assert!(normalize(
                &c,
                format!("proxies: []\nsniffer: {value}").as_bytes(),
                false
            )
            .is_err());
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
            ctl.item_url("proxies", "中 🚀/%?#").unwrap().path(),
            "/proxies/%E4%B8%AD%20%F0%9F%9A%80%2F%25%3F%23"
        );
        for invalid in ["", ".", ".."] {
            assert!(ctl.item_url("connections", invalid).is_err());
        }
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
    fn start_normalizes_legacy_mihomo_config_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SpyDevice {
            inner: Fake,
            saves: AtomicUsize,
        }
        impl Device for SpyDevice {
            fn read(&self, path: &str) -> Option<String> {
                self.inner.read(path)
            }
            fn exists(&self, path: &str) -> bool {
                self.inner.exists(path)
            }
            fn save(&self, path: &str, data: &[u8]) -> Result<()> {
                self.saves.fetch_add(1, Ordering::SeqCst);
                self.inner.save(path, data)
            }
            fn spawn(
                &self,
                program: &str,
                args: &[&str],
                env: &[(&str, &str)],
            ) -> Result<Box<dyn crate::Process>> {
                self.inner.spawn(program, args, env)
            }
        }

        let d = SpyDevice {
            inner: Fake::default(),
            saves: AtomicUsize::new(0),
        };
        let mut services = Services::default();
        let c = ProxyConfig::default();
        let path = config_path(&c).unwrap();
        d.inner.put(
            &path,
            "proxies: []\ndns:\n  enable: false\n  listen: 0.0.0.0:53\n",
        );

        start(&d, &mut services, &c).unwrap();
        assert_eq!(d.saves.load(Ordering::SeqCst), 1);
        let saved = d.read(&path).unwrap();
        let cfg: Value = serde_yaml_ng::from_str(&saved).unwrap();
        assert_eq!(cfg["dns"]["enable"], true);
        assert_eq!(cfg["dns"]["listen"], "127.0.0.1:1053");
        assert_eq!(cfg["dns"]["enhanced-mode"], "fake-ip");
        assert_eq!(cfg["sniffer"]["enable"], true);
        assert_eq!(cfg["sniffer"]["parse-pure-ip"], true);
        assert_eq!(cfg["sniffer"]["override-destination"], true);
        assert_eq!(cfg["sniffer"]["sniff"]["TLS"]["ports"], json!([443, 8443]));
        assert!(services.running("proxy"));
        let expected = [format!(
            r#"spawn {MIHOMO} ["-d", "{DIR}", "-f", "{path}", "-ext-ctl", "127.0.0.1:9090"] [("GOMEMLIMIT", "192MiB"), ("GOGC", "100")]"#
        )];
        assert_eq!(d.inner.take(), expected);

        start(&d, &mut services, &c).unwrap();
        assert_eq!(d.saves.load(Ordering::SeqCst), 1);
        assert_eq!(d.read(&path).unwrap(), saved);
        assert!(services.running("proxy"));
        assert_eq!(d.inner.take(), expected);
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

    #[test]
    fn parse_groups_orders_filters_and_preserves_utf8_and_history_delays() {
        let raw = json!({
            "proxies": {
                "DIRECT": {"type": "Direct"},
                "REJECT": {"type": "Reject"},
                "PASS": {"type": "Pass"},
                "COMPATIBLE": {"type": "Compatible"},
                "REJECT-DROP": {"type": "RejectDrop"},
                "🇭🇰 香港 01": {
                    "type": "Shadowsocks",
                    "history": [
                        {"time": "2026-01-01T00:00:00Z", "delay": 120},
                        {"time": "2026-01-01T00:01:00Z", "delay": 45}
                    ]
                },
                "🇺🇸 美国 / 02": {
                    "type": "VMess",
                    "history": [
                        {"time": "2026-01-01T00:00:00Z", "delay": 95},
                        {"time": "2026-01-01T00:01:00Z", "delay": 0}
                    ]
                },
                "🇯🇵 日本": {
                    "type": "Trojan",
                    "history": []
                },
                "♻️ 自动选择": {
                    "type": "URLTest",
                    "now": "🇭🇰 香港 01",
                    "all": ["🇭🇰 香港 01", "🇺🇸 美国 / 02"]
                },
                "🚀 节点选择": {
                    "type": "Selector",
                    "now": "♻️ 自动选择",
                    "all": ["♻️ 自动选择", "🇭🇰 香港 01", "🇺🇸 美国 / 02", "🇯🇵 日本", "MissingNode"]
                },
                "📺 流媒体": {
                    "type": "Selector",
                    "now": "🇭🇰 香港 01",
                    "all": ["🇭🇰 香港 01", "DIRECT"]
                },
                "Z-Extra": {
                    "type": "LoadBalance",
                    "now": "",
                    "all": ["🇭🇰 香港 01"]
                },
                "A-Fallback": {
                    "type": "Fallback",
                    "now": "🇯🇵 日本",
                    "all": ["🇯🇵 日本"]
                },
                "GLOBAL": {
                    "type": "Selector",
                    "now": "🚀 节点选择",
                    "all": ["♻️ 自动选择", "📺 流媒体", "🚀 节点选择", "DIRECT"]
                }
            }
        });

        let groups = parse_groups(&raw);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "🚀 节点选择",
                "♻️ 自动选择",
                "📺 流媒体",
                "A-Fallback",
                "Z-Extra",
                "GLOBAL",
            ]
        );

        let primary = &groups[0];
        assert_eq!(primary.kind, "Selector");
        assert!(primary.selectable);
        assert_eq!(primary.now.as_deref(), Some("♻️ 自动选择"));
        assert_eq!(
            primary.nodes,
            vec![
                ProxyNodeItem {
                    name: "♻️ 自动选择".into(),
                    kind: "URLTest".into(),
                    delay_ms: None,
                },
                ProxyNodeItem {
                    name: "🇭🇰 香港 01".into(),
                    kind: "Shadowsocks".into(),
                    delay_ms: Some(45),
                },
                ProxyNodeItem {
                    name: "🇺🇸 美国 / 02".into(),
                    kind: "VMess".into(),
                    delay_ms: None,
                },
                ProxyNodeItem {
                    name: "🇯🇵 日本".into(),
                    kind: "Trojan".into(),
                    delay_ms: None,
                },
                ProxyNodeItem {
                    name: "MissingNode".into(),
                    kind: String::new(),
                    delay_ms: None,
                },
            ]
        );

        assert!(!groups[1].selectable);
        assert_eq!(groups[1].kind, "URLTest");
        assert_eq!(groups[4].now, None);
        assert_eq!(groups[5].name, "GLOBAL");
        assert!(groups[5].selectable);
    }

    #[test]
    fn parse_groups_promotes_first_non_global_selector_when_no_common_name_matches() {
        let raw = json!({
            "proxies": {
                "Auto": {"type": "URLTest", "now": "N1", "all": ["N1"]},
                "Custom Select 🚀": {"type": "Selector", "now": "N1", "all": ["N1"]},
                "GLOBAL": {"type": "Selector", "now": "Auto", "all": ["Auto", "Custom Select 🚀"]}
            }
        });
        let groups = parse_groups(&raw);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["Custom Select 🚀", "Auto", "GLOBAL"]);
        assert!(parse_groups(&json!({})).is_empty());
    }

    #[test]
    fn matching_connection_ids_filters_group_new_node_and_invalid_entries() {
        let payload = json!({
            "connections": [
                {
                    "id": "conn-nested-1",
                    "chains": ["🇭🇰 香港", "🚀 节点选择", "🐟 漏网之鱼"]
                },
                {
                    "id": "conn/with-slash",
                    "chains": ["🇯🇵 日本", "🚀 节点选择"]
                },
                {
                    "id": "conn-already-new",
                    "chains": ["🇺🇸 美国", "🚀 节点选择", "🐟 漏网之鱼"]
                },
                {
                    "id": "conn-direct",
                    "chains": ["DIRECT", "🎯 全球直连"]
                },
                {
                    "id": "conn-other-group",
                    "chains": ["🇭🇰 香港", "📹 油管视频"]
                },
                {
                    "id": "",
                    "chains": ["🇭🇰 香港", "🚀 节点选择"]
                },
                {
                    "id": ".",
                    "chains": ["🇭🇰 香港", "🚀 节点选择"]
                },
                {
                    "id": "..",
                    "chains": ["🇭🇰 香港", "🚀 节点选择"]
                },
                {
                    "id": 12345,
                    "chains": ["🇭🇰 香港", "🚀 节点选择"]
                },
                {
                    "chains": ["🇭🇰 香港", "🚀 节点选择"]
                },
                {
                    "id": "conn-no-chains"
                },
                {
                    "id": "conn-bad-chains",
                    "chains": "🚀 节点选择"
                }
            ]
        });

        assert_eq!(
            matching_connection_ids(&payload, "🚀 节点选择", "🇺🇸 美国"),
            vec!["conn-nested-1", "conn/with-slash"]
        );
        assert_eq!(
            matching_connection_ids(&payload, "📹 油管视频", "🇺🇸 美国"),
            vec!["conn-other-group"]
        );
        assert!(matching_connection_ids(&payload, "📹 油管视频", "🇭🇰 香港").is_empty());
        assert!(matching_connection_ids(&json!({}), "🚀 节点选择", "🇺🇸 美国").is_empty());
        assert!(
            matching_connection_ids(&json!({"connections": null}), "🚀 节点选择", "🇺🇸 美国")
                .is_empty()
        );
    }
}
