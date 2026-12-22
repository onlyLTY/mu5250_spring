//! ES9+ JSON/HTTPS，签名对象使用标准 Base64，事务号为十六进制。
use super::{
    ber::parse,
    es10::{DownloadAuth, Installation, PendingNotification, ServerAuth},
    EuiccManager,
};
use crate::uim::decode_bcd;
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use mu5250_proto::{esim::ActivationCode, SecretString};
use reqwest::{
    header::{HeaderMap, HeaderValue},
    Certificate, Client, StatusCode,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TrustProfile {
    #[default]
    Gsma,
    China,
    Entrust,
    System,
}
impl TrustProfile {
    pub fn certificates(self) -> Result<Vec<Certificate>> {
        let pem: &[u8] = match self {
            Self::Gsma => include_bytes!("../../certs/gsma.pem"),
            Self::China => include_bytes!("../../certs/china.pem"),
            Self::Entrust => include_bytes!("../../certs/entrust.pem"),
            Self::System => return Ok(vec![]),
        };
        let certs = Certificate::from_pem_bundle(pem)?;
        ensure!(!certs.is_empty(), "根证书包为空");
        Ok(certs)
    }
}
pub(super) fn validate_host(host: &str) -> Result<()> {
    ensure!(
        !host.contains('$') && ActivationCode::parse(&format!("LPA:1${host}$")).is_ok(),
        "无效 SM-DP+ 域名"
    );
    Ok(())
}

#[async_trait]
trait Backend: Send + Sync {
    async fn post(&self, host: &str, operation: &str, body: Value) -> Result<Option<Value>>;
}
struct Https(Client);
#[async_trait]
impl Backend for Https {
    async fn post(&self, host: &str, operation: &str, body: Value) -> Result<Option<Value>> {
        let url = format!("https://{host}/gsma/rsp2/es9plus/{operation}");
        let mut response = self.0.post(url).json(&body).send().await?;
        match response.status() {
            StatusCode::NO_CONTENT if operation == "handleNotification" => return Ok(None),
            StatusCode::OK => {}
            status => bail!("ES9+ {operation} HTTP {status}"),
        }
        let mut data = vec![];
        while let Some(block) = response.chunk().await? {
            ensure!(
                data.len() + block.len() <= 24 * 1024 * 1024,
                "ES9+ 响应过大"
            );
            data.extend(block);
        }
        Ok(Some(serde_json::from_slice(&data)?))
    }
}
pub struct Es9Client {
    backend: Box<dyn Backend>,
}
fn field<'a>(obj: &'a Value, key: &str) -> Result<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("ES9+ 缺少 {key}"))
}
fn binary(obj: &Value, key: &str) -> Result<Vec<u8>> {
    let data = STANDARD
        .decode(field(obj, key)?)
        .with_context(|| format!("ES9+ {key} Base64 错误"))?;
    ensure!(!data.is_empty(), "ES9+ {key} 为空");
    Ok(data)
}
fn transaction(id: &str) -> Result<Vec<u8>> {
    let bytes = hex::decode(id)?;
    ensure!((1..=16).contains(&bytes.len()), "无效 ES9+ 事务号");
    Ok(bytes)
}
fn check_id(data: &Value, id: &str) -> Result<()> {
    ensure!(
        field(data, "transactionId")?.eq_ignore_ascii_case(id),
        "ES9+ 事务号不匹配"
    );
    Ok(())
}
impl Es9Client {
    pub fn new(trust: TrustProfile) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-admin-protocol",
            HeaderValue::from_static("gsma/rsp/v2.2.0"),
        );
        let mut builder = Client::builder()
            .use_rustls_tls()
            .https_only(true)
            .tls_built_in_root_certs(false)
            .tls_built_in_native_certs(trust == TrustProfile::System)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("gsma-rsp-lpad")
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(90));
        for cert in trust.certificates()? {
            builder = builder.add_root_certificate(cert)
        }
        Ok(Self {
            backend: Box::new(Https(builder.build()?)),
        })
    }
    async fn call(&self, host: &str, operation: &str, data: Value) -> Result<Value> {
        validate_host(host)?;
        let Some(response) = self.backend.post(host, operation, data).await? else {
            ensure!(operation == "handleNotification", "ES9+ 响应为空");
            return Ok(Value::Null);
        };
        let status = response
            .pointer("/header/functionExecutionStatus/status")
            .and_then(Value::as_str)
            .context("ES9+ 缺少执行状态")?;
        ensure!(
            matches!(status, "Executed-Success" | "Executed-WithWarning"),
            "ES9+ {operation} 执行失败"
        );
        Ok(response)
    }
    pub async fn initiate_authentication(
        &self,
        host: &str,
        challenge: &[u8; 16],
        info1: &[u8],
    ) -> Result<(String, ServerAuth)> {
        let body = json!({
            "euiccChallenge": STANDARD.encode(challenge),
            "euiccInfo1": STANDARD.encode(info1),
            "smdpAddress": host,
        });
        let data = self.call(host, "initiateAuthentication", body).await?;
        let id = field(&data, "transactionId")?.to_string();
        let auth = ServerAuth {
            signed: binary(&data, "serverSigned1")?,
            signature: binary(&data, "serverSignature1")?,
            ci_key: binary(&data, "euiccCiPKIdToBeUsed")?,
            certificate: binary(&data, "serverCertificate")?,
        };
        let signed = parse(&auth.signed)?.expect(0x30)?;
        ensure!(
            signed.child(0x80)?.value == transaction(&id)?
                && signed.child(0x81)?.value == challenge
                && signed
                    .child(0x83)?
                    .value
                    .eq_ignore_ascii_case(host.as_bytes()),
            "SM-DP+ 认证上下文不匹配"
        );
        Ok((id, auth))
    }
    pub async fn authenticate_client(
        &self,
        host: &str,
        id: &str,
        response: &[u8],
    ) -> Result<DownloadAuth> {
        let data = self
            .call(
                host,
                "authenticateClient",
                json!({
                    "transactionId": id,
                    "authenticateServerResponse": STANDARD.encode(response),
                }),
            )
            .await?;
        check_id(&data, id)?;
        Ok(DownloadAuth {
            signed: binary(&data, "smdpSigned2")?,
            signature: binary(&data, "smdpSignature2")?,
            certificate: binary(&data, "smdpCertificate")?,
            metadata: binary(&data, "profileMetadata")?,
        })
    }
    pub async fn get_bound_profile_package(
        &self,
        host: &str,
        id: &str,
        response: &[u8],
    ) -> Result<Vec<u8>> {
        let data = self
            .call(
                host,
                "getBoundProfilePackage",
                json!({
                    "transactionId": id,
                    "prepareDownloadResponse": STANDARD.encode(response),
                }),
            )
            .await?;
        check_id(&data, id)?;
        binary(&data, "boundProfilePackage")
    }
    pub async fn handle_notification(&self, item: &PendingNotification) -> Result<()> {
        self.call(
            &item.metadata.address,
            "handleNotification",
            json!({"pendingNotification":STANDARD.encode(&item.signed)}),
        )
        .await?;
        Ok(())
    }
    pub async fn cancel_session(&self, host: &str, id: &str, response: &[u8]) -> Result<()> {
        self.call(
            host,
            "cancelSession",
            json!({"transactionId":id,"cancelSessionResponse":STANDARD.encode(response)}),
        )
        .await?;
        Ok(())
    }
}

