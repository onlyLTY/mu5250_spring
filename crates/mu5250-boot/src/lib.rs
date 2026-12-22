//! B31 启动分流、关机充电与原厂恢复。
pub mod decide;
pub mod launch;
pub mod rc_common;
pub mod state;
pub mod watchdog;

use anyhow::{ensure, Result};
use mu5250_sys::{power, Device};
use std::{
    fs,
    io::Write,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct BootPaths {
    pub root: PathBuf,
    pub health_addr: SocketAddr,
}

impl Default for BootPaths {
    fn default() -> Self {
        Self::under("/")
    }
}

impl BootPaths {
    pub fn under(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            health_addr: ([127, 0, 0, 1], 80).into(),
        }
    }
    pub fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }
    pub fn base(&self, name: &str) -> PathBuf {
        self.path("/data/mu5250_spring").join(name)
    }
    pub fn state(&self, name: &str) -> PathBuf {
        self.base("state").join(name)
    }
    pub fn bin(&self, name: &str) -> PathBuf {
        self.base("bin").join(name)
    }
    pub fn tmp(&self, name: &str) -> PathBuf {
        self.path("/tmp").join(format!(".mu5250-{name}"))
    }
    pub fn socket(&self) -> PathBuf {
        self.path(mu5250_proto::ipc::SOCKET_PATH)
    }
    pub fn system(&self, name: &str) -> Command {
        for dir in ["/sbin", "/usr/sbin", "/bin", "/usr/bin"] {
            let path = self.path(dir).join(name);
            if executable(&path) {
                return Command::new(path);
            }
        }
        Command::new(self.path("/sbin").join(name))
    }
    pub fn reset_charging(&self) -> Result<()> {
        if self.root == Path::new("/") {
            power::reset_charging_for_shutdown()
        } else {
            power::reset(self)
        }
    }
}

impl Device for BootPaths {
    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        run(self.system(program).args(args), Duration::from_secs(3))
    }
    fn exists(&self, path: &str) -> bool {
        self.path(path).exists()
    }
    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(self.path(path)).ok()
    }
    fn list(&self, path: &str) -> Vec<String> {
        fs::read_dir(self.path(path))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    }
    fn write(&self, path: &str, value: &str) -> Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(self.path(path))?
            .write_all(value.as_bytes())?;
        Ok(())
    }
}

pub fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn text(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// 短命系统工具不能无限期阻塞引导。输出仅用于读取小段 ip/abctl 结果。
fn run(command: &mut Command, timeout: Duration) -> Result<String> {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "{command:?} 退出 {status}");
            return Ok(String::from_utf8_lossy(&child.wait_with_output()?.stdout)
                .trim()
                .into());
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{command:?} 超时")
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests;
