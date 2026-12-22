//! S03 之后的单次决策。持久状态同步完成前绝不公布 custom。
use crate::{
    executable,
    state::{self, remove, write},
    text, BootPaths,
};
use anyhow::{ensure, Result};
use mu5250_proto::config::BootMode;
use mu5250_sys::Device;
use std::{
    fs,
    process::{Command, Stdio},
};

#[derive(Debug, PartialEq, Eq)]
pub struct Decision {
    pub mode: &'static str,
    pub reason: String,
}

impl Decision {
    fn stock(reason: impl Into<String>) -> Self {
        Self {
            mode: "stock",
            reason: reason.into(),
        }
    }
}

pub(crate) fn prevent_ramdump(p: &BootPaths) {
    let _ = p.set("/sys/module/qcom_dload_mode/parameters/download_mode", "0");
    for rp in p.list("/sys/class/remoteproc") {
        if rp.starts_with("remoteproc") {
            let prefix = format!("/sys/class/remoteproc/{rp}");
            if text(p.path(&format!("{prefix}/name"))) == "4080000.remoteproc-mss" {
                let _ = p.set(&format!("{prefix}/recovery"), "enabled");
            }
        }
    }
}

fn reset_pressed(gpio: &str) -> bool {
    gpio.lines().any(|line| {
        let mut words = line.split_whitespace();
        matches!(words.next(), Some("gpio93" | "gpio93:" | "gpio-93"))
            && words.any(|w| w == "in")
            && matches!(words.next(), Some("low" | "lo"))
    })
}

pub(crate) fn start_splash(p: &BootPaths, charger: bool) -> Result<()> {
    if !charger {
        write(&p.tmp("boot-stage"), "0|Initializing")?;
    }
    let mut child = Command::new(p.bin("mu5250-ui"))
        .arg(if charger { "--charger" } else { "--bootsplash" })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Err(e) = write(&p.tmp("bootsplash.pid"), &child.id().to_string()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(())
}

/// 充电界面长按开机也只能通过此处消费意图，防止绕过熔断。
pub(crate) fn consume(p: &BootPaths, mode: BootMode, limit: u8, dry_run: bool) -> Result<Decision> {
    let status = match mode {
        BootMode::Stock => return Ok(Decision::stock("stock")),
        BootMode::Once => {
            if !dry_run {
                p.save_mode(BootMode::Stock)?;
            }
            "STARTING_ONCE".into()
        }
        BootMode::Custom => {
            let fails = p.failures()?;
            if fails >= limit.into() {
                if !dry_run {
                    p.reset_stock()?;
                }
                return Ok(Decision::stock(format!("strike_limit_{fails}")));
            }
            if !dry_run {
                write(&p.state("boot_fail_count"), &(fails + 1).to_string())?;
            }
            format!("STARTING_PERSISTENT {}", fails + 1)
        }
    };
    if !dry_run {
        write(&p.state("last_boot_status"), &status)?;
    }
    Ok(Decision {
        mode: "custom",
        reason: status,
    })
}

fn evaluate(p: &BootPaths, dry_run: bool) -> Result<Decision> {
    if p.base("DISABLE").try_exists()? {
        return Ok(Decision::stock("DISABLE"));
    }
    let _lock = if dry_run { None } else { Some(p.lock_state()?) };
    if reset_pressed(&text(p.path("/sys/kernel/debug/gpio"))) {
        if !dry_run {
            p.reset_stock()?;
        }
        return Ok(Decision::stock("gpio-93"));
    }
    for bin in ["mu5250d", "mu5250-boot"] {
        if !executable(&p.bin(bin)) {
            return Ok(Decision::stock(format!("missing_{bin}")));
        }
    }
    let config = p.config()?;
    let mode = p.mode(&config)?;
    let once = p.state("poweroff_charger_once");
    let forced = once.try_exists()?;
    if forced && !dry_run {
        remove(&once)?;
    }
    let charger = forced
        || text(p.path("/sys/class/power/zte_power/event_power_on_event")) == "2"
        || matches!(
            text(p.path("/sys/class/power/zte_power/boot")).as_str(),
            "0x2" | "2"
        );
    let decision = if charger && mode != BootMode::Stock {
        if !dry_run {
            write(&p.tmp("offmode-charger"), state::name(mode))?;
            write(&p.state("last_boot_status"), "OFF_MODE_CHARGER")?;
        }
        Decision {
            mode: "custom",
            reason: "OFF_MODE_CHARGER".into(),
        }
    } else {
        consume(p, mode, config.boot.strike_limit, dry_run)?
    };
    if !dry_run && decision.mode == "custom" {
        write(&p.tmp("boot-decision"), "custom")?;
        if let Err(e) = start_splash(p, charger) {
            // 常规开机允许无屏运行，充电模式不能在没有电源键监听的情况下等待。
            ensure!(!charger, "充电界面启动失败，{e}");
            eprintln!("启动画面不可用，{e}");
        }
    }
    Ok(decision)
}

pub fn decide(p: &BootPaths, dry_run: bool) -> Result<Decision> {
    if !dry_run {
        prevent_ramdump(p);
    }
    let d = evaluate(p, dry_run).unwrap_or_else(|e| Decision::stock(format!("启动预检失败，{e}")));
    if !dry_run && d.mode == "stock" {
        write(&p.tmp("boot-decision"), "stock")?;
        let _ = fs::remove_file(p.tmp("offmode-charger"));
        let _ = write(&p.state("last_boot_status"), &format!("STOCK {}", d.reason));
        if d.reason != "stock" {
            let _ = write(&p.state("last_fallback_reason"), &d.reason);
        }
    }
    Ok(d)
}
