use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::{
    config::{BandSelection, ChargePolicy, SmsForwardConfig},
    esim::{ActivationCode, SimSlot},
    ipc::{IpcRequest, IpcResponse, SOCKET_PATH},
    sms::SendSmsRequest,
    SecretString,
};
use serde::de::DeserializeOwned;
use std::{env, path::PathBuf, process::ExitCode};

const HELP: &str = "mu5250-ctl [--socket <path>] [--json] <command>
  status | traffic | identity | redial | mode auto|4g|5g|prefer_5g
  modem roaming on|off | modem apn <name|auto>
  lock-bands <LTE列表|-> <NR列表|-> | unlock-bands
  wifi on|off | wifi config '<JSON>' | wifi block <mac> | wifi unblock <mac>
  charge normal|limited|bypass|0|1|2
  typec-role source|sink | powerbank on|off | usb-mode auto|rndis|charging|debug
  proxy start [mihomo|sing-box] | proxy stop | proxy mode direct|rule|global | proxy status
  sms list <槽位> | sms send <槽位> <号码> <正文> | sms delete <槽位> <ID>
  sms-forward status | sms-forward test
  sms-forward set on|off [<SendKey>|-|keep|clear] [逗号分隔的标签] [noip开关 on|off]
  sim slots | sim switch <槽位>
  esim info|profiles|notifications <槽位>
  esim enable|disable|delete <槽位> <ICCID>
  esim rename <槽位> <ICCID> <昵称>
  esim download <槽位> <激活码|-> [确认码|-]
  esim report <槽位> <通知序号>
  brightness <0–100> | screen on|off | switch-stock | reboot | shutdown

频段列表用逗号分隔。激活码、确认码或 SendKey 用 - 时从标准输入读取一行。
转发默认保留密钥，标签默认为 MU5250,短信，noip 默认为 off。";

