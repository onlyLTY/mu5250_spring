//! B31 rc.common 分流。原厂脚本独立保留，回退重放不再触发决策。
use crate::{
    state::{atomic, remove},
    BootPaths,
};
use anyhow::{ensure, Result};
use mu5250_proto::config::BootMode;
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

const MARKER: &str = "# mu5250_spring B31 rc.common";
const WRAPPER: &str = r#"#!/bin/sh
# mu5250_spring B31 rc.common
if [ "${MU5250_STOCK_FALLBACK:-0}" != 1 ] && [ "${2:-}" = boot ] && [ -x @BOOT@ ]; then
    if [ ! -f @DECISION@ ]; then
        @BOOT@ decide-boot || echo stock > @DECISION@
    fi
    if [ "$(cat @DECISION@ 2>/dev/null)" = custom ]; then
        case "${1##*/}" in
            S02rpmb.init|S03*|S04*|S05diag-router.init|S05qrng.init|S05tz_log.init|\
            S06smcinvoke.init|S07qcedev.init|S07sfsconfig.init|\
            S09boot|S09qseecomd.init|S09ssgtzd.init|\
            S10adbd.init|adbd.init|S10wlan-cnss.init|\
            S11sysctl|S12rmtstorage.init|S15init-mss.init|S16proxy_vote.init|\
            S20reboot-daemon.init|S50qwesd.init) ;;
            S98postboot.init)
                ( . @STOCK@ )
                nohup @BOOT@ launch >@LOG@ 2>&1 </dev/null &
                exit 0
                ;;
            *)
                ( umask 077; printf '%s\n' "$1" >> @SKIPPED@ )
                exit 0
                ;;
        esac
    fi
fi
. @STOCK@
"#;

pub fn render(p: &BootPaths) -> String {
    let mut script = WRAPPER.to_owned();
    for (key, path) in [
        ("@BOOT@", p.bin("mu5250-boot")),
        ("@DECISION@", p.tmp("boot-decision")),
        ("@STOCK@", p.path("/etc/rc.common.stock")),
        ("@LOG@", p.state("boot.log")),
        ("@SKIPPED@", p.tmp("skipped-rcd")),
    ] {
        let name = path.to_string_lossy();
        let quoted = if name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        {
            name.into_owned()
        } else {
            format!("'{}'", name.replace('\'', "'\\''"))
        };
        script = script.replace(key, &quoted);
    }
    script
}

fn syntax(script: &[u8]) -> Result<()> {
    let mut sh = Command::new("/bin/sh")
        .arg("-n")
        .stdin(Stdio::piped())
        .spawn()?;
    sh.stdin.take().unwrap().write_all(script)?;
    ensure!(sh.wait()?.success(), "rc.common 语法检查失败");
    Ok(())
}

fn original(bytes: &[u8]) -> Result<()> {
    let content = String::from_utf8_lossy(bytes);
    ensure!(
        !content.trim().is_empty()
            && !content.contains(MARKER)
            && !content.contains("rc.common.stock")
            && !content.contains("MU5250_STOCK_FALLBACK"),
        "原厂 rc.common 缺失或已被包装，拒绝覆盖"
    );
    syntax(bytes)
}

pub fn installed(p: &BootPaths) -> bool {
    fs::read_to_string(p.path("/etc/rc.common")).is_ok_and(|s| s.contains(MARKER))
}

pub fn enable(p: &BootPaths) -> Result<()> {
    p.config()?;
    let current = p.path("/etc/rc.common");
    let backup = p.path("/etc/rc.common.stock");
    let wrapper = render(p);
    syntax(wrapper.as_bytes())?;
    if !backup.try_exists()? {
        let bytes = fs::read(&current)?;
        original(&bytes)?;
        atomic(
            &backup,
            &bytes,
            current.metadata()?.permissions().mode() & 0o777,
            false,
        )?;
    }
    original(&fs::read(&backup)?)?;
    p.disable()?;
    atomic(&current, wrapper.as_bytes(), 0o755, true)?;
    p.set_mode(BootMode::Once, true)
}

pub fn uninstall(p: &BootPaths) -> Result<()> {
    let backup = p.path("/etc/rc.common.stock");
    let bytes = fs::read(&backup)?;
    original(&bytes)?;
    let mode = backup.metadata()?.permissions().mode() & 0o777;
    p.disable()?;
    atomic(&p.path("/etc/rc.common"), &bytes, mode, true)?;
    remove(&p.base("DISABLE"))
}
