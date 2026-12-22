use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::{
    config::NetworkMode,
    esim::{ActivationCode, SimSlot},
    sms::SendSmsRequest,
    SecretString,
};
use mu5250_qmi::{
    dms::Dms,
    euicc::{Es9Client, EuiccManager, TrustProfile},
    nas::Nas,
    uim::Uim,
    wda::Wda,
    wds::{DialOptions, PacketStatus, WdsDialer},
    wms::Wms,
};
use serde::Serialize;
use serde_json::{json, Value};

const HELP: &str = r#"mu5250-qmi-cli <命令>
  info | signal | band | sim-status | sim-switch <1|2>
  sms-list | sms-send <号码> <正文> | sms-delete <ID>
  set-mode <auto|prefer_5g|5g|4g>
  set-bands <LTE> [NR-SA] [NR-NSA]     逗号分隔，- 保持原值，省略 NSA 时采用 SA 列表
  reset-bands | reset-all | wda-check
  dial [APN|-] [Profile|-] [1|2]       Ctrl+C 结束两路会话
  euicc-info [槽位]                    省略时查询槽位 1
  euicc-profiles <槽位>
  euicc-enable <槽位> <ICCID> | euicc-disable <槽位> <ICCID>
  euicc-nickname <槽位> <ICCID> <昵称> | euicc-delete <槽位> <ICCID>
  euicc-download <槽位> <激活码|-> [确认码|-]
  euicc-notifications <槽位> | euicc-report <槽位> <序号>
槽位为 1 或 2。短信使用当前活动槽位。激活码或确认码为 - 时从标准输入读取一行。
MU5250_ESIM_TRUST 选择 gsma（默认）、china、entrust 或 system。"#;

