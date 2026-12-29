//! S98 之后保持独立于业务进程的监管和恢复能力。
use crate::{
    decide::{consume, prevent_ramdump, start_splash},
    executable, run,
    state::{self, remove, write},
    text,
    watchdog::{self, Health},
    BootPaths,
};
use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::{config::BootMode, AppConfig};
use mu5250_qmi::dms::{Dms, OperatingMode};
use mu5250_sys::{firewall, mount_present, net, power, Device, RAM_TARGETS};
use std::{
    collections::VecDeque,
    fs, io,
    os::unix::{fs::FileTypeExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

const GOVERNOR: &str = "/sys/devices/system/cpu/cpufreq/policy0/scaling_governor";
const USB_OP: &str = "/sys/class/android_usb/android0/usb_op";
const SWITCH: &str = "/tmp/mu5250/switch-stock";
const RETRY: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(200);
const STEADY_POLL: Duration = Duration::from_secs(30);
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn notify(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

fn setup() -> Result<()> {
    // SAFETY: 本进程是独立的启动器。处理函数只操作无锁原子值。
    unsafe {
        #[cfg(target_os = "linux")]
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error().into());
        }
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGUSR2] {
            if libc::signal(sig, notify as *const () as libc::sighandler_t) == libc::SIG_ERR {
                return Err(io::Error::last_os_error().into());
            }
        }
    }
    Ok(())
}

fn signal(pid: i32, sig: i32) {
    if pid.unsigned_abs() > 1 {
        // SAFETY: PID 为托管子进程、其独立进程组或经 procfs 核对的启动画面。
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn exited(pid: i32) -> bool {
    // SAFETY: 只回收已知的直属子进程。
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) == pid }
}

fn splash_pid(p: &BootPaths) -> Option<i32> {
    let pid: i32 = text(p.tmp("bootsplash.pid")).parse().ok()?;
    let args = fs::read(p.path(&format!("/proc/{pid}/cmdline"))).ok()?;
    let mut args = args.split(|&b| b == 0);
    (pid > 1
        && args.next()? == p.bin("mu5250-ui").as_os_str().as_encoded_bytes()
        && matches!(args.next()?, b"--charger" | b"--bootsplash"))
    .then_some(pid)
}

fn stop_splash(p: &BootPaths) {
    if let Some(pid) = splash_pid(p) {
        signal(pid, libc::SIGTERM);
        for _ in 0..20 {
            if splash_pid(p) != Some(pid) {
                break;
            }
            sleep(Duration::from_millis(25));
        }
        if splash_pid(p) == Some(pid) {
            signal(pid, libc::SIGKILL);
        }
    }
    let _ = remove(&p.tmp("bootsplash.pid"));
}

fn prepare(p: &BootPaths) {
    prevent_ramdump(p);
    let _ = p.run("ip", &["link", "set", "dev", "lo", "up"]);
    let _ = p.run("ip", &["-4", "addr", "replace", "127.0.0.1/8", "dev", "lo"]);
    let _ = p.run("ip", &["-6", "addr", "replace", "::1/128", "dev", "lo"]);
    let krel = text(p.path("/proc/sys/kernel/osrelease"));
    let base = krel.trim_end_matches("-patched");
    let modules = p.path("/lib/modules");
    for module in [
        "rmnet_core",
        "rmnet_eth",
        "rmnet_sch",
        "sitronix-ts",
        "btpower",
    ] {
        if p.path("/sys/module")
            .join(module.replace('-', "_"))
            .exists()
        {
            continue;
        }
        let mut dirs = vec![modules.clone(), modules.join("bt")];
        for release in ["5.15-perf", &krel, base] {
            dirs.push(modules.join(release));
            dirs.push(modules.join(release).join("extra"));
        }
        for dir in dirs {
            let file = dir.join(format!("{module}.ko"));
            if file.is_file() && run(p.system("insmod").arg(file), Duration::from_secs(3)).is_ok() {
                break;
            }
        }
    }
    let _ = p.set("/sys/power/wake_unlock", "dummy_vote_for_reboot");
    let _ = p.set(USB_OP, "1");
}

