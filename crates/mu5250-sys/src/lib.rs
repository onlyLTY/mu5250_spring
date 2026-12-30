//! Linux 设备、网络接口与系统服务适配层。

pub const DRM_DEVICE: &str = "/dev/dri/card0";
pub const BACKLIGHT: &str = "/sys/class/leds/led:lcd/brightness";

pub mod firewall;
pub mod ipa;
pub mod lan;
pub mod net;
pub mod power;
pub mod proxy;
pub mod time;
pub mod wifi;

use anyhow::{bail, Result};
use std::time::Duration;

/// 设备访问和子进程生命周期。测试替身可以只实现所需操作。
pub trait Device: Send + Sync {
    fn read(&self, _path: &str) -> Option<String> {
        None
    }
    fn exists(&self, path: &str) -> bool {
        self.read(path).is_some()
    }
    fn list(&self, _path: &str) -> Vec<String> {
        vec![]
    }
    fn read_link(&self, path: &str) -> Option<String> {
        self.read(path)
    }
    fn symlink(&self, _target: &str, path: &str) -> Result<()> {
        bail!("无法创建符号链接 {path}")
    }
    fn unlink(&self, path: &str) -> Result<()> {
        bail!("无法移除符号链接 {path}")
    }
    /// 文件系统总块数、空闲块数和每块字节数。
    fn filesystem_blocks(&self, _path: &str) -> Option<(u64, u64, u64)> {
        None
    }
    fn write(&self, path: &str, _value: &str) -> Result<()> {
        bail!("无法写入 {path}")
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        bail!("无法创建 {path}")
    }
    fn rmdir(&self, _path: &str) -> Result<()> {
        Ok(())
    }
    fn save(&self, path: &str, _data: &[u8]) -> Result<()> {
        bail!("无法保存 {path}")
    }
    /// 按 0644 原子发布公共文件。replace 为 false 时保留已有文件。
    fn save_public(&self, path: &str, data: &[u8], replace: bool) -> Result<()> {
        if replace || !self.exists(path) {
            self.save(path, data)?;
        }
        Ok(())
    }
    fn remove(&self, _path: &str) {}
    fn run(&self, program: &str, _args: &[&str]) -> Result<String> {
        bail!("无法运行 {program}")
    }
    fn hostapd_query(&self, _ctrl_dir: &str, _iface: &str, _cmd: &str) -> Option<Result<String>> {
        None
    }
    fn ipv6_neighbors(
        &self,
        _iface: &str,
    ) -> Option<std::collections::HashMap<String, Vec<String>>> {
        None
    }
    fn spawn(
        &self,
        program: &str,
        _args: &[&str],
        _env: &[(&str, &str)],
    ) -> Result<Box<dyn Process>> {
        bail!("无法启动 {program}")
    }
    fn delay(&self, _duration: Duration) {}
    fn country(&self, _iface: &str, _cc: &str) -> Result<()> {
        bail!("驱动不支持国家码")
    }
    fn offloads(&self) {}
    fn set(&self, path: &str, value: &str) -> Result<()> {
        self.write(path, &format!("{value}\n"))
    }
    fn number(&self, path: &str) -> Option<i64> {
        self.read(path)?.trim().parse().ok()
    }
}
pub trait Process: Send {
    fn running(&mut self) -> bool;
    fn stop(&mut self);
}

#[derive(Default, Clone, Copy)]
pub struct Linux;
#[cfg(not(target_os = "linux"))]
impl Device for Linux {}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn statvfs_blocks(path: &str) -> Option<(u64, u64, u64)> {
    let path = std::ffi::CString::new(path).ok()?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: path 以 NUL 结尾，statvfs 成功时填充整个结构。
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    // fsblkcnt_t 和 unsigned long 的宽度随平台变化。
    fn widen(value: impl Into<u64>) -> u64 {
        value.into()
    }
    Some((
        widen(stat.f_blocks),
        widen(stat.f_bfree),
        widen(stat.f_frsize),
    ))
}