fn slot(v: &str) -> Result<SimSlot> {
    match v {
        "1" => Ok(SimSlot::Slot1),
        "2" => Ok(SimSlot::Slot2),
        _ => bail!("卡槽应为 1 或 2"),
    }
}
fn switch(s: &str) -> Result<bool> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => bail!("需要 on 或 off"),
    }
}
fn value<T: DeserializeOwned>(s: &str) -> Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(s.into()))?)
}
fn bands(s: &str) -> Result<Vec<u16>> {
    if s == "-" {
        return Ok(vec![]);
    }
    s.split(',').map(|x| Ok(x.parse()?)).collect()
}
fn secret(s: &str) -> Result<String> {
    if s != "-" {
        return Ok(s.to_owned());
    }
    let mut buf = String::new();
    ensure!(std::io::stdin().read_line(&mut buf)? > 0, "缺少输入");
    Ok(buf.trim_end_matches(['\n', '\r']).to_owned())
}
fn parse(args: &[&str]) -> Result<IpcRequest> {
    use IpcRequest::*;
    let req = match args {
        ["status"] | ["proxy", "status"] => GetStatus,
        ["traffic"] => GetTrafficHistory,
        ["identity"] => GetDeviceIdentity,
        ["redial"] => Redial,
        ["modem", "roaming", s] => SetDataRoaming {
            enabled: switch(s)?,
        },
        ["modem", "apn", name] => SetApn {
            apn: (*name != "auto").then(|| name.to_string()),
        },
        ["mode", m] => SetNetworkMode { mode: value(m)? },
        ["lock-bands", lte, nr] => LockBands {
            bands: BandSelection {
                lte: bands(lte)?,
                nr: bands(nr)?,
            },
        },
        ["unlock-bands"] => UnlockBands,
        ["wifi", s] => SetWifiEnabled {
            enabled: switch(s)?,
        },
        ["wifi", "config", json] => SetWifiConfig {
            config: serde_json::from_str(json)?,
        },
        ["wifi", "block", mac] => BlockWifiClient {
            mac: mac.to_string(),
        },
        ["wifi", "unblock", mac] => UnblockWifiClient {
            mac: mac.to_string(),
        },
        ["charge", s] => SetChargePolicy {
            policy: match *s {
                "0" | "normal" => ChargePolicy::Normal,
                "1" | "limited" => ChargePolicy::Limited,
                "2" | "bypass" => ChargePolicy::Bypass,
                _ => bail!("充电策略无效"),
            },
        },
        ["typec-role", role @ ("source" | "sink")] => SwapTypecPowerRole {
            to_source: *role == "source",
        },
        ["powerbank", s] => SetPowerbankEnabled {
            enabled: switch(s)?,
        },
        ["usb-mode", m] => SetUsbMode { mode: value(m)? },
        ["proxy", "start"] => StartProxy {
            engine: Default::default(),
        },
        ["proxy", "start", engine] => StartProxy {
            engine: value(engine)?,
        },
        ["proxy", "stop"] => StopProxy,
        ["proxy", "mode", m] => SetProxyMode { mode: value(m)? },
        ["sms-forward", "status"] => GetSmsForward,
        ["sms-forward", "test"] => TestSmsForward,
        ["sms-forward", "set", state, rest @ ..] if rest.len() <= 3 => SetSmsForward {
            enabled: switch(state)?,
            sendkey: match rest.first().copied() {
                None | Some("keep" | "clear") => None,
                Some(s) => Some(secret(s)?.into()),
            },
            clear_sendkey: rest.first() == Some(&"clear"),
            tags: rest.get(1).map_or_else(
                || SmsForwardConfig::default().tags,
                |s| s.split(',').map(str::to_owned).collect(),
            ),
            noip: rest
                .get(2)
                .map(|s| switch(s))
                .transpose()?
                .unwrap_or_default(),
        },
        ["sms", "list", s] => ListSms { slot: slot(s)? },
        ["sms", "send", s, to, text] => SendSms {
            message: SendSmsRequest {
                slot: slot(s)?,
                to: to.to_string(),
                text: text.to_string(),
            },
        },
        ["sms", "delete", s, id] => DeleteSms {
            slot: slot(s)?,
            id: id.parse()?,
        },
        ["sim", "slots"] | ["sim", "list"] => ListSimSlots,
        ["sim", "switch", s] => SwitchSimSlot { slot: slot(s)? },
        ["esim", "info", s] => GetEuiccInfo { slot: slot(s)? },
        ["esim", "profiles", s] => ListEsimProfiles { slot: slot(s)? },
        ["esim", "enable", s, i] => EnableEsimProfile {
            slot: slot(s)?,
            iccid: i.to_string(),
        },
        ["esim", "disable", s, i] => DisableEsimProfile {
            slot: slot(s)?,
            iccid: i.to_string(),
        },
        ["esim", "delete", s, i] => DeleteEsimProfile {
            slot: slot(s)?,
            iccid: i.to_string(),
        },
        ["esim", "rename", s, i, n] => RenameEsimProfile {
            slot: slot(s)?,
            iccid: i.to_string(),
            nickname: n.to_string(),
        },
        ["esim", "download", s, a, rest @ ..] if rest.len() <= 1 => DownloadAndInstallEsimProfile {
            slot: slot(s)?,
            activation_code: ActivationCode::parse(&secret(a)?)?,
            confirmation_code: rest
                .first()
                .map(|v| secret(v))
                .transpose()?
                .map(SecretString::from),
        },
        ["esim", "notifications", s] => ListEsimNotifications { slot: slot(s)? },
        ["esim", "report", s, n] => ReportEsimNotification {
            slot: slot(s)?,
            sequence: n.parse()?,
        },
        ["brightness", n] => SetBrightness {
            percent: n.parse()?,
        },
        ["screen", s] => SetScreenPower { on: switch(s)? },
        ["switch-stock"] => SwitchToStock,
        ["reboot"] => Reboot,
        ["shutdown"] => Shutdown,
        _ => bail!("{HELP}"),
    };
    req.validate()?;
    Ok(req)
}