fn radio(p: &BootPaths, mode: OperatingMode) -> Result<()> {
    // 离线根目录下不接触真实 QRTR。
    if p.root != Path::new("/") {
        return Ok(());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(4), async {
                Dms::connect().await?.set_operating_mode(mode).await
            })
            .await?
        })
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Exit,
    Stock,
    Continue,
}

fn requested(p: &BootPaths) -> Action {
    match SIGNAL.load(Ordering::Relaxed) {
        libc::SIGTERM | libc::SIGINT => Action::Exit,
        libc::SIGUSR2 => Action::Stock,
        _ if p.path(SWITCH).exists() => Action::Stock,
        _ => Action::Continue,
    }
}

#[derive(Default)]
struct Unplugged(Option<Instant>);
impl Unplugged {
    fn confirmed(&mut self, now: Instant, external: bool) -> bool {
        if external {
            self.0 = None;
            return false;
        }
        now.duration_since(*self.0.get_or_insert(now)) >= Duration::from_secs(3)
    }
}

fn charger(p: &BootPaths, config: &AppConfig) -> Result<Action> {
    let offmode = p.tmp("offmode-charger");
    if !offmode.try_exists()? {
        return Ok(Action::Continue);
    }
    let mode = state::parse(&text(&offmode))?;
    let _ = power::usb_bind(p, false);
    let _ = p.set(GOVERNOR, "powersave");
    let mut unplugged = Unplugged::default();
    let mut low_power = false;
    let mut next_rf = Instant::now();
    let mut next_ui = Instant::now();
    loop {
        reap_orphans(p, &mut []);
        if p.tmp("charger-poweroff").exists() {
            return Ok(Action::Exit);
        }
        let action = requested(p);
        if action == Action::Exit {
            return Ok(action);
        }
        if action == Action::Stock || p.tmp("charger-poweron").exists() {
            let _ = p.set(GOVERNOR, "schedutil");
            let _ = power::usb_bind(p, true);
            let _ = p.set(USB_OP, "1");
            if let Err(e) = radio(p, OperatingMode::Online) {
                eprintln!("恢复基带在线失败，{e}");
            }
            stop_splash(p);
            remove(&offmode)?;
            remove(&p.tmp("charger-poweron"))?;
            if action == Action::Stock {
                return Ok(action);
            }
            let _lock = p.lock_state()?;
            ensure!(
                p.mode(config)? == mode && !p.base("DISABLE").try_exists()?,
                "充电期间启动意图变更"
            );
            let d = consume(p, mode, config.boot.strike_limit, false)?;
            ensure!(d.mode == "custom", "{}", d.reason);
            let _ = start_splash(p, false);
            return Ok(Action::Continue);
        }
        if unplugged.confirmed(Instant::now(), power::Usb::read(p).external()) {
            if let Err(e) = p.reset_charging() {
                eprintln!("复位充电限制失败，{e}");
            }
            run(&mut p.system("poweroff"), Duration::from_secs(5))?;
            return Ok(Action::Exit);
        }
        if !low_power
            && Instant::now() >= next_rf
            && text(p.path("/sys/class/remoteproc/remoteproc0/state")) == "running"
        {
            low_power = radio(p, OperatingMode::LowPower).is_ok();
            next_rf = Instant::now() + RETRY;
        }
        if Instant::now() >= next_ui
            && splash_pid(p).is_none()
            && !p.tmp("charger-poweron").exists()
        {
            start_splash(p, true)?;
            next_ui = Instant::now() + RETRY;
        }
        sleep(TICK);
    }
}

#[derive(Debug, Default)]
struct Job {
    pid: Option<i32>,
    attempted: Option<Instant>,
}

impl Job {
    fn due(&self) -> bool {
        self.pid.is_none() && self.attempted.is_none_or(|t| t.elapsed() >= RETRY)
    }
    fn start(&mut self, cmd: &mut Command) -> Result<()> {
        self.attempted = Some(Instant::now());
        // 单独的进程组涵盖 mu5250d 及其 hostapd、ipacm、DNS 和代理子进程。
        let child = cmd.process_group(0).stdin(Stdio::null()).spawn()?;
        self.pid = Some(child.id() as i32);
        Ok(())
    }
    fn finished(&mut self, pid: i32) {
        if self.pid == Some(pid) {
            self.pid = None;
        }
    }
}

