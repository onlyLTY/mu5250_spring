//! SGP.22 消费级 eSIM 的卡槽、Profile、通知和激活码。

use crate::SecretString;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::str::FromStr;
use thiserror::Error;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum SimSlot {
    #[default]
    Slot1 = 1,
    Slot2 = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimKind {
    Empty,
    Uicc,
    RemovableEuicc,
    EmbeddedEuicc,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimSlotInfo {
    pub slot: SimSlot,
    pub kind: SimKind,
    pub active: bool,
    pub iccid: Option<String>,
    pub eid: Option<String>,
    #[serde(default)]
    pub msisdn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EuiccInfo {
    pub slot: SimSlot,
    pub eid: String,
    pub sgp22_version: Option<String>,
    pub free_nvm_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileState {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileClass {
    Test,
    Provisioning,
    Operational,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EsimProfile {
    pub iccid: String,
    /// 十六进制编码的 ISD-P 应用标识符。
    pub isd_p_aid: String,
    pub state: ProfileState,
    pub provider: String,
    pub name: String,
    pub nickname: Option<String>,
    pub class: ProfileClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationOperation {
    Install,
    Enable,
    Disable,
    Delete,
}

/// IPC 传递通知元数据，待上报的签名载荷由 LPA 从目标卡读取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EsimNotification {
    pub sequence: u32,
    pub operation: NotificationOperation,
    pub address: String,
    pub iccid: Option<String>,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ActivationCodeError {
    #[error("激活码必须以 LPA:1$ 开头")]
    Format,
    #[error("激活码正文必须是最多 255 个可打印 ASCII 字符")]
    Encoding,
    #[error("SM-DP+ 地址必须是完整域名")]
    Address,
    #[error("缺少 MatchingID 字段")]
    MatchingId,
    #[error("SM-DP+ OID 格式错误")]
    Oid,
    #[error("需要确认码时标志必须为 1")]
    ConfirmationFlag,
}

/// IPC 中使用原始 LPA 字符串，反序列化与手工输入走相同的解析器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActivationCode {
    smdp: String,
    matching_id: SecretString,
    oid: Option<String>,
    confirmation_required: bool,
}

impl ActivationCode {
    pub fn parse(input: &str) -> Result<Self, ActivationCodeError> {
        input.parse()
    }

    pub fn smdp(&self) -> &str {
        &self.smdp
    }

    pub fn matching_id(&self) -> &str {
        self.matching_id.expose()
    }

    pub fn oid(&self) -> Option<&str> {
        self.oid.as_deref()
    }

    pub fn confirmation_required(&self) -> bool {
        self.confirmation_required
    }
}

fn valid_fqdn(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().any(|b| b.is_ascii_alphabetic()))
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_oid(oid: &str) -> bool {
    if !oid.split('.').all(|arc| {
        !arc.is_empty()
            && (arc.len() == 1 || !arc.starts_with('0'))
            && arc.bytes().all(|b| b.is_ascii_digit())
    }) {
        return false;
    }
    let mut arcs = oid.split('.');
    match (arcs.next(), arcs.next()) {
        (Some("0" | "1"), Some(second)) => second.parse::<u8>().is_ok_and(|v| v < 40),
        (Some("2"), Some(_)) => true,
        _ => false,
    }
}

impl FromStr for ActivationCode {
    type Err = ActivationCodeError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        use ActivationCodeError as Error;

        let body = input.strip_prefix("LPA:").ok_or(Error::Format)?;
        if body.len() > 255 || !body.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(Error::Encoding);
        }
        let mut parts = body.strip_prefix("1$").ok_or(Error::Format)?.split('$');
        let smdp = parts
            .next()
            .filter(|s| valid_fqdn(s))
            .ok_or(Error::Address)?;
        // §4.1.1 允许空 MatchingID。兼容运营商扩展，原样保留分隔符之间的可打印 ASCII。
        let matching_id = parts.next().ok_or(Error::MatchingId)?;
        let oid = parts.next();
        let confirmation_required = match parts.next() {
            Some("1") => true,
            None => false,
            _ => return Err(Error::ConfirmationFlag),
        };
        let oid = match oid {
            None => None,
            Some("") if confirmation_required => None,
            Some(value) if valid_oid(value) => Some(value.into()),
            _ => return Err(Error::Oid),
        };
        // §4.1 要求忽略表 8 最后一项之后的扩展。
        Ok(Self {
            smdp: smdp.into(),
            matching_id: matching_id.into(),
            oid,
            confirmation_required,
        })
    }
}

impl TryFrom<String> for ActivationCode {
    type Error = ActivationCodeError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        input.parse()
    }
}

impl From<ActivationCode> for String {
    fn from(code: ActivationCode) -> Self {
        let mut text = format!("LPA:1${}${}", code.smdp, code.matching_id());
        if code.oid.is_some() || code.confirmation_required {
            text.push('$');
            text.push_str(code.oid().unwrap_or_default());
        }
        if code.confirmation_required {
            text.push_str("$1");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_activation_code_shapes() {
        for (suffix, oid, required) in [
            ("", None, false),
            ("$1.3.6.1.4", Some("1.3.6.1.4"), false),
            ("$$1", None, true),
            ("$2.100.3$1", Some("2.100.3"), true),
        ] {
            let input = format!("LPA:1$smdp.example.org$AB-12{suffix}");
            let code = ActivationCode::parse(&input).unwrap();
            assert_eq!(code.smdp(), "smdp.example.org");
            assert_eq!(code.matching_id(), "AB-12");
            assert_eq!(code.oid(), oid);
            assert_eq!(code.confirmation_required(), required);
            assert!(!format!("{code:?}").contains("AB-12"));
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(serde_json::from_str::<ActivationCode>(&json).unwrap(), code);
            assert_eq!(String::from(code), input);
        }
    }

    #[test]
    fn preserves_operator_token_case_and_punctuation() {
        let input = "LPA:1$smdp.example.org$Ab_c.123:xyz-9 +/~$$1";
        let code = ActivationCode::parse(input).unwrap();
        assert_eq!(code.matching_id(), "Ab_c.123:xyz-9 +/~");
        assert_eq!(String::from(code), input);
    }

    #[test]
    fn accepts_empty_token_and_ignores_extensions() {
        let code = ActivationCode::parse("LPA:1$EXAMPLE.ORG$$1.0$1$FUTURE").unwrap();
        assert_eq!(code.matching_id(), "");
        assert_eq!(code.oid(), Some("1.0"));
        assert!(code.confirmation_required());
    }

    #[test]
    fn checks_body_length_excluding_lpa_prefix() {
        let mut input = String::from("LPA:1$smdp.example$");
        input.push_str(&"A".repeat(259 - input.len()));
        assert!(ActivationCode::parse(&input).is_ok());
        input.push('A');
        assert_eq!(
            ActivationCode::parse(&input),
            Err(ActivationCodeError::Encoding)
        );
    }

    #[test]
    fn rejects_malformed_fields_and_unsafe_hosts() {
        for input in [
            "",
            "1$example.org$A",
            "LPA:2$example.org$A",
            "LPA:1$$A",
            "LPA:1$example.org",
            "LPA:1$example.org$A\tB",
            "LPA:1$example.org$A\x7f",
            "LPA:1$example.org$中文",
            "LPA:1$example.org$A\n",
            "LPA:1$example.org$A$",
            "LPA:1$example.org$A$$0",
            "LPA:1$example.org$A$$1234",
            "LPA:1$example.org$A$1.3$",
        ] {
            assert!(ActivationCode::parse(input).is_err(), "{input:?}");
        }
        for host in [
            "127.0.0.1",
            "localhost",
            "x..org",
            "a-.org",
            "-a.org",
            "https://x.org",
            "x.org:443",
            "user@x.org",
            "x.org/p",
            "x.org?x",
            "a_b.org",
            "x.org.",
        ] {
            let input = format!("LPA:1${host}$ID");
            assert_eq!(
                ActivationCode::parse(&input),
                Err(ActivationCodeError::Address)
            );
        }
        for oid in ["1", "1.40", "0.100", "3.1", "2.a", "2.01", "2.3.", "2..3"] {
            let input = format!("LPA:1$example.org$ID${oid}");
            assert_eq!(ActivationCode::parse(&input), Err(ActivationCodeError::Oid));
        }
    }
}