#[cfg(all(test, unix))]
#[test]
fn statvfs_reports_a_real_filesystem_and_handles_missing_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (total, free, size) = statvfs_blocks(dir.path().to_str().unwrap()).unwrap();
    assert!(total > 0 && free <= total && size > 0);
    assert!(statvfs_blocks(dir.path().join("missing").to_str().unwrap()).is_none());
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn save_public_file(path: &str, data: &[u8], replace: bool) -> Result<()> {
    use anyhow::Context;
    use std::{fs::Permissions, io::Write, os::unix::fs::PermissionsExt, path::Path};

    let path = Path::new(path);
    if !replace && path.exists() {
        return Ok(());
    }
    let dir = path.parent().context("缺少配置目录")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o644))?;
    if replace {
        tmp.persist(path)?;
        return Ok(());
    }
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error.into()),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use anyhow::{ensure, Context};
    use std::{
        fs,
        io::Write,
        os::unix::fs::DirBuilderExt,
        path::Path,
        process::{Child, Command, Stdio},
    };
    struct Service(Child);
    impl Process for Service {
        fn running(&mut self) -> bool {
            matches!(self.0.try_wait(), Ok(None))
        }
        fn stop(&mut self) {
            if !self.running() {
                return;
            }
            // The live, unreaped child owns this PID.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            for _ in 0..40 {
                if !self.running() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    impl Drop for Service {
        fn drop(&mut self) {
            self.stop()
        }
    }
    impl Device for Linux {
        fn hostapd_query(&self, ctrl_dir: &str, iface: &str, cmd: &str) -> Option<Result<String>> {
            Some(wifi::ctrl::hostapd_query(ctrl_dir, iface, cmd))
        }
        fn ipv6_neighbors(
            &self,
            iface: &str,
        ) -> Option<std::collections::HashMap<String, Vec<String>>> {
            wifi::ctrl::ipv6_neighbors(iface).ok()
        }
        fn country(&self, iface: &str, cc: &str) -> Result<()> {
            ipa::push_wifi_country_code(iface, cc)
        }
        fn offloads(&self) {
            ipa::apply_offloads()
        }
        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(path).ok()
        }
        fn exists(&self, path: &str) -> bool {
            Path::new(path).exists()
        }
        fn read_link(&self, path: &str) -> Option<String> {
            fs::read_link(path)
                .ok()?
                .into_os_string()
                .into_string()
                .ok()
        }
        fn symlink(&self, target: &str, path: &str) -> Result<()> {
            std::os::unix::fs::symlink(target, path).with_context(|| path.to_owned())
        }
        fn unlink(&self, path: &str) -> Result<()> {
            fs::remove_file(path).with_context(|| path.to_owned())
        }
        fn filesystem_blocks(&self, path: &str) -> Option<(u64, u64, u64)> {
            statvfs_blocks(path)
        }
        fn list(&self, path: &str) -> Vec<String> {
            fs::read_dir(path)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        }
        fn write(&self, path: &str, value: &str) -> Result<()> {
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .write_all(value.as_bytes())
                .with_context(|| path.to_owned())
        }
        fn mkdir(&self, path: &str) -> Result<()> {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
            Ok(())
        }
        fn rmdir(&self, path: &str) -> Result<()> {
            fs::remove_dir(path).with_context(|| path.to_owned())
        }
        fn save(&self, path: &str, data: &[u8]) -> Result<()> {
            let dir = Path::new(path).parent().context("缺少配置目录")?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(data)?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
            Ok(())
        }
        fn save_public(&self, path: &str, data: &[u8], replace: bool) -> Result<()> {
            save_public_file(path, data, replace)
        }
        fn remove(&self, path: &str) {
            let _ = fs::remove_file(path);
        }
        fn run(&self, program: &str, args: &[&str]) -> Result<String> {
            let output = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .with_context(|| program.to_string())?;
            ensure!(
                output.status.success(),
                "{program} 执行失败 ({})，{}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        fn spawn(
            &self,
            program: &str,
            args: &[&str],
            env: &[(&str, &str)],
        ) -> Result<Box<dyn Process>> {
            let child = Command::new(program)
                .args(args)
                .envs(env.iter().copied())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| program.to_string())?;
            Ok(Box::new(Service(child)))
        }
        fn delay(&self, duration: Duration) {
            std::thread::sleep(duration)
        }
    }
}

pub const RAM_TARGETS: [&str; 5] = [
    "/etc/misc/wifi/WCNSS_qcom_cfg.ini",
    "/etc/data/ipa/IPACM_cfg.xml",
    lan::IPACM_LOG,
    lan::ZWRT_REDIRECT,
    lan::ZWRT_ROUTER,
];

pub fn mount_present(dev: &dyn Device, target: &str) -> Option<bool> {
    // 固定路径都不含 mountinfo 需要转义的字符。第 5 列是挂载点。
    let mounts = dev.read("/proc/self/mountinfo")?;
    Some(
        mounts
            .lines()
            .any(|line| line.split_ascii_whitespace().nth(4) == Some(target)),
    )
}