/// launch 独占子进程回收。离线测试与其他测试共享进程，只等待本用例启动的 PID。
fn reap_orphans(p: &BootPaths, jobs: &mut [&mut Job]) {
    if p.root != Path::new("/") {
        for job in jobs.iter_mut() {
            if job.pid.is_some_and(exited) {
                job.pid = None;
            }
        }
        return;
    }
    loop {
        // SAFETY: 所有服务都由本单线程循环通过 waitpid 监管。
        let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        for job in jobs.iter_mut() {
            job.finished(pid);
        }
    }
}

#[derive(Debug, Default)]
struct Crashes {
    recent: VecDeque<Instant>,
    retry: Option<Instant>,
}
impl Crashes {
    fn record(&mut self, now: Instant) -> bool {
        self.recent
            .retain(|t| now.duration_since(*t) < Duration::from_secs(300));
        self.recent.push_back(now);
        self.retry = Some(now + Duration::from_secs(2 << (self.recent.len() - 1).min(3)));
        self.recent.len() >= 4
    }
    fn failed(&mut self, p: &BootPaths, now: Instant) -> Result<()> {
        if self.record(now) {
            let counted = (|| -> Result<()> {
                let _lock = p.lock_state()?;
                write(
                    &p.state("boot_fail_count"),
                    &p.failures()?.saturating_add(1).to_string(),
                )
            })();
            if let Err(e) = counted {
                eprintln!("更新启动失败计数失败，{e}");
            }
            bail!("daemon_crash_loop");
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Supervisor {
    daemon: Job,
    ui: Job,
    ssh: Job,
    tried_script: bool,
}

impl Supervisor {
    fn reap(&mut self, p: &BootPaths) -> bool {
        let daemon = self.daemon.pid;
        reap_orphans(p, &mut [&mut self.daemon, &mut self.ui, &mut self.ssh]);
        if let Some(group) = daemon.filter(|_| self.daemon.pid.is_none()) {
            if let Err(e) = p.reset_charging() {
                eprintln!("守护进程退出后复位充电失败，{e}");
            }
            // 守护进程早退后，先清理遗留的业务子进程，再允许重新拉起。
            signal(-group, libc::SIGTERM);
            sleep(Duration::from_millis(100));
            signal(-group, libc::SIGKILL);
            return true;
        }
        false
    }

    fn ensure_ssh(&mut self, p: &BootPaths) {
        if !self.ssh.due() || watchdog::ports(p).contains(&22) {
            return;
        }
        let script = p.path("/data/bin/start-dropbear.sh");
        let binary = p.path("/data/bin/dropbear");
        let mut cmd = if executable(&script) && (!self.tried_script || !executable(&binary)) {
            self.tried_script = true;
            Command::new(script)
        } else {
            let mut cmd = Command::new(binary);
            cmd.args(["-F", "-R", "-p", "22"]);
            cmd
        };
        if let Err(e) = self.ssh.start(&mut cmd) {
            eprintln!("启动保底 SSH 失败，{e}");
        }
    }

    fn daemon(&mut self, p: &BootPaths) -> Result<()> {
        self.daemon
            .start(
                Command::new(p.bin("mu5250d"))
                    .args(["--mode", "takeover", "--config"])
                    .arg(p.base("config.toml"))
                    .arg("--socket")
                    .arg(p.socket())
                    .args(["--http-addr", "0.0.0.0:80"]),
            )
            .context("启动 mu5250d 失败")
    }

    fn ui(&mut self, p: &BootPaths) {
        if !self.ui.due() || self.daemon.pid.is_none() || !socket_ready(p) {
            return;
        }
        if let Some(pid) = splash_pid(p) {
            signal(pid, libc::SIGUSR1);
            sleep(Duration::from_millis(40));
        }
        let _ = remove(&p.tmp("bootsplash.pid"));
        if let Err(e) = self.ui.start(
            Command::new(p.bin("mu5250-ui"))
                .arg("--socket")
                .arg(p.socket()),
        ) {
            eprintln!("启动主界面失败，{e}");
        }
    }

    fn supervise(&mut self, p: &BootPaths, config: &AppConfig) -> Result<Action> {
        let deadline = Instant::now() + Duration::from_secs(config.boot.watchdog_secs.into());
        self.ensure_ssh(p);
        self.daemon(p)?;
        let _ = write(&p.tmp("boot-stage"), "60|Starting services");
        let mut next_probe = Instant::now();
        let mut last = Health::default();
        let mut ready = false;
        let mut crashes = Crashes::default();
        loop {
            let died = self.reap(p);
            let action = requested(p);
            if action != Action::Continue {
                return Ok(action);
            }
            if !ready && self.daemon.pid.is_none() {
                bail!("mu5250d exited early");
            }
            if !ready && Instant::now() >= deadline {
                bail!("watchdog_timeout_{}s {last:?}", config.boot.watchdog_secs);
            }
            if ready && died {
                crashes.failed(p, Instant::now())?;
            }
            if ready
                && self.daemon.pid.is_none()
                && crashes.retry.is_some_and(|t| Instant::now() >= t)
            {
                if let Err(e) = self.daemon(p) {
                    eprintln!("重启 mu5250d 失败，{e}");
                    crashes.failed(p, Instant::now())?;
                }
            }
            self.ui(p);
            if Instant::now() >= next_probe {
                self.ensure_ssh(p);
                if text(p.path(USB_OP)) != "1" {
                    let _ = p.set(USB_OP, "1");
                }
                if !ready {
                    last =
                        Health::probe(p, self.daemon.pid.is_some(), config.lan.address, deadline);
                    self.reap(p);
                    if last.ready()
                        && self.daemon.pid.is_some()
                        && Instant::now() < deadline
                        && requested(p) == Action::Continue
                    {
                        watchdog::healthy(p)?;
                        ready = true;
                    }
                }
                next_probe = Instant::now() + if ready { STEADY_POLL } else { watchdog::POLL };
            }
            sleep(if ready {
                Duration::from_secs(1)
            } else {
                TICK.min(deadline.saturating_duration_since(Instant::now()))
            });
        }
    }

    fn stop(&mut self, p: &BootPaths) {
        stop_splash(p);
        for pid in [self.ui.pid, self.daemon.pid].into_iter().flatten() {
            signal(pid, libc::SIGTERM);
        }
        // mu5250d 正常关闭时要释放 WDS、NAS 和业务子进程，保底 SSH 独立保留。
        let start = Instant::now();
        while self.daemon.pid.is_some() || self.ui.pid.is_some() {
            self.reap(p);
            if start.elapsed() >= Duration::from_secs(15) {
                for group in [self.daemon.pid, self.ui.pid].into_iter().flatten() {
                    signal(-group, libc::SIGKILL);
                }
                break;
            }
            sleep(Duration::from_millis(50));
        }
        for sig in [libc::SIGTERM, libc::SIGKILL] {
            for pid in adopted_services(p) {
                signal(pid, sig);
            }
            sleep(Duration::from_millis(50));
            self.reap(p);
        }
        if let Err(e) = p.reset_charging() {
            eprintln!("复位充电限制失败，{e}");
        }
    }

    fn replay(&mut self, p: &BootPaths, limit: Duration) {
        let skipped = p.tmp("skipped-rcd");
        let mut seen = 0;
        loop {
            let lines = fs::read_to_string(&skipped).unwrap_or_default();
            let before = seen;
            for script in lines.lines().skip(before).map(Path::new) {
                seen += 1;
                if executable(script)
                    && (script.parent() == Some(&p.path("/etc/rc.d"))
                        || script.parent() == Some(&p.path("/etc/init.d")))
                {
                    if let Err(e) = replay_script(script, limit) {
                        eprintln!("重放 {} 失败，{e}", script.display());
                    }
                    self.reap(p);
                }
            }
            if seen == before {
                break;
            }
        }
    }

    fn fallback_to_stock(&mut self, p: &BootPaths, reason: &str) {
        let mut processes = format!(
            "mu5250d={:?} mu5250-ui={:?} SSH={:?}",
            self.daemon.pid, self.ui.pid, self.ssh.pid
        );
        for pid in [self.daemon.pid, self.ui.pid, self.ssh.pid, splash_pid(p)]
            .into_iter()
            .flatten()
            .chain(adopted_services(p))
        {
            let stat = text(p.path(&format!("/proc/{pid}/stat")));
            if !stat.is_empty() {
                processes.push('\n');
                processes.push_str(&stat);
            }
        }
        watchdog::record_failure(p, reason, &processes);
        self.stop(p);
        if p.tmp("offmode-charger").exists() {
            let _ = p.set(GOVERNOR, "schedutil");
            let _ = power::usb_bind(p, true);
            let _ = radio(p, OperatingMode::Online);
            let _ = remove(&p.tmp("offmode-charger"));
        }
        let wan_down = net::clear_wan(p);
        for target in RAM_TARGETS {
            for _ in 0..8 {
                if mount_present(p, target) != Some(true) {
                    break;
                }
                if let Err(e) = run(
                    p.system("umount").arg("-l").arg(p.path(target)),
                    Duration::from_secs(3),
                ) {
                    eprintln!("卸载 {target} 失败，{e}");
                }
            }
        }
        if wan_down {
            firewall::clear_tables(p);
        } else {
            eprintln!("WAN 未关闭，保留防火墙");
        }
        if let Err(e) = write(&p.tmp("boot-decision"), "stock") {
            eprintln!("发布原厂启动决策失败，{e}");
        }
        let _ = remove(&p.path(SWITCH));
        self.replay(p, Duration::from_secs(30));
        self.ssh.attempted = None;
        self.tried_script = false;
        self.ensure_ssh(p);
    }
}

fn replay_script(script: &Path, limit: Duration) -> Result<()> {
    // 原厂服务可能驻留后台，不能用管道等待所有后代关闭输出。
    let mut child = Command::new(script)
        .arg("boot")
        .env("MU5250_STOCK_FALLBACK", "1")
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "退出 {status}");
            return Ok(());
        }
        if start.elapsed() >= limit {
            signal(-(child.id() as i32), libc::SIGKILL);
            let _ = child.wait();
            bail!("执行超时");
        }
        sleep(Duration::from_millis(20));
    }
}

