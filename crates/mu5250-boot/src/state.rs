//! 启动意图以 state/boot_mode 为准。TOML 中的 custom 对应 persistent。
use crate::{text, BootPaths};
use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::{config::BootMode, AppConfig};
use std::{
    fs::{self, File, Permissions},
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

pub fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn atomic(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    let dir = path.parent().context("没有父目录")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path)?;
    }
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn write(path: &Path, value: &str) -> Result<()> {
    atomic(path, format!("{value}\n").as_bytes(), 0o600, true)
}

pub fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => File::open(path.parent().context("没有父目录")?)?.sync_all()?,
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn name(mode: BootMode) -> &'static str {
    match mode {
        BootMode::Stock => "stock",
        BootMode::Once => "once",
        BootMode::Custom => "persistent",
    }
}

pub fn parse(mode: &str) -> Result<BootMode> {
    match mode {
        "stock" => Ok(BootMode::Stock),
        "once" => Ok(BootMode::Once),
        "persistent" => Ok(BootMode::Custom),
        _ => bail!("启动模式无效"),
    }
}

impl BootPaths {
    /// 同一时刻只有一个启动决策或管理操作可以修改模式与提升标记。
    pub fn lock_state(&self) -> Result<File> {
        let dir = self.state("");
        if !dir.try_exists()? {
            fs::create_dir_all(&dir)?;
            File::open(self.base(""))?.sync_all()?;
        }
        let lock = File::options()
            .create(true)
            .append(true)
            .open(dir.join(".lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    pub fn config(&self) -> Result<AppConfig> {
        let path = self.base("config.toml");
        if path.try_exists()? {
            AppConfig::load(path).map_err(|_| anyhow::anyhow!("无法读取或校验 config.toml"))
        } else {
            Ok(AppConfig::default())
        }
    }

    pub fn mode(&self, config: &AppConfig) -> Result<BootMode> {
        match fs::read_to_string(self.state("boot_mode")) {
            Ok(s) => parse(s.trim()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(config.boot.mode),
            Err(e) => Err(e.into()),
        }
    }

    pub fn failures(&self) -> Result<u32> {
        match fs::read_to_string(self.state("boot_fail_count")) {
            Ok(s) => Ok(s.trim().parse().context("失败次数无效")?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn save_mode(&self, mode: BootMode) -> Result<()> {
        let path = self.state("boot_mode");
        // 在写入任何可能启用接管的配置之前，先建立持久的保底状态。
        if mode == BootMode::Stock || !path.try_exists()? {
            write(&path, "stock")?;
        }
        let mut config = match self.config() {
            Ok(config) => config,
            // 物理恢复和卸载必须能在配置损坏时完成。已同步的 stock 仍然生效。
            Err(e) if mode == BootMode::Stock => {
                eprintln!("已回到 stock，保留配置文件供修复，{e}");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if config.boot.mode != mode {
            config.boot.mode = mode;
            config.save(self.base("config.toml"))?;
        }
        if mode != BootMode::Stock {
            write(&path, name(mode))?;
        }
        Ok(())
    }

    pub(crate) fn reset_stock(&self) -> Result<()> {
        let mode = self.save_mode(BootMode::Stock);
        write(&self.state("boot_fail_count"), "0")?;
        remove(&self.state("promote_on_healthy"))?;
        remove(&self.state("poweroff_charger_once"))?;
        mode
    }

    pub fn set_mode(&self, mode: BootMode, promote: bool) -> Result<()> {
        ensure!(!promote || mode == BootMode::Once, "--promote 需要 once");
        let _lock = self.lock_state()?;
        self.reset_stock()?;
        if mode != BootMode::Stock {
            if promote {
                write(&self.state("promote_on_healthy"), "1")?;
            }
            self.save_mode(mode)?;
            remove(&self.base("DISABLE"))?;
        }
        Ok(())
    }

    pub fn disable(&self) -> Result<()> {
        let _lock = self.lock_state()?;
        write(&self.base("DISABLE"), "1")?;
        self.reset_stock()
    }

    pub fn status(&self) -> serde_json::Value {
        let config = self.config();
        let mode = self.mode(config.as_ref().unwrap_or(&AppConfig::default()));
        serde_json::json!({
            "boot_mode": mode.ok().map(name),
            "running_mode": if text(self.tmp("boot-decision")) == "custom" {
                if self.tmp("offmode-charger").is_file() { "charger" } else { "custom" }
            } else { "stock" },
            "boot_fail_count": self.failures().ok(),
            "watchdog_secs": config.as_ref().ok().map(|c| c.boot.watchdog_secs),
            "strike_limit": config.as_ref().ok().map(|c| c.boot.strike_limit),
            "last_boot_status": text(self.state("last_boot_status")),
            "last_fallback_reason": text(self.state("last_fallback_reason")),
            "last_rollback_report": self.state("last_rollback_report.log").is_file().then(|| self.state("last_rollback_report.log")),
            "promote_on_healthy": self.state("promote_on_healthy").exists(),
            "disabled": self.base("DISABLE").exists(),
            "hook_installed": crate::rc_common::installed(self),
        })
    }
}

/// 部署时在设备本地生成配置，口令不经 SSH 参数或日志传输。
pub fn init_config(p: &BootPaths) -> Result<()> {
    let _lock = p.lock_state()?;
    let path = p.base("config.toml");
    if path.try_exists()? {
        p.config()?;
        return Ok(());
    }
    let factory = fs::read_to_string(p.path("/data/vendor/wifi/hostapd-wlan2.conf"))?;
    let field = |name| {
        factory
            .lines()
            .filter_map(|s| s.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value)
    };
    let mut c = AppConfig::default();
    c.wifi.ssid = field("ssid").context("原厂配置缺少 SSID")?.into();
    c.wifi.passphrase = Some(
        field("wpa_passphrase")
            .context("原厂配置缺少 Wi-Fi 口令")?
            .into(),
    );
    if let Some(ch) = field("channel").map(str::trim).filter(|s| *s != "0") {
        c.wifi.channel = ch.parse().context("原厂信道无效")?;
    }
    atomic(&path, c.to_toml()?.as_bytes(), 0o600, false)
}
