//! MU5250 守护进程。遥测、IPC 和 HTTP 共享快照与指令执行路径。
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::*,
    ipc::{ErrorCode, IpcEvent, IpcMessage, IpcRequest, IpcResponse},
    telemetry::{ProxyTelemetry, RunningMode, TelemetrySnapshot},
};
use mu5250_qmi::nas::Nas;
use mu5250_sys::{firewall::Firewall, lan, net, power, proxy, wifi, Device, Linux, Services};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch, Mutex};

pub mod http;
pub mod ipc;
mod modem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Monitor,
    Takeover,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Exit,
    Stock,
    Reboot,
    Shutdown,
}
#[derive(Clone)]
pub struct App(Arc<Inner>);
pub struct Inner {
    mode: Mode,
    path: PathBuf,
    config: watch::Sender<AppConfig>,
    snapshot: watch::Sender<TelemetrySnapshot>,
    events: broadcast::Sender<IpcEvent>,
    stop: watch::Sender<Option<Action>>,
    ready: watch::Sender<bool>,
    state: Mutex<Runtime>,
    // 长时间拨号或下载 Profile 时仍需响应拔电、温度变化和限充阈值。
    tuning: Mutex<power::Tuning>,
    charging: Mutex<power::Charging>,
}
impl std::ops::Deref for App {
    type Target = Inner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
#[derive(Default)]
struct Runtime {
    services: Services,
    firewall: Firewall,
    wifi: wifi::AccessPoint,
    link: Option<modem::Link>,
    stall: net::StallDetector,
    last_probe: Option<Instant>,
    last_dial: Option<Instant>,
    screen_off: bool,
    radio_changed: bool,
    started: bool,
}

impl App {
    pub fn new(mode: Mode, path: PathBuf, mut config: AppConfig) -> Result<Self> {
        if mode == Mode::Takeover {
            wifi::Factory::read(&Linux, config.wifi.band).migrate(&mut config.wifi);
        }
        config.validate()?;
        let mut snapshot = TelemetrySnapshot::default();
        snapshot.system.boot_mode = if mode == Mode::Takeover {
            RunningMode::Custom
        } else {
            RunningMode::Stock
        };
        Ok(Self(Arc::new(Inner {
            mode,
            path,
            config: watch::channel(config).0,
            snapshot: watch::channel(snapshot).0,
            events: broadcast::channel(128).0,
            stop: watch::channel(None).0,
            ready: watch::channel(mode == Mode::Monitor).0,
            state: Mutex::new(Runtime::default()),
            tuning: Mutex::new(power::Tuning::default()),
            charging: Mutex::new(power::Charging::default()),
        })))
    }
    pub fn takeover(&self) -> bool {
        self.mode == Mode::Takeover
    }
    pub fn config(&self) -> AppConfig {
        self.config.borrow().clone()
    }
    // 启动管理器在试跑健康后才提升 boot.mode。保存业务设置时须与该提升串行，
    // 并保留磁盘上的最新启动意图，避免用守护进程启动时的 stock 覆盖它。
    fn lock_boot_state(&self) -> Result<Option<std::fs::File>> {
        let path = self.path.with_file_name("state").join(".lock");
        match std::fs::File::options().append(true).open(path) {
            Ok(lock) => {
                lock.lock()?;
                Ok(Some(lock))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    pub fn status(&self) -> TelemetrySnapshot {
        self.snapshot.borrow().clone()
    }
    pub fn stopping(&self) -> bool {
        self.stop.borrow().is_some()
    }
    pub async fn stopped(&self) -> Action {
        let mut rx = self.stop.subscribe();
        let action = rx
            .wait_for(|a| a.is_some())
            .await
            .expect("stop sender owned by app");
        action.unwrap()
    }
    pub fn request_exit(&self, action: Action) {
        self.stop.send_if_modified(|s| {
            if s.is_some() {
                return false;
            }
            *s = Some(action);
            true
        });
    }
    fn emit(&self, e: IpcEvent) {
        let _ = self.events.send(e);
    }
    pub fn background(&self) -> Vec<tokio::task::JoinHandle<()>> {
        vec![
            tokio::spawn(self.clone().sample()),
            tokio::spawn(self.clone().supervise()),
            tokio::spawn(modem::observe_signal(self.clone())),
            tokio::spawn(modem::observe_cards(self.clone())),
            tokio::spawn(modem::sms_events(self.clone())),
        ]
    }
    async fn sample(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let start = Instant::now();
        let mut meter = net::Meter::default();
        loop {
            tick.tick().await;
            let sys = power::system(
                &Linux,
                if self.takeover() {
                    RunningMode::Custom
                } else {
                    RunningMode::Stock
                },
            );
            let mut thermal = power::thermal(&Linux);
            let battery =
                power::battery(&Linux, self.takeover().then(|| self.config().power.policy));
            thermal.battery_mc = thermal.battery_mc.or(battery.temperature_mc);
            if self.takeover() && !self.stopping() {
                let usb = power::Usb::read(&Linux);
                self.tuning.lock().await.sync(&Linux, usb, thermal.cpu_mc);
                let mut charging = self.charging.lock().await;
                if let Err(e) = charging.sync(
                    &Linux,
                    self.config().power.policy,
                    battery.level_percent,
                    usb.external(),
                    sys.uptime_secs,
                ) {
                    tracing::warn!("充电策略应用失败，{e:#}");
                }
            }
            let traffic = net::Counters::read(&Linux).map(|c| meter.update(c, start.elapsed()));
            self.snapshot.send_modify(|s| {
                s.timestamp_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                s.battery = battery;
                s.system = sys;
                s.thermal = thermal;
                if let Some(t) = traffic {
                    s.traffic = t
                } else {
                    s.traffic.uplink_bps = 0;
                    s.traffic.downlink_bps = 0
                }
            });
        }
    }
    async fn supervise(self) {
        if !self.takeover() {
            return;
        }
        loop {
            if self.stopping() {
                return;
            }
            {
                let mut rt = self.state.lock().await;
                if self.stopping() {
                    return;
                }
                let outcome = rt.tick(&self).await;
                if let Err(ref e) = outcome {
                    tracing::warn!("接管服务暂未就绪，{e:#}")
                }
                self.ready.send_replace(
                    outcome.is_ok()
                        && rt.healthy(&self.config())
                        && (!self.config().wifi.enabled || self.snapshot.borrow().wifi.enabled),
                );
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    pub async fn cleanup(&self, action: Action) -> Result<()> {
        let mut rt = self.state.lock().await;
        if self.takeover() {
            rt.firewall.clear(&Linux);
            rt.services.stop("proxy");
        }
        let power_result =
            if self.takeover() || self.charging.lock().await.active() || action != Action::Exit {
                power::reset_charging_for_shutdown()
            } else {
                Ok(())
            };
        if self.takeover() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rt.disconnect(self)).await;
            rt.services.shutdown(&Linux);
            self.tuning.lock().await.restore(&Linux);
            net::clear_wan(&Linux);
            Linux.remove("/tmp/mu5250/ipacm.pid");
            if rt.radio_changed {
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    Nas::connect().await?.reset_all().await
                })
                .await;
            }
        }
        power_result
    }
    pub async fn configure(&self, c: AppConfig) -> Result<()> {
        let mut rt = self.state.lock().await;
        ensure!(!self.stopping(), "守护进程正在退出");
        rt.update(self, c).await
    }
    pub async fn subscribe_proxy(&self, url: &str) -> Result<()> {
        ensure!(self.takeover() && !self.stopping(), "订阅更新需要接管模式");
        let _guard = self.state.lock().await;
        proxy::subscription(&Linux, &self.config().proxy, url).await
    }
    pub async fn dispatch(&self, id: u64, req: IpcRequest) -> IpcResponse {
        if let Err(e) = req.validate() {
            return error(ErrorCode::InvalidRequest, e);
        }
        if matches!(req, IpcRequest::GetStatus) {
            return IpcResponse::Status {
                snapshot: Box::new(self.status()),
            };
        }
        if matches!(req, IpcRequest::Subscribe { .. } | IpcRequest::Unsubscribe) {
            return error(ErrorCode::InvalidRequest, "请通过 IPC 连接订阅");
        }
        if !self.takeover()
            && matches!(
                req,
                IpcRequest::Redial
                    | IpcRequest::SetChargePolicy { .. }
                    | IpcRequest::SetBrightness { .. }
                    | IpcRequest::SetScreenPower { .. }
                    | IpcRequest::SetWifiEnabled { .. }
                    | IpcRequest::SetWifiConfig { .. }
                    | IpcRequest::StartProxy { .. }
                    | IpcRequest::StopProxy
                    | IpcRequest::SetProxyMode { .. }
            )
        {
            return error(ErrorCode::Unsupported, "monitor 模式不接管网络、电源与屏幕");
        }
        let mut rt = self.state.lock().await;
        if self.stopping() {
            return error(ErrorCode::Busy, "正在退出");
        }
        rt.handle(self, id, req)
            .await
            .unwrap_or_else(|e| error(ErrorCode::Device, format!("{e:#}")))
    }
}
fn error(code: ErrorCode, e: impl ToString) -> IpcResponse {
    IpcResponse::Error {
        code,
        message: e.to_string(),
    }
}

fn sync_charge(charging: &mut power::Charging, policy: ChargePolicy) -> Result<()> {
    charging.sync(
        &Linux,
        policy,
        power::battery(&Linux, None).level_percent,
        power::Usb::read(&Linux).external(),
        power::system(&Linux, RunningMode::Custom).uptime_secs,
    )
}
impl Runtime {
    fn healthy(&mut self, c: &AppConfig) -> bool {
        self.started
            && ["ipacm", "dnsmasq", "odhcpd"]
                .iter()
                .all(|k| self.services.running(k))
            && (!c.wifi.enabled || self.services.running("hostapd"))
            && (!c.proxy.enabled || self.services.running("proxy"))
    }
    async fn disconnect(&mut self, app: &App) -> Result<()> {
        if let Some(link) = self.link.as_mut() {
            link.stop().await?
        }
        self.link = None;
        self.stall = net::StallDetector::default();
        self.last_probe = None;
        app.snapshot.send_modify(|s| {
            s.modem.connected = false;
            s.modem.ipv4 = None;
            s.modem.ipv6 = None
        });
        Ok(())
    }
    async fn redial(&mut self, app: &App, c: &ModemConfig) -> Result<()> {
        if self.link.is_some() {
            self.disconnect(app).await?;
            net::clear_wan(&Linux);
        }
        self.last_dial = Some(Instant::now());
        let mut link = modem::Link::dial(c).await?;
        if let Err(e) =
            net::wan(&Linux, &link.settings).and_then(|_| lan::ra(&Linux, &mut self.services))
        {
            let _ = link.stop().await;
            net::clear_wan(&Linux);
            return Err(e);
        }
        app.snapshot.send_modify(|s| {
            s.modem.connected = true;
            s.modem.ipv4 = link.settings[0].ipv4;
            s.modem.ipv6 = link.settings[1].ipv6.map(|v| v.0);
        });
        self.link = Some(link);
        Ok(())
    }
    async fn proxy(&mut self, app: &App, c: &ProxyConfig, restart: bool) -> Result<()> {
        if restart || !c.enabled {
            self.firewall.apply(&Linux, &ProxyConfig::default())?;
            self.services.stop("proxy");
            app.snapshot
                .send_modify(|s| s.proxy = ProxyTelemetry::default());
        }
        if !c.enabled {
            return Ok(());
        }
        proxy::ensure_routes(&Linux, c).await?;
        let ctl = proxy::Controller::new()?;
        if !self.services.running("proxy") {
            proxy::start(&Linux, &mut self.services, c)?;
            if let Err(e) = ctl.ready(c.mode).await {
                self.services.stop("proxy");
                return Err(e);
            }
        } else {
            ctl.set_mode(c.mode).await?
        }
        self.firewall.apply(&Linux, c)?;
        app.snapshot.send_modify(|s| {
            s.proxy = ProxyTelemetry {
                running: true,
                engine: Some(c.engine),
                mode: Some(c.mode),
                current_node: None,
            }
        });
        Ok(())
    }
    async fn tick(&mut self, app: &App) -> Result<()> {
        let c = app.config();
        if !self.started {
            Linux.mkdir("/tmp/mu5250")?;
            self.firewall.apply(&Linux, &ProxyConfig::default())?;
            net::bridge(&Linux, &c.lan)?;
            app.tuning.lock().await.prepare(&Linux);
            if c.wifi.enabled {
                wifi::prepare(&Linux, &mut self.services)?
            }
            if c.modem.network_mode != NetworkMode::Auto
                || c.modem.bands != BandSelection::default()
            {
                let nas = Nas::connect().await?;
                self.radio_changed = true;
                nas.set_mode(c.modem.network_mode).await?;
                nas.lock_bands(&c.modem.bands).await?;
            }
            self.started = true;
        }
        if !self.services.running("dnsmasq") {
            lan::dns(&Linux, &mut self.services, &c.lan)?
        }
        if !self.services.running("odhcpd") {
            lan::ra(&Linux, &mut self.services)?
        }
        if !self.services.running("ipacm") {
            lan::ipacm(&Linux, &mut self.services)?
        }
        if c.wifi.enabled && !self.services.running("hostapd") {
            self.wifi = wifi::AccessPoint::default();
            if let Err(e) = wifi::start(&Linux, &mut self.services, &c.wifi) {
                tracing::warn!("Wi-Fi 启动失败，{e:#}")
            }
        }
        let wifi = self.wifi.status(&Linux, &c.wifi);
        app.snapshot.send_modify(|s| s.wifi = wifi);
        if c.proxy.enabled && !self.services.running("proxy") {
            self.firewall.apply(&Linux, &ProxyConfig::default())?;
            app.snapshot
                .send_modify(|s| s.proxy = ProxyTelemetry::default());
        }
        if let Some(link) = &mut self.link {
            let mut lost = net::ssr(&Linux) || link.lost();
            if !lost
                && self
                    .last_probe
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
            {
                self.last_probe = Some(Instant::now());
                if let Some(counters) = net::Counters::read(&Linux) {
                    lost = self
                        .stall
                        .check(counters, || net::probe(&Linux, counters, &link.settings));
                }
            }
            if lost {
                let _ = tokio::time::timeout(Duration::from_secs(3), self.disconnect(app)).await;
                self.link = None;
                self.last_dial = None;
                self.disconnect(app).await?;
                net::clear_wan(&Linux);
            }
        }
        if self.link.is_none()
            && self
                .last_dial
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            if let Err(e) = self.redial(app, &c.modem).await {
                tracing::warn!("重拨失败，{e:#}")
            }
        }
        if c.proxy.enabled {
            if !self.services.running("proxy") {
                self.proxy(app, &c.proxy, true).await?
            }
            let status = proxy::Controller::new()?.status(c.proxy.engine).await;
            match status {
                Ok(status) => {
                    if status.mode != Some(c.proxy.mode) {
                        proxy::Controller::new()?.set_mode(c.proxy.mode).await?;
                    }
                    app.snapshot.send_modify(|s| s.proxy = status);
                }
                Err(e) => {
                    // 控制器不可达时先恢复直连，再让下一轮托管重启引擎。
                    self.proxy(app, &ProxyConfig::default(), false).await?;
                    return Err(e);
                }
            }
        }
        Ok(())
    }
    async fn update(&mut self, app: &App, mut next: AppConfig) -> Result<()> {
        let old = app.config();
        if next.wifi.passphrase.is_none() {
            next.wifi.passphrase = old.wifi.passphrase.clone()
        }
        next.validate()?;
        ensure!(old.boot == next.boot, "启动配置由 mu5250-bootctl 管理");
        ensure!(
            app.takeover()
                || (old.wifi == next.wifi
                    && old.lan == next.lan
                    && old.proxy == next.proxy
                    && old.power == next.power
                    && old.screen.brightness_percent == next.screen.brightness_percent
                    && old.modem.apn == next.modem.apn
                    && old.modem.roaming == next.modem.roaming),
            "monitor 模式不接管网络、电源与屏幕"
        );
        if old == next {
            return Ok(());
        }
        if next.wifi.enabled && next.wifi != old.wifi {
            let f = wifi::Factory::read(&Linux, next.wifi.band);
            wifi::hostapd(&next.wifi, f.country.as_deref().unwrap_or("CN"))?;
        }
        if old.lan != next.lan {
            lan::dnsmasq(&next.lan)?;
        }
        proxy::config_path(&next.proxy)?;
        let applied = self.apply(app, &old, &next).await;
        let mut charge = if applied.is_ok() && next.power != old.power {
            Some(app.charging.lock().await)
        } else {
            None
        };
        let result = applied.and_then(|()| -> Result<()> {
            if let Some(guard) = charge.as_mut() {
                sync_charge(guard, next.power.policy)?
            }
            let _boot_lock = app.lock_boot_state()?;
            if app.path.try_exists()? {
                next.boot = AppConfig::load(&app.path)
                    .map_err(|_| anyhow::anyhow!("无法读取最新启动配置"))?
                    .boot;
            }
            next.save(&app.path)?;
            Ok(())
        });
        if result.is_err() {
            if let Some(guard) = charge.as_mut() {
                let _ = sync_charge(guard, old.power.policy);
            }
            drop(charge);
            if let Err(e) = self.apply(app, &next, &old).await {
                tracing::warn!("配置恢复失败，{e:#}")
            }
        } else {
            app.config.send_replace(next);
        }
        result
    }
    async fn apply(&mut self, app: &App, old: &AppConfig, next: &AppConfig) -> Result<()> {
        if old.modem.network_mode != next.modem.network_mode {
            Nas::connect()
                .await?
                .set_mode(next.modem.network_mode)
                .await?;
            self.radio_changed = true;
        }
        if old.modem.bands != next.modem.bands {
            Nas::connect().await?.lock_bands(&next.modem.bands).await?;
            self.radio_changed = true;
        }
        if old.modem.apn != next.modem.apn {
            self.redial(app, &next.modem).await?
        }
        if old.screen.brightness_percent != next.screen.brightness_percent && !self.screen_off {
            power::brightness(&Linux, next.screen.brightness_percent)?
        }
        if old.lan != next.lan {
            net::bridge(&Linux, &next.lan)?;
            if old.lan.address != next.lan.address || old.lan.prefix_len != next.lan.prefix_len {
                let _ = Linux.run(
                    "ip",
                    &[
                        "-4",
                        "addr",
                        "del",
                        &format!("{}/{}", old.lan.address, old.lan.prefix_len),
                        "dev",
                        "br-lan",
                    ],
                );
            }
            lan::dns(&Linux, &mut self.services, &next.lan)?;
        }
        if next.wifi != old.wifi {
            wifi::start(&Linux, &mut self.services, &next.wifi)?;
            self.wifi = wifi::AccessPoint::default();
        }
        if old.proxy != next.proxy {
            self.proxy(
                app,
                &next.proxy,
                old.proxy.engine != next.proxy.engine
                    || old.proxy.config_path != next.proxy.config_path,
            )
            .await?;
        }
        Ok(())
    }
    async fn handle(&mut self, app: &App, id: u64, req: IpcRequest) -> Result<IpcResponse> {
        use IpcRequest::*;
        let mut c = app.config();
        match req {
            Redial => self.redial(app, &c.modem).await?,
            SetNetworkMode { mode } => {
                if c.modem.network_mode == mode {
                    Nas::connect().await?.set_mode(mode).await?;
                    self.radio_changed = true
                }
                c.modem.network_mode = mode
            }
            LockBands { bands } => {
                if c.modem.bands == bands {
                    Nas::connect().await?.lock_bands(&bands).await?;
                    self.radio_changed = true;
                }
                c.modem.bands = bands;
            }
            UnlockBands => {
                if c.modem.bands == BandSelection::default() {
                    Nas::connect().await?.unlock_bands().await?;
                    self.radio_changed = true
                }
                c.modem.bands = BandSelection::default()
            }
            SetWifiEnabled { enabled } => c.wifi.enabled = enabled,
            SetWifiConfig { config } => c.wifi = config,
            SetChargePolicy { policy } => {
                if policy == c.power.policy {
                    sync_charge(&mut *app.charging.lock().await, policy)?
                }
                c.power.policy = policy
            }
            SetBrightness { percent } => {
                if percent == c.screen.brightness_percent && !self.screen_off {
                    power::brightness(&Linux, percent)?
                }
                c.screen.brightness_percent = percent
            }
            SetScreenPower { on } => {
                power::brightness(&Linux, if on { c.screen.brightness_percent } else { 0 })?;
                self.screen_off = !on
            }
            StartProxy { engine } => {
                if c.proxy.enabled && c.proxy.engine == engine && !self.services.running("proxy") {
                    self.proxy(app, &c.proxy, true).await?;
                }
                c.proxy.enabled = true;
                c.proxy.engine = engine
            }
            StopProxy => c.proxy.enabled = false,
            SetProxyMode { mode } => c.proxy.mode = mode,
            SwitchSimSlot { slot } => {
                let connected = self.link.is_some();
                if connected {
                    self.disconnect(app).await?;
                    net::clear_wan(&Linux);
                }
                let switched = modem::switch(slot).await;
                if connected {
                    self.last_dial = None;
                }
                switched?;
                app.emit(IpcEvent::SimSlotsChanged {
                    slots: modem::slots().await?,
                });
                if connected {
                    self.redial(app, &c.modem).await?
                }
            }
            SwitchToStock | Reboot | Shutdown => {
                ensure!(cfg!(target_os = "linux"), "系统操作需要 Linux");
                let action = match req {
                    SwitchToStock => {
                        let _boot_lock = app.lock_boot_state()?;
                        c.boot.mode = BootMode::Stock;
                        c.save(&app.path)?;
                        Linux.mkdir("/tmp/mu5250")?;
                        Linux.save("/tmp/mu5250/switch-stock", b"1\n")?;
                        app.emit(IpcEvent::StockFallback {
                            reason: "手动切换原厂".into(),
                        });
                        Action::Stock
                    }
                    Reboot => Action::Reboot,
                    _ => Action::Shutdown,
                };
                app.request_exit(action);
                return Ok(IpcResponse::Ok);
            }
            GetStatus | Subscribe { .. } | Unsubscribe => unreachable!(),
            ListSms { .. }
            | SendSms { .. }
            | DeleteSms { .. }
            | ListSimSlots
            | GetEuiccInfo { .. }
            | ListEsimProfiles { .. }
            | EnableEsimProfile { .. }
            | DisableEsimProfile { .. }
            | RenameEsimProfile { .. }
            | DeleteEsimProfile { .. }
            | DownloadAndInstallEsimProfile { .. }
            | ListEsimNotifications { .. }
            | ReportEsimNotification { .. } => return modem::command(app, id, req).await,
        }
        self.update(app, c).await?;
        Ok(IpcResponse::Ok)
    }
}

#[cfg(test)]
mod boot_tests {
    use super::*;

    #[tokio::test]
    async fn saving_screen_settings_preserves_promoted_boot_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut disk = AppConfig::default();
        let app = App::new(Mode::Monitor, path.clone(), disk.clone()).unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        std::fs::File::create(dir.path().join("state/.lock")).unwrap();
        disk.boot.mode = BootMode::Custom;
        disk.save(&path).unwrap();
        let mut edited = app.config();
        edited.screen.timeout_secs = 90;
        app.configure(edited).await.unwrap();
        let saved = AppConfig::load(path).unwrap();
        assert_eq!(saved.screen.timeout_secs, 90);
        assert_eq!(saved.boot.mode, BootMode::Custom);
        assert_eq!(app.config().boot, saved.boot);
    }
}