fn socket_ready(p: &BootPaths) -> bool {
    if !p
        .socket()
        .metadata()
        .is_ok_and(|m| m.file_type().is_socket())
    {
        return false;
    }
    // 不能让未被 accept 的满队列阻塞健康检查和原厂回退。
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    rt.block_on(async {
        matches!(
            tokio::time::timeout(TICK, tokio::net::UnixStream::connect(p.socket())).await,
            Ok(Ok(_))
        )
    })
}

/// 只处理已经被本监管器收养的业务进程，避免干扰原厂同名服务或 SSH。
fn adopted_services(p: &BootPaths) -> Vec<i32> {
    if p.root != Path::new("/") {
        return Vec::new();
    }
    let own = std::process::id();
    let children = p.path(&format!("/proc/{own}/task/{own}/children"));
    text(children)
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .filter(|pid: &i32| {
            matches!(
                text(p.path(&format!("/proc/{pid}/comm"))).as_str(),
                "mu5250d"
                    | "mu5250-ui"
                    | "hostapd"
                    | "ipacm"
                    | "dnsmasq"
                    | "odhcpd"
                    | "mihomo"
                    | "sing-box"
            )
        })
        .collect()
}

pub fn launch(p: &BootPaths) -> Result<()> {
    ensure!(text(p.tmp("boot-decision")) == "custom", "未选择接管启动");
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(p.tmp("launch.lock"))?;
    lock.try_lock().context("已有启动管理进程")?;
    let mut supervisor = Supervisor::default();
    let result = (|| {
        if p.root == Path::new("/") {
            setup()?;
        }
        prepare(p);
        let config = p.config()?;
        let action = charger(p, &config)?;
        if action != Action::Continue {
            return Ok(action);
        }
        supervisor.supervise(p, &config)
    })();
    let result = match requested(p) {
        Action::Continue => result,
        action => Ok(action),
    };
    match result {
        Ok(Action::Exit) => supervisor.stop(p),
        Ok(Action::Stock) => {
            if let Err(e) = p.set_mode(BootMode::Stock, false) {
                eprintln!("保存原厂启动模式失败，{e}");
                let _ = p.disable();
            }
            supervisor.fallback_to_stock(p, "switch-stock");
        }
        Err(e) => {
            supervisor.fallback_to_stock(p, &format!("{e:#}"));
            return Err(e);
        }
        Ok(Action::Continue) => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn script(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn prepare_attempts_all_loopback_commands_even_if_ip_fails() {
        let dir = tempfile::tempdir().unwrap();
        let p = BootPaths::under(dir.path());
        let log = p.path("/ip.log");
        script(
            &p.path("/sbin/ip"),
            &format!("echo \"$*\" >> '{}'; exit 1", log.display()),
        );
        prepare(&p);
        assert_eq!(
            text(log),
            "link set dev lo up\n-4 addr replace 127.0.0.1/8 dev lo\n-6 addr replace ::1/128 dev lo"
        );
    }

    #[test]
    fn replay_appended_lines_once_after_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let p = BootPaths::under(dir.path());
        fs::create_dir_all(p.path("/tmp")).unwrap();
        let list = p.tmp("skipped-rcd");
        let a = p.path("/etc/rc.d/S01");
        let b = p.path("/etc/rc.d/S02");
        let c = p.path("/etc/rc.d/S03");
        let log = p.tmp("replay");
        script(&a, "sleep 20 & wait");
        script(
            &b,
            &format!(
                "echo b >> '{}'; echo '{}' >> '{}'",
                log.display(),
                c.display(),
                list.display()
            ),
        );
        script(&c, &format!("echo c >> '{}'", log.display()));
        fs::write(&list, format!("{}\n{}\n", a.display(), b.display())).unwrap();
        let start = Instant::now();
        Supervisor::default().replay(&p, Duration::from_secs(3));
        assert!((Duration::from_secs(3)..Duration::from_secs(12)).contains(&start.elapsed()));
        assert_eq!(text(log), "b\nc");
    }

    #[test]
    fn crash_reset_and_sliding_restart_budget() {
        let dir = tempfile::tempdir().unwrap();
        let p = BootPaths::under(dir.path());
        let cur = p.path("/sys/class/qcom-battery/restrict_cur");
        fs::create_dir_all(cur.parent().unwrap()).unwrap();
        fs::write(&cur, "0").unwrap();
        let mut s = Supervisor::default();
        s.daemon
            .start(Command::new("/bin/sh").args(["-c", "exit 1"]))
            .unwrap();
        let now = Instant::now();
        while !s.reap(&p) {
            assert!(now.elapsed() < Duration::from_secs(5));
            sleep(TICK);
        }
        assert_eq!(text(cur), "1000000");
        let mut c = Crashes::default();
        for (offset, delay) in [(0, 2), (2, 4), (6, 8), (307, 2), (309, 4), (313, 8)] {
            let t = now + Duration::from_secs(offset);
            c.failed(&p, t).unwrap();
            assert_eq!(c.retry, Some(t + Duration::from_secs(delay)));
        }
        assert_eq!(
            c.failed(&p, now + Duration::from_secs(321))
                .unwrap_err()
                .to_string(),
            "daemon_crash_loop"
        );
        assert_eq!(p.failures().unwrap(), 1);
    }

    #[test]
    fn usb_loss_requires_three_continuous_seconds() {
        let now = Instant::now();
        let mut unplugged = Unplugged::default();
        for (ms, external, confirmed) in [
            (0, false, false),
            (2900, true, false),
            (3000, false, false),
            (5999, false, false),
            (6000, false, true),
        ] {
            assert_eq!(
                unplugged.confirmed(now + Duration::from_millis(ms), external),
                confirmed
            );
        }
    }
}
