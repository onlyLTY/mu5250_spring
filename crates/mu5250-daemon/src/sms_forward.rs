//! Server酱 Max 短信转发。接收路径只发布事件和调度任务，网络请求不持有设备锁。
use crate::{traffic, App, Device, Linux};
use mu5250_proto::{
    config::{mask_serverchan_key, parse_serverchan_max_uid, SmsForwardConfig},
    ipc::{ErrorCode, IpcResponse, SmsForwardStatus},
    sms::{SmsDirection, SmsMessage},
    SecretString,
};
use reqwest::{header, Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn local_time(ms: u64) -> String {
    traffic::local_time(
        (ms / 1000) as i64,
        &Linux.read("/tmp/TZ").unwrap_or_default(),
    )
    .format("%Y-%m-%d %H:%M:%S")
    .to_string()
}

fn limit(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tags(input: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for s in input {
        let tag = limit(s.trim(), 32);
        if !tag.is_empty() && !result.contains(&tag) {
            result.push(tag);
            if result.len() == 10 {
                break;
            }
        }
    }
    result
}

fn markdown(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[derive(Serialize)]
struct Push {
    title: String,
    desp: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    short: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    noip: bool,
}

impl Push {
    fn new(config: &SmsForwardConfig, title: &str, mut desp: String, text: &str) -> Self {
        desp.truncate(desp.floor_char_boundary(32768));
        Self {
            title: limit(title, 100),
            desp,
            short: limit(&text.split_whitespace().collect::<Vec<_>>().join(" "), 200),
            tags: tags(&config.tags),
            noip: config.noip,
        }
    }

    fn sms(config: &SmsForwardConfig, sms: &SmsMessage, carrier: &str) -> Self {
        let number = sms.number.trim();
        let title = if number.is_empty() {
            "收到新短信".into()
        } else {
            format!("短信 · {number}")
        };
        let sender = if number.is_empty() {
            "未知号码".into()
        } else {
            markdown(number)
        };
        let desp = format!(
            "**发件人** {sender}  \n**卡槽** SIM {} · {}  \n**当地时间** {}\n\n---\n\n{}",
            sms.slot as u8,
            markdown(carrier),
            local_time(sms.timestamp_ms.unwrap_or_else(now_ms)),
            markdown(&sms.text)
        );
        Self::new(config, &title, desp, &sms.text)
    }
}

#[derive(Clone)]
struct Receipt {
    pushid: String,
    message_id: String,
}

#[derive(Clone)]
struct Delivery {
    request_id: Option<String>,
    result: Result<Receipt, String>,
}

impl Delivery {
    fn failed(reason: &str) -> Self {
        Self {
            request_id: None,
            result: Err(reason.into()),
        }
    }
}

// 远端错误、标识符和响应头都可能回显授权信息。
fn safe_field(value: &str, key: &str) -> String {
    limit(&value.replace(key, "[已隐藏]"), 256)
}

fn retry_after(headers: &header::HeaderMap) -> u64 {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 60)
}

pub(super) struct ServerChanForwarder {
    client: Client,
    recent: Mutex<VecDeque<(Instant, SmsMessage)>>,
    last: Mutex<Option<(u64, Delivery)>>,
    #[cfg(test)]
    base_url: std::sync::OnceLock<String>,
}

impl ServerChanForwarder {
    pub(super) fn new() -> reqwest::Result<Self> {
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .user_agent("mu5250-spring/0.1")
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
            recent: Mutex::default(),
            last: Mutex::default(),
            #[cfg(test)]
            base_url: Default::default(),
        })
    }

    fn endpoint(&self, uid: &str) -> String {
        #[cfg(test)]
        if let Some(base) = self.base_url.get() {
            return format!("{base}/v1/send");
        }
        format!("https://{uid}.max.ft07.com/v1/send")
    }

    fn duplicate(&self, sms: &SmsMessage) -> bool {
        let mut recent = self.recent.lock().unwrap();
        while recent
            .front()
            .is_some_and(|(at, _)| at.elapsed() >= Duration::from_secs(300))
        {
            recent.pop_front();
        }
        if recent.iter().any(|(_, m)| {
            m.slot == sms.slot && m.id == sms.id && m.number == sms.number && m.text == sms.text
        }) {
            return true;
        }
        if recent.len() == 64 {
            recent.pop_front();
        }
        recent.push_back((Instant::now(), sms.clone()));
        false
    }

    fn status(&self, config: &SmsForwardConfig) -> SmsForwardStatus {
        let key = config.key();
        let mut status = SmsForwardStatus {
            enabled: config.enabled,
            sendkey_configured: key.is_some(),
            uid: key
                .and_then(|v| parse_serverchan_max_uid(v).ok())
                .map(str::to_owned),
            sendkey_masked: key.map(mask_serverchan_key),
            tags: tags(&config.tags),
            noip: config.noip,
            ..Default::default()
        };
        if let Some((at, delivery)) = self.last.lock().unwrap().as_ref() {
            status.last_at_ms = Some(*at);
            status.last_ok = Some(delivery.result.is_ok());
            status.last_request_id.clone_from(&delivery.request_id);
            match &delivery.result {
                Ok(receipt) => status.last_pushid = Some(receipt.pushid.clone()),
                Err(e) => status.last_error = Some(e.clone()),
            }
        }
        status
    }

    async fn send(&self, config: &SmsForwardConfig, push: Push) -> Delivery {
        let delivery = match config.key() {
            Some(key) => self.post(key, push).await,
            None => Delivery::failed("请先配置 Server酱 Max SendKey"),
        };
        *self.last.lock().unwrap() = Some((now_ms(), delivery.clone()));
        delivery
    }

    async fn post(&self, key: &str, push: Push) -> Delivery {
        let Ok(uid) = parse_serverchan_max_uid(key) else {
            return Delivery::failed("Server酱 Max SendKey 格式无效");
        };
        let url = self.endpoint(uid);
        let Ok(mut authorization) = header::HeaderValue::from_str(&format!("Bearer {key}")) else {
            return Delivery::failed("Server酱 Max 授权信息无效");
        };
        authorization.set_sensitive(true);
        let mut backoff = [2, 6].into_iter();
        loop {
            let request = self
                .client
                .post(&url)
                .header(header::AUTHORIZATION, authorization.clone())
                .json(&push);
            let fallback = backoff.next();
            let (delivery, delay) = match Self::attempt(request, key, fallback).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    let reason = if e.is_timeout() {
                        "Server酱 Max 网络请求超时"
                    } else {
                        "Server酱 Max 网络请求失败"
                    };
                    (Delivery::failed(reason), fallback)
                }
            };
            let Some(delay) = delay else {
                return delivery;
            };
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    }

    async fn attempt(
        request: reqwest::RequestBuilder,
        key: &str,
        fallback: Option<u64>,
    ) -> reqwest::Result<(Delivery, Option<u64>)> {
        let mut response = request.send().await?;
        let status = response.status();
        let request_id = response
            .headers()
            .get("X-Request-ID")
            .and_then(|v| v.to_str().ok())
            .map(|s| safe_field(s, key));
        let retry = match status {
            StatusCode::TOO_MANY_REQUESTS => fallback.map(|_| retry_after(response.headers())),
            s if s.is_server_error() => fallback,
            _ => None,
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = match response.chunk().await {
            Ok(chunk) => chunk,
            Err(e) if status == StatusCode::OK => return Err(e),
            Err(_) => None,
        } {
            if bytes.len() + chunk.len() > 65536 {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
        let field = |name: &str| {
            body[name]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| safe_field(s, key))
        };
        let result = if status == StatusCode::OK {
            match (field("pushid"), field("message_id")) {
                (Some(pushid), Some(message_id)) => Ok(Receipt { pushid, message_id }),
                _ => Err("Server酱 Max 返回的消息标识无效".to_owned()),
            }
        } else {
            let reason = match status {
                StatusCode::BAD_REQUEST => "请求参数错误",
                StatusCode::UNAUTHORIZED => "SendKey 鉴权失败",
                StatusCode::FORBIDDEN => "没有发送权限",
                StatusCode::TOO_MANY_REQUESTS => "发送频率超限",
                _ => "发送失败",
            };
            let mut msg = format!("Server酱 Max {reason}（HTTP {}）", status.as_u16());
            if let Some(code) =
                field("code").or_else(|| body["code"].as_i64().map(|n| n.to_string()))
            {
                msg.push_str(&format!(" code={code}"));
            }
            if let Some(error) = field("error") {
                msg.push_str(&format!(" {error}"));
            }
            Err(msg)
        }
        .map_err(|mut msg| {
            if let Some(id) = &request_id {
                msg.push_str(&format!("（X-Request-ID {id}）"));
            }
            msg
        });
        Ok((Delivery { request_id, result }, retry))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    pub enabled: bool,
    pub sendkey: Option<SecretString>,
    pub clear_sendkey: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub noip: Option<bool>,
}

impl App {
    fn carrier(&self) -> String {
        self.snapshot
            .borrow()
            .modem
            .carrier
            .clone()
            .unwrap_or_else(|| "未知运营商".into())
    }

    pub(super) fn received_sms(&self, message: SmsMessage) {
        self.emit(crate::IpcEvent::SmsReceived {
            message: message.clone(),
        });
        if message.direction != SmsDirection::Incoming {
            return;
        }
        let config = self.config.borrow().sms_forward.clone();
        if !config.enabled {
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            if !app.sms_forward.duplicate(&message) {
                let push = Push::sms(&config, &message, &app.carrier());
                let delivery = app.sms_forward.send(&config, push).await;
                if delivery.result.is_ok() {
                    if let Err(e) = app.mark_forwarded_sms_read(&message).await {
                        tracing::warn!("转发成功后保存短信已读状态失败，{e:#}");
                    }
                }
            }
        });
    }

    pub(super) fn forward_status(&self) -> SmsForwardStatus {
        self.sms_forward.status(&self.config.borrow().sms_forward)
    }

    pub(super) async fn update_forward(&self, update: Update) -> IpcResponse {
        let _state = self.state.lock().await;
        if self.stopping() {
            return crate::error(ErrorCode::Busy, "正在退出");
        }
        let _charging = self.charging.lock().await;
        let mut next = self.config();
        let config = &mut next.sms_forward;
        config.enabled = update.enabled;
        if update.clear_sendkey == Some(true) {
            config.sendkey = None;
        } else if let Some(key) = update.sendkey.filter(|key| !key.expose().is_empty()) {
            config.sendkey = Some(key);
        }
        if let Some(values) = update.tags {
            config.tags = values;
        }
        if let Some(noip) = update.noip {
            config.noip = noip;
        }
        if let Err(e) = config.validate() {
            return crate::error(ErrorCode::InvalidRequest, e);
        }
        config.tags = tags(&config.tags);
        if let Err(e) = self.commit_settings(&next, Default::default()).await {
            return crate::error(ErrorCode::Device, e);
        }
        IpcResponse::SmsForward {
            status: self.forward_status(),
        }
    }

    pub(super) async fn send_test(&self) -> IpcResponse {
        let config = self.config.borrow().sms_forward.clone();
        let desp = format!(
            "**型号** MU5250  \n**运营商** {}  \n**当地时间** {}",
            markdown(&self.carrier()),
            local_time(now_ms())
        );
        let push = Push::new(&config, "MU5250 短信转发测试", desp, "");
        let delivery = self.sms_forward.send(&config, push).await;
        match delivery.result {
            Ok(Receipt { pushid, message_id }) => IpcResponse::SmsForwardTested {
                pushid,
                message_id,
                request_id: delivery.request_id,
            },
            Err(message) => crate::error(
                if config.key().is_some() {
                    ErrorCode::Network
                } else {
                    ErrorCode::InvalidRequest
                },
                message,
            ),
        }
    }
}

#[cfg(test)]
mod tests;
