use anyhow::{bail, ensure, Result};
use mu5250_boot::{rc_common, state, BootPaths};
use mu5250_proto::config::BootMode;
use mu5250_sys::power::Usb;
use std::process::Command;

const HELP: &str = "mu5250-bootctl <命令>
  status [--json]
  mode <stock|once|persistent> [--promote]
  enable | disable | uninstall | render-rc-common
  switch-stock [--no-reboot] | poweroff
  init-config  从原厂 wlan2 配置初始化缺失的 config.toml";

fn execute(p: &BootPaths, args: &[&str]) -> Result<()> {
    match args {
        [] | ["status"] | ["status", "--json"] => {
            let status = p.status();
            if args.len() == 2 {
                println!("{status}");
            } else if let Some(entries) = status.as_object() {
                for (key, value) in entries {
                    if let Some(s) = value.as_str() {
                        println!("{key}={s}");
                    } else {
                        println!("{key}={value}");
                    }
                }
            }
        }
        ["mode", mode] | ["mode", mode, "--promote"] => {
            p.set_mode(state::parse(mode)?, args.len() == 3)?;
        }
        ["enable"] => rc_common::enable(p)?,
        ["disable"] => p.disable()?,
        ["uninstall"] => rc_common::uninstall(p)?,
        ["render-rc-common"] => print!("{}", rc_common::render(p)),
        ["init-config"] => state::init_config(p)?,
        ["switch-stock"] | ["switch-stock", "--no-reboot"] | ["poweroff"] => {
            let shutdown = args[0] == "poweroff";
            if !shutdown {
                p.set_mode(BootMode::Stock, false)?;
            }
            if let Err(e) = p.reset_charging() {
                eprintln!("充电复位失败，{e}");
            }
            if shutdown {
                let _lock = p.lock_state()?;
                let once = p.state("poweroff_charger_once");
                if Usb::read(p).external() {
                    state::write(&once, "1")?;
                } else {
                    state::remove(&once)?;
                }
            }
            if args.len() == 1 {
                let cmd = if shutdown {
                    "/sbin/poweroff"
                } else {
                    "/sbin/reboot"
                };
                ensure!(
                    Command::new(p.path(cmd)).status()?.success(),
                    "{cmd} 执行失败"
                );
            }
        }
        ["--help" | "-h"] => println!("{HELP}"),
        _ => bail!("{HELP}"),
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    execute(
        &BootPaths::default(),
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mu5250_boot::text;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn bootctl_commands_use_injected_root() {
        let dir = tempfile::tempdir().unwrap();
        let p = BootPaths::under(dir.path());
        fs::create_dir_all(p.path("/etc")).unwrap();
        let rc = p.path("/etc/rc.common");
        fs::write(&rc, "#!/bin/sh\nexit 0\n").unwrap();
        for _ in 0..2 {
            execute(&p, &["enable"]).unwrap();
            let status = p.status();
            assert_eq!(status["boot_mode"], "once");
            assert_eq!(status["hook_installed"], true);
            assert_eq!(status["promote_on_healthy"], true);
        }
        execute(&p, &["disable"]).unwrap();
        assert!(p.base("DISABLE").is_file());
        execute(&p, &["mode", "persistent"]).unwrap();
        assert!(!p.base("DISABLE").exists());
        assert_eq!(p.config().unwrap().boot.mode, BootMode::Custom);
        let cur = p.path("/sys/class/qcom-battery/restrict_cur");
        let online = p.path("/sys/class/power_supply/usb/online");
        let poweroff = p.path("/sbin/poweroff");
        for f in [&cur, &online, &poweroff] {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
        }
        fs::write(&cur, "0").unwrap();
        fs::write(&online, "1").unwrap();
        fs::write(&poweroff, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&poweroff, fs::Permissions::from_mode(0o755)).unwrap();
        execute(&p, &["poweroff"]).unwrap();
        assert_eq!(text(&cur), "1000000");
        assert!(p.state("poweroff_charger_once").is_file());
        assert_eq!(text(p.state("boot_mode")), "persistent");
        fs::write(&online, "0").unwrap();
        execute(&p, &["poweroff"]).unwrap();
        assert!(!p.state("poweroff_charger_once").exists());
        execute(&p, &["switch-stock", "--no-reboot"]).unwrap();
        assert_eq!(text(p.state("boot_mode")), "stock");
        fs::write(p.base("config.toml"), "[broken").unwrap();
        execute(&p, &["uninstall"]).unwrap();
        assert_eq!(text(&rc), "#!/bin/sh\nexit 0");
    }
}