fn main() -> Result<ExitCode> {
    let mut socket = PathBuf::from(SOCKET_PATH);
    let mut json = false;
    let mut args = vec![];
    let mut it = env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "--socket" => socket = it.next().context("缺少套接字路径")?.into(),
            "--json" => json = true,
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            "--" => {
                args.extend(it);
                break;
            }
            _ => args.push(s),
        }
    }
    let parts = args.iter().map(String::as_str).collect::<Vec<_>>();
    let response = mu5250_daemon::ipc::request(&socket, parse(&parts)?)?;
    let val = if parts == ["proxy", "status"] {
        match &response {
            IpcResponse::Status { snapshot } => serde_json::to_value(&snapshot.proxy)?,
            _ => serde_json::to_value(&response)?,
        }
    } else {
        serde_json::to_value(&response)?
    };
    if json {
        println!("{val}")
    } else {
        match &response {
            IpcResponse::Ok => println!("操作成功"),
            IpcResponse::Error { message, .. } => eprintln!("{message}"),
            _ => println!("{}", serde_json::to_string_pretty(&val)?),
        }
    }
    Ok(if matches!(response, IpcResponse::Error { .. }) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sms_forward_commands() {
        assert_eq!(
            parse(&["sms-forward", "status"]).unwrap(),
            IpcRequest::GetSmsForward
        );
        assert_eq!(
            parse(&["sms-forward", "test"]).unwrap(),
            IpcRequest::TestSmsForward
        );
        let key = "scx-1234-0123456789ABabcd";
        let req = parse(&["sms-forward", "set", "on", key, "A,B", "on"]).unwrap();
        assert!(!format!("{req:?}").contains(key));
        assert!(
            matches!(req, IpcRequest::SetSmsForward { enabled: true, tags, noip: true, .. } if tags == ["A", "B"])
        );
        assert!(parse(&["sms-forward", "set", "on", "bad"]).is_err());
        assert!(matches!(
            parse(&["sms-forward", "set", "off", "clear"]).unwrap(),
            IpcRequest::SetSmsForward {
                clear_sendkey: true,
                sendkey: None,
                ..
            }
        ));
    }
    #[test]
    fn power_commands() {
        assert_eq!(
            parse(&["typec-role", "source"]).unwrap(),
            IpcRequest::SwapTypecPowerRole { to_source: true }
        );
        assert_eq!(
            parse(&["powerbank", "off"]).unwrap(),
            IpcRequest::SetPowerbankEnabled { enabled: false }
        );
        assert_eq!(
            parse(&["usb-mode", "auto"]).unwrap(),
            IpcRequest::SetUsbMode {
                mode: mu5250_proto::config::UsbMode::Auto
            }
        );
        assert!(parse(&["typec-role", "invalid"]).is_err());
        assert!(parse(&["usb-mode", "invalid"]).is_err());
    }
    #[test]
    fn history_identity_and_client_commands() {
        assert_eq!(parse(&["traffic"]).unwrap(), IpcRequest::GetTrafficHistory);
        assert_eq!(parse(&["identity"]).unwrap(), IpcRequest::GetDeviceIdentity);
        let mac = "02:00:aa:BB:12:34";
        assert_eq!(
            parse(&["wifi", "block", mac]).unwrap(),
            IpcRequest::BlockWifiClient { mac: mac.into() }
        );
        assert_eq!(
            parse(&["wifi", "unblock", mac]).unwrap(),
            IpcRequest::UnblockWifiClient { mac: mac.into() }
        );
        for action in ["block", "unblock"] {
            assert!(parse(&["wifi", action, "00:00:00:00:00:00"]).is_err());
            assert!(parse(&["wifi", action, "xx"]).is_err());
            assert!(parse(&["wifi", action]).is_err());
        }
    }
    #[test]
    fn modem_settings() {
        for (s, enabled) in [("on", true), ("off", false)] {
            assert_eq!(
                parse(&["modem", "roaming", s]).unwrap(),
                IpcRequest::SetDataRoaming { enabled }
            );
        }
        for (s, apn) in [("auto", None), ("cmnet", Some("cmnet".into()))] {
            assert_eq!(
                parse(&["modem", "apn", s]).unwrap(),
                IpcRequest::SetApn { apn }
            );
        }
        assert!(parse(&["modem", "roaming", "auto"]).is_err());
        assert!(parse(&["modem", "apn", "bad apn"]).is_err());
        assert!(parse(&["modem", "apn"]).is_err());
    }
    #[test]
    fn command_shapes() {
        assert!(matches!(
            parse(&["mode", "5g"]).unwrap(),
            IpcRequest::SetNetworkMode { .. }
        ));
        assert!(parse(&["lock-bands", "1,3", "41,78"]).is_ok());
        assert!(parse(&["brightness", "101"]).is_err());
        assert!(parse(&["sim", "switch", "3"]).is_err());
        assert!(parse(&["esim", "download", "2", "LPA:1$example.org$abc$$1"]).is_err());
        assert!(parse(&["sms", "send", "1", "10086", "a\nb"]).is_ok());
    }
}