#[derive(Default)]
pub struct Services {
    jobs: std::collections::BTreeMap<&'static str, Box<dyn Process>>,
    mounts: Vec<&'static str>,
}
impl Services {
    pub fn running(&mut self, name: &str) -> bool {
        self.jobs.get_mut(name).is_some_and(|p| p.running())
    }
    pub fn stop(&mut self, name: &str) {
        if let Some(mut p) = self.jobs.remove(name) {
            p.stop()
        }
    }
    pub fn start(
        &mut self,
        dev: &dyn Device,
        name: &'static str,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<()> {
        self.stop(name);
        self.jobs.insert(name, dev.spawn(program, args, env)?);
        Ok(())
    }
    pub fn bind(&mut self, dev: &dyn Device, source: &str, target: &'static str) -> Result<()> {
        if !self.mounted(dev, target) {
            dev.run("mount", &["--bind", source, target])?;
            if !self.mounts.contains(&target) {
                self.mounts.push(target);
            }
        }
        Ok(())
    }
    pub fn mounted(&mut self, dev: &dyn Device, target: &'static str) -> bool {
        let tracked = self.mounts.contains(&target);
        let mounted = mount_present(dev, target).unwrap_or(tracked);
        if mounted && !tracked {
            self.mounts.push(target);
        }
        mounted
    }
    pub fn shutdown(&mut self, dev: &dyn Device) {
        for p in self.jobs.values_mut() {
            p.stop()
        }
        self.jobs.clear();
        for mount in self.mounts.drain(..).rev() {
            let _ = dev.run("umount", &[mount]);
        }
    }
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};
    #[derive(Default)]
    pub struct Fake {
        pub files: Mutex<HashMap<String, String>>,
        pub log: Mutex<Vec<String>>,
        write_errors: Mutex<HashMap<String, i32>>,
    }
    impl Fake {
        pub fn put(&self, path: &str, value: &str) {
            self.files.lock().unwrap().insert(path.into(), value.into());
        }
        pub fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.log.lock().unwrap())
        }
        pub fn fail_next_write(&self, path: &str, errno: i32) {
            self.write_errors.lock().unwrap().insert(path.into(), errno);
        }
    }
    #[test]
    fn restarted_service_adopts_existing_mount() {
        let d = Fake::default();
        let mut services = Services::default();
        d.put(
            "/proc/self/mountinfo",
            "76 1 0:9 /src /etc/data/ipa/IPACM_cfg.xml rw - tmpfs tmpfs rw",
        );
        services.bind(&d, "/tmp/ipa", RAM_TARGETS[1]).unwrap();
        assert!(d.take().is_empty());
        services.shutdown(&d);
        assert_eq!(d.take(), ["umount /etc/data/ipa/IPACM_cfg.xml"]);
        d.put(
            "/proc/self/mountinfo",
            "76 1 0:9 /src /etc/data/ipa/IPACM_cfg.xml2 rw - tmpfs tmpfs rw",
        );
        services.bind(&d, "/tmp/ipa", RAM_TARGETS[1]).unwrap();
        assert_eq!(
            d.take(),
            ["mount --bind /tmp/ipa /etc/data/ipa/IPACM_cfg.xml"]
        );
    }
    struct Job(bool);
    impl Process for Job {
        fn running(&mut self) -> bool {
            self.0
        }
        fn stop(&mut self) {
            self.0 = false;
        }
    }
    impl Device for Fake {
        fn symlink(&self, target: &str, path: &str) -> Result<()> {
            self.put(path, target);
            self.log
                .lock()
                .unwrap()
                .push(format!("link {path} -> {target}"));
            Ok(())
        }
        fn unlink(&self, path: &str) -> Result<()> {
            self.files.lock().unwrap().remove(path);
            self.log.lock().unwrap().push(format!("unlink {path}"));
            Ok(())
        }
        fn mkdir(&self, path: &str) -> Result<()> {
            if self.exists(&format!("fail:mkdir {path}")) {
                bail!("simulated mkdir failure")
            }
            self.put(path, "");
            Ok(())
        }
        fn rmdir(&self, path: &str) -> Result<()> {
            let prefix = format!("{path}/");
            self.files
                .lock()
                .unwrap()
                .retain(|key, _| key != path && !key.starts_with(&prefix));
            self.log.lock().unwrap().push(format!("rmdir {path}"));
            Ok(())
        }
        fn save(&self, path: &str, data: &[u8]) -> Result<()> {
            self.put(path, std::str::from_utf8(data)?);
            Ok(())
        }
        fn remove(&self, path: &str) {
            self.files.lock().unwrap().remove(path);
        }
        fn spawn(
            &self,
            program: &str,
            args: &[&str],
            env: &[(&str, &str)],
        ) -> Result<Box<dyn Process>> {
            self.log
                .lock()
                .unwrap()
                .push(format!("spawn {program} {args:?} {env:?}"));
            Ok(Box::new(Job(true)))
        }
        fn read(&self, path: &str) -> Option<String> {
            self.files.lock().unwrap().get(path).cloned()
        }
        fn write(&self, path: &str, value: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!(
                "{}={}",
                path.rsplit('/').next().unwrap(),
                value.trim()
            ));
            if let Some(errno) = self.write_errors.lock().unwrap().remove(path) {
                return Err(std::io::Error::from_raw_os_error(errno).into());
            }
            self.put(path, value);
            Ok(())
        }
        fn run(&self, p: &str, args: &[&str]) -> Result<String> {
            let command = format!("{} {}", p, args.join(" "));
            self.log.lock().unwrap().push(command.clone());
            if self.exists(&format!("fail:{p}")) || self.exists(&format!("fail:{command}")) {
                bail!("simulated {p} failure")
            }
            if let Some(path) = self.read(&format!("create:{p}")) {
                self.put(&path, "");
            }
            Ok(self.read(&command).unwrap_or_default())
        }
        fn delay(&self, duration: Duration) {
            self.log.lock().unwrap().push(format!("delay {duration:?}"));
        }
        fn list(&self, path: &str) -> Vec<String> {
            self.files
                .lock()
                .unwrap()
                .keys()
                .filter_map(|p| {
                    p.strip_prefix(&format!("{path}/"))?
                        .split('/')
                        .next()
                        .map(str::to_owned)
                })
                .collect()
        }
    }
}