fn slot(s: &str) -> Result<SimSlot> {
    match s {
        "1" => Ok(SimSlot::Slot1),
        "2" => Ok(SimSlot::Slot2),
        _ => bail!("槽位须为 1 或 2"),
    }
}
fn trust() -> Result<Es9Client> {
    Es9Client::new(match std::env::var("MU5250_ESIM_TRUST").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("gsma") => TrustProfile::Gsma,
        Ok("china") => TrustProfile::China,
        Ok("entrust") => TrustProfile::Entrust,
        Ok("system") => TrustProfile::System,
        _ => bail!("未知根证书配置"),
    })
}
fn secret(arg: &str) -> Result<String> {
    if arg != "-" {
        return Ok(arg.into());
    }
    let mut line = String::new();
    ensure!(std::io::stdin().read_line(&mut line)? > 0, "标准输入为空");
    Ok(line.trim_end_matches(['\r', '\n']).into())
}
fn bands(s: &str) -> Result<Vec<u16>> {
    if s == "-" {
        return Ok(vec![]);
    }
    s.split(',').map(|v| Ok(v.parse()?)).collect()
}
fn output(value: impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}
async fn sim_status() -> Result<()> {
    let uim = Uim::connect().await?;
    let status = uim.card_status().await?;
    let active = status.active_slot().await?;
    let mut cards = vec![];
    for slot in [SimSlot::Slot1, SimSlot::Slot2] {
        if status.gw[slot as usize - 1] == 0xffff {
            continue;
        }
        let (iccid, imsi, spn) = tokio::join!(uim.iccid(slot), uim.imsi(slot), uim.spn(slot));
        cards.push(json!({"slot":slot,"iccid":iccid.ok(),"imsi":imsi.ok(),"spn":spn.ok()}))
    }
    output(json!({"status":status,"active":active,"identities":cards}))
}
async fn sms(cmd: &str, args: &[&str]) -> Result<()> {
    let active = Uim::connect()
        .await?
        .card_status()
        .await?
        .active_slot()
        .await?
        .context("没有活动 SIM 卡")?;
    let wms = Wms::connect().await?;
    match (cmd, args) {
        ("sms-list", []) => {
            let messages = wms.list(active).await?;
            output(
                messages
                    .into_iter()
                    .map(|r| json!({"message":r.message,"ids":r.ids}))
                    .collect::<Vec<_>>(),
            )
        }
        ("sms-send", [to, text]) => output(
            wms.send(&SendSmsRequest {
                slot: active,
                to: to.to_string(),
                text: text.to_string(),
            })
            .await?,
        ),
        ("sms-delete", [id]) => {
            wms.delete(id.parse()?).await?;
            output(json!({"ok":true}))
        }
        _ => bail!("{HELP}"),
    }
}
async fn esim(cmd: &str, args: &[&str]) -> Result<()> {
    let (slot, params) = match args {
        [] if cmd == "euicc-info" => (SimSlot::Slot1, &[][..]),
        [s, rest @ ..] => (slot(s)?, rest),
        _ => bail!("{HELP}"),
    };
    let mut card = EuiccManager::connect(slot).await?;
    let result: Result<Value> = async {
        match (cmd, params) {
            ("euicc-info", []) => return Ok(json!(card.info().await?)),
            ("euicc-profiles", []) => return Ok(json!(card.get_profiles_info().await?)),
            ("euicc-enable", [iccid]) => card.enable_profile(iccid).await?,
            ("euicc-disable", [iccid]) => card.disable_profile(iccid).await?,
            ("euicc-nickname", [iccid, name]) => card.set_nickname(iccid, name).await?,
            ("euicc-delete", [iccid]) => card.delete_profile(iccid).await?,
            ("euicc-download", [activation, rest @ ..]) if rest.len() <= 1 => {
                let code = ActivationCode::parse(&secret(activation)?)?;
                let confirmation = rest
                    .first()
                    .map(|s| secret(s))
                    .transpose()?
                    .map(SecretString::from);
                let imei = Dms::connect().await?.imei().await?;
                return Ok(json!(
                    card.download_and_install(&trust()?, &code, confirmation.as_ref(), &imei)
                        .await?
                ));
            }
            ("euicc-notifications", []) => return Ok(json!(card.list_notifications().await?)),
            ("euicc-report", [n]) => card.report_notification(&trust()?, n.parse()?).await?,
            _ => bail!("{HELP}"),
        }
        Ok(json!({"ok":true}))
    }
    .await;
    let closed = card.close().await;
    let value = result?;
    closed?;
    output(value)
}
async fn dial(args: &[&str]) -> Result<()> {
    ensure!(args.len() <= 3, "{HELP}");
    let opt = DialOptions {
        apn: args.first().filter(|s| **s != "-").map(|s| s.to_string()),
        profile: args
            .get(1)
            .filter(|s| **s != "-")
            .map(|s| s.parse())
            .transpose()?,
        subscription: args.get(2).map(|s| slot(s)).transpose()?,
    };
    let mut dialer = WdsDialer::connect(1, 2, 30).await?;
    let [mut v4, mut v6] = dialer.subscribe();
    let settings = dialer.dial(&opt).await?;
    let result: Result<()> = async {
        output(&settings)?;
        loop {
            let frame = tokio::select! {
                interrupted=tokio::signal::ctrl_c()=>{interrupted?;break},
                frame=v4.recv(),if settings.ipv4.is_some()=>frame?,
                frame=v6.recv(),if settings.ipv6.is_some()=>frame?,
            };
            if frame.msg_id == 0x22 {
                let status = PacketStatus::parse(&frame)?;
                output(&status)?;
                if status.status == 1 {
                    break;
                }
            }
        }
        Ok(())
    }
    .await;
    dialer.stop().await?;
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let argv = std::env::args().skip(1).collect::<Vec<_>>();
    let args = argv.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        [] | ["--help" | "-h" | "help"] => {
            println!("{HELP}");
            return Ok(());
        }
        ["info"] => return output(Dms::connect().await?.info().await?),
        ["signal"] => {
            let nas = Nas::connect().await?;
            let (signal, network) = tokio::join!(nas.signal_info(), nas.registration());
            return output(json!({"cells":signal?,"network":network.ok()}));
        }
        ["band"] => {
            let nas = Nas::connect().await?;
            return output(
                json!({"cells":nas.carriers().await?,"preference":nas.preference().await?}),
            );
        }
        ["sim-status"] => return sim_status().await,
        ["sim-switch", s] => return output(Uim::connect().await?.switch_slot(slot(s)?).await?),
        [cmd @ ("sms-list" | "sms-send" | "sms-delete"), rest @ ..] => return sms(cmd, rest).await,
        ["set-mode", s] => {
            let mode = match *s {
                "auto" => NetworkMode::Auto,
                "prefer_5g" => NetworkMode::Prefer5g,
                "5g" | "nr_only" => NetworkMode::NrOnly,
                "4g" | "lte_only" => NetworkMode::LteOnly,
                _ => bail!("{HELP}"),
            };
            Nas::connect().await?.set_mode(mode).await?
        }
        ["set-bands", lte, rest @ ..] if rest.len() <= 2 => {
            let lte = bands(lte)?;
            let sa = bands(rest.first().unwrap_or(&"-"))?;
            let nsa = rest
                .get(1)
                .map(|s| bands(s))
                .transpose()?
                .unwrap_or_else(|| sa.clone());
            Nas::connect().await?.set_bands(&lte, &sa, &nsa).await?
        }
        ["reset-bands"] => Nas::connect().await?.unlock_bands().await?,
        ["reset-all"] => Nas::connect().await?.reset_all().await?,
        ["wda-check"] => return output(Wda::connect().await?.get_data_format(1).await?),
        ["dial", rest @ ..] => return dial(rest).await,
        [cmd, rest @ ..] if cmd.starts_with("euicc-") => return esim(cmd, rest).await,
        _ => bail!("{HELP}"),
    }
    output(json!({"ok":true}))
}