// X.509 扩展 2.5.29.17 的 GeneralName.registeredID，供激活码指定 OID 时比对。
fn registered_id(cert: &[u8]) -> Result<String> {
    let root = parse(cert)?.expect(0x30)?;
    let extensions = root.child(0x30)?.child(0xa3)?.child(0x30)?;
    for ext in extensions.children()? {
        if ext.child(6)?.value != [0x55, 0x1d, 0x11] {
            continue;
        }
        let san = parse(ext.child(4)?.value)?.expect(0x30)?;
        let bytes = san.child(0x88)?.value;
        let mut arcs = vec![];
        let mut n = 0u64;
        for &b in bytes {
            ensure!(n <= u64::MAX >> 7, "OID 过长");
            n = n << 7 | u64::from(b & 127);
            if b & 128 == 0 {
                if arcs.is_empty() {
                    let first = (n / 40).min(2);
                    arcs.push(first.to_string());
                    n -= 40 * first
                }
                arcs.push(n.to_string());
                n = 0
            }
        }
        ensure!(bytes.last().is_some_and(|v| v & 128 == 0), "OID 截断");
        return Ok(arcs.join("."));
    }
    bail!("SM-DP+ 证书缺少 registeredID")
}

#[derive(Debug, Serialize)]
pub struct InstalledProfile {
    pub iccid: String,
    pub pending_notification: Option<u32>,
    pub profile_visible: Option<bool>,
}
impl EuiccManager {
    async fn send_pending(&mut self, client: &Es9Client, item: &PendingNotification) -> Result<()> {
        client.handle_notification(item).await?;
        self.remove_notification(item.metadata.sequence).await
    }
    pub async fn report_notification(&mut self, client: &Es9Client, sequence: u32) -> Result<()> {
        let item = self
            .retrieve_notifications_list(Some(sequence))
            .await?
            .into_iter()
            .find(|n| n.metadata.sequence == sequence)
            .context("卡上没有指定序号的通知")?;
        self.send_pending(client, &item).await
    }
    /// IMEI 由 DMS 获取。安装成功后单独报告可重试的通知序号，避免重复下载。
    pub async fn download_and_install(
        &mut self,
        client: &Es9Client,
        code: &ActivationCode,
        confirmation: Option<&SecretString>,
        imei: &str,
    ) -> Result<InstalledProfile> {
        let host = code.smdp();
        let cc = confirmation.map(SecretString::expose);
        ensure!(
            !code.confirmation_required() || cc.is_some_and(|s| !s.is_empty()),
            "激活码要求提供确认码"
        );
        let challenge = self.get_euicc_challenge().await?;
        let info = self.get_euicc_info1().await?;
        let (id, auth) = client
            .initiate_authentication(host, &challenge, &info)
            .await?;
        let txn = transaction(&id)?;
        let mut reason = 127;
        let result: Result<(Installation, String)> = async {
            if let Some(oid) = code.oid() {
                ensure!(
                    registered_id(&auth.certificate)? == oid,
                    "激活码 OID 与服务器证书不符"
                )
            }
            let response = self
                .authenticate_server(&auth, code.matching_id(), imei)
                .await?;
            let dp = client.authenticate_client(host, &id, &response).await?;
            reason = 4;
            let metadata = parse(&dp.metadata)?.expect(0xbf25)?;
            let expected = decode_bcd(metadata.child(0x5a)?.value)?;
            ensure!(
                (18..=20).contains(&expected.len()),
                "Profile 元数据 ICCID 无效"
            );
            reason = 127;
            let prepared = self.prepare_download(&dp, &txn, cc).await?;
            let package = client
                .get_bound_profile_package(host, &id, &prepared)
                .await?;
            reason = 5;
            ensure!(
                parse(&package)?.child(0xbf23)?.child(0x80)?.value == txn,
                "BPP 事务号不匹配"
            );
            let installed = self.load_bound_profile_package(&package).await?;
            Ok((installed, expected))
        }
        .await;
        let (installed, expected) = match result {
            Ok(value) => value,
            Err(err) => {
                if let Ok(response) = self.cancel_session(&txn, reason).await {
                    let _ = client.cancel_session(host, &id, &response).await;
                }
                return Err(err);
            }
        };
        ensure!(
            installed.transaction_id == txn,
            "卡已返回安装成功，但事务号不符，请刷新 Profile 列表"
        );
        let pending = installed.notification;
        let iccid = pending.metadata.iccid.clone().unwrap_or(expected.clone());
        ensure!(
            iccid == expected,
            "安装结果与元数据 ICCID 不符，请刷新 Profile 列表"
        );
        let pending_notification = self
            .send_pending(client, &pending)
            .await
            .err()
            .map(|_| pending.metadata.sequence);
        let profile_visible = self
            .get_profiles_info()
            .await
            .ok()
            .map(|profiles| profiles.iter().any(|p| p.iccid == iccid));
        Ok(InstalledProfile {
            iccid,
            pending_notification,
            profile_visible,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        codec::TlvBuilder,
        euicc::{
            apdu::mock_apdu,
            ber::{constructed, tlv},
            es10::bpp_segments,
        },
        mock::Mock,
        uim::bcd,
    };
    use mu5250_proto::esim::SimSlot;
    use std::sync::Mutex;
    const HOST: &str = "smdp.example";
    const ICCID: &str = "8986001234567890123";
    fn field_tlv(tag: u32, v: impl AsRef<[u8]>) -> Vec<u8> {
        tlv(tag, v).unwrap()
    }
    fn group(tag: u32, fields: &[Vec<u8>]) -> Vec<u8> {
        constructed(tag, fields).unwrap()
    }
    fn iccid() -> Vec<u8> {
        field_tlv(0x5a, bcd(ICCID).unwrap())
    }
    fn package() -> Vec<u8> {
        group(
            0xbf36,
            &[
                field_tlv(0xbf23, [0x80, 1, 10]),
                field_tlv(0xa0, [0x87, 1, 1]),
                field_tlv(0xa1, [0x88, 1, 2]),
                field_tlv(0xa3, [0x86, 1, 3]),
            ],
        )
    }
    fn pir() -> Vec<u8> {
        let meta = group(
            0xbf2f,
            &[
                field_tlv(0x80, [4]),
                field_tlv(0x81, [7, 128]),
                field_tlv(0x0c, HOST),
                iccid(),
            ],
        );
        group(
            0xbf37,
            &[
                group(
                    0xbf27,
                    &[field_tlv(0x80, [10]), meta, field_tlv(0xa2, [0xa0, 0])],
                ),
                field_tlv(0x5f37, [0]),
            ],
        )
    }
    struct Script(Mutex<Vec<&'static str>>, bool);
    #[async_trait]
    impl Backend for Script {
        async fn post(&self, host: &str, operation: &str, body: Value) -> Result<Option<Value>> {
            assert_eq!(host, HOST);
            assert_eq!(self.0.lock().unwrap().remove(0), operation);
            let mut data = json!({"header":{"functionExecutionStatus":{"status":"Executed-Success"}},"transactionId":"0A"});
            let b64 = |v: Vec<u8>| Value::String(STANDARD.encode(v));
            match operation {
                "initiateAuthentication" => {
                    assert_eq!(
                        body,
                        json!({"euiccChallenge":STANDARD.encode([1;16]),"euiccInfo1":STANDARD.encode([0xbf,0x20,0]),"smdpAddress":HOST})
                    );
                    data["serverSigned1"] = b64(group(
                        0x30,
                        &[
                            field_tlv(0x80, [10]),
                            field_tlv(0x81, [1; 16]),
                            field_tlv(0x83, HOST),
                        ],
                    ));
                    data["serverSignature1"] = b64(field_tlv(0x5f37, [1]));
                    data["euiccCiPKIdToBeUsed"] = b64(field_tlv(4, [2]));
                    data["serverCertificate"] = b64(field_tlv(0x30, []));
                }
                "authenticateClient" => {
                    assert_eq!(body["transactionId"], "0A");
                    assert_eq!(
                        body["authenticateServerResponse"],
                        b64(field_tlv(0xbf38, [0xa0, 0]))
                    );
                    data["smdpSigned2"] = b64(field_tlv(0x30, [0x80, 1, 10, 1, 1, 255]));
                    data["smdpSignature2"] = b64(field_tlv(0x5f37, [1]));
                    data["smdpCertificate"] = b64(field_tlv(0x30, []));
                    data["profileMetadata"] = b64(field_tlv(0xbf25, iccid()));
                }
                "getBoundProfilePackage" => {
                    assert_eq!(
                        body["prepareDownloadResponse"],
                        b64(field_tlv(0xbf21, [0xa0, 0]))
                    );
                    data["boundProfilePackage"] = b64(package());
                }
                "handleNotification" => {
                    assert_eq!(body["pendingNotification"], b64(pir()));
                    if self.1 {
                        data["header"]["functionExecutionStatus"]["status"] = json!("Failed")
                    } else {
                        return Ok(None);
                    }
                }
                "cancelSession" => assert_eq!(
                    body["cancelSessionResponse"],
                    b64(field_tlv(0xbf41, [0xa0, 0]))
                ),
                _ => panic!("unexpected ES9+ operation"),
            }
            Ok(Some(data))
        }
    }
    fn client(ops: Vec<&'static str>, reject: bool) -> Es9Client {
        Es9Client {
            backend: Box::new(Script(Mutex::new(ops), reject)),
        }
    }
    async fn exchange(io: &mut Mock, response: Vec<u8>) -> Vec<u8> {
        let apdu = mock_apdu(io, &[response, vec![0x90, 0]].concat()).await;
        assert_eq!(&apdu[..4], [128, 226, 145, 0]);
        apdu[5..].to_vec()
    }
    async fn open(io: &mut Mock) {
        io.reply(0x42, TlvBuilder::new().put(0x10, [1])).await;
    }
    #[tokio::test]
    async fn download_through_mock_qrtr() {
        let (uim, mut io) = Mock::pair();
        let es9 = client(
            vec![
                "initiateAuthentication",
                "authenticateClient",
                "getBoundProfilePackage",
                "handleNotification",
            ],
            false,
        );
        let code = ActivationCode::parse("LPA:1$smdp.example$Token$$1").unwrap();
        tokio::join!(
            async {
                let mut card = EuiccManager::open(uim, SimSlot::Slot1).await.unwrap();
                let result = card
                    .download_and_install(&es9, &code, Some(&"1234".into()), "123456789012345")
                    .await
                    .unwrap();
                assert_eq!(result.iccid, ICCID);
                assert_eq!(result.pending_notification, None);
                assert_eq!(result.profile_visible, Some(true));
                card.close().await.unwrap();
            },
            async {
                open(&mut io).await;
                assert_eq!(
                    exchange(&mut io, field_tlv(0xbf2e, field_tlv(0x80, [1; 16]))).await,
                    [191, 46, 0]
                );
                assert_eq!(exchange(&mut io, field_tlv(0xbf20, [])).await, [191, 32, 0]);
                let auth = exchange(&mut io, field_tlv(0xbf38, [0xa0, 0])).await;
                assert_eq!(
                    parse(&auth)
                        .unwrap()
                        .child(0xa0)
                        .unwrap()
                        .child(0x80)
                        .unwrap()
                        .value,
                    b"Token"
                );
                let prepare = exchange(&mut io, field_tlv(0xbf21, [0xa0, 0])).await;
                assert_eq!(
                    parse(&prepare).unwrap().child(4).unwrap().value,
                    hex::decode("6e4b885125bc68a8af21402e04ad4c447989c897cce6e49e04fa7d7e64e1a23c")
                        .unwrap()
                );
                let package = package();
                let segments = bpp_segments(&package).unwrap();
                for (i, part) in segments.iter().enumerate() {
                    let response = if i + 1 == segments.len() {
                        pir()
                    } else {
                        vec![]
                    };
                    assert_eq!(&exchange(&mut io, response).await, part);
                }
                assert_eq!(
                    exchange(&mut io, field_tlv(0xbf30, [128, 1, 0])).await,
                    [191, 48, 3, 128, 1, 4]
                );
                let profile = group(
                    0xe3,
                    &[
                        iccid(),
                        field_tlv(0x4f, [1, 2, 3, 4, 5]),
                        field_tlv(0x9f70, [0]),
                    ],
                );
                exchange(&mut io, field_tlv(0xbf2d, field_tlv(0xa0, profile))).await;
                io.reply(0x3f, TlvBuilder::new()).await;
            }
        );
    }
    #[tokio::test]
    async fn failed_report_preserves_notification() {
        let (uim, mut io) = Mock::pair();
        let es9 = client(vec!["handleNotification", "cancelSession"], true);
        tokio::join!(
            async {
                let mut card = EuiccManager::open(uim, SimSlot::Slot1).await.unwrap();
                assert!(card.report_notification(&es9, 4).await.is_err());
                let cancel = card.cancel_session(&[10], 127).await.unwrap();
                es9.cancel_session(HOST, "0A", &cancel).await.unwrap();
                card.close().await.unwrap();
            },
            async {
                open(&mut io).await;
                let got = exchange(&mut io, field_tlv(0xbf2b, field_tlv(0xa0, pir()))).await;
                assert_eq!(got, [0xbf, 0x2b, 5, 0xa0, 3, 0x80, 1, 4]);
                assert_eq!(
                    exchange(&mut io, field_tlv(0xbf41, [0xa0, 0])).await,
                    [191, 65, 6, 128, 1, 10, 129, 1, 127]
                );
                io.reply(0x3f, TlvBuilder::new()).await;
            }
        );
    }
    #[test]
    fn certificates_and_domains() {
        for (profile, count) in [
            (TrustProfile::Gsma, 2),
            (TrustProfile::China, 3),
            (TrustProfile::Entrust, 1),
            (TrustProfile::System, 0),
        ] {
            assert_eq!(profile.certificates().unwrap().len(), count);
            Es9Client::new(profile).unwrap();
        }
        for bad in [
            "http://a.org",
            "a.org/",
            "a.com$tok",
            "user@a.org",
            "localhost",
            "192.168.0.1",
        ] {
            assert!(validate_host(bad).is_err())
        }
    }
}
