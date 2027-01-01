//! MU5250 守护进程。遥测、IPC 和 HTTP 共享快照与指令执行路径。
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::*,
    ipc::{ErrorCode, IpcEvent, IpcMessage, IpcRequest, IpcResponse},
    telemetry::{ApnProfileSummary, ProxyTelemetry, RunningMode, TelemetrySnapshot, WifiTelemetry},
    SecretString,
};
use mu5250_qmi::{codec::QmiError, euicc::apdu::NotEuicc, nas::Nas};
use mu5250_sys::{firewall::Firewall, lan, net, power, proxy, time, wifi, Device, Linux, Services};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch, Mutex};

mod auth;
pub mod http;
pub mod ipc;
mod modem;
mod power_control;
#[cfg(test)]
mod proxy_tests;
mod sms_forward;
mod traffic;
use power_control::PortChange;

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
    auth: auth::Auth,
    config: watch::Sender<AppConfig>,
    snapshot: watch::Sender<TelemetrySnapshot>,
    events: broadcast::Sender<IpcEvent>,
    screens: broadcast::Sender<IpcEvent>,
    stop: watch::Sender<Option<Action>>,
    ready: watch::Sender<bool>,
    state: Mutex<Runtime>,
    hostnames: std::sync::Mutex<wifi::HostnameResolver>,
    traffic: Mutex<traffic::Ledger>,
    sms: modem::Sms,
    sms_forward: sms_forward::ServerChanForwarder,
    device: Box<dyn Device>,
    controller: proxy::Controller,
    #[cfg(test)]
    subscription_source: Option<fn(&str) -> &'static [u8]>,
    #[cfg(test)]
    radio_client: Option<Nas>,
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
enum PortStartup {
    #[default]
    Pending,
    Retry {
        after: tokio::time::Instant,
        failures: u8,
    },
    Done,
}

const HSR_AUTO_ENTER_HOLD: Duration = Duration::from_secs(60);
const HSR_AUTO_ENTER_PCI_CHANGES: u32 = 2;
const HSR_AUTO_EXIT_HOLD: Duration = Duration::from_secs(240);

#[derive(Default)]
struct HsrAutoTracker {
    active: bool,
    enter_since: Option<Instant>,
    last_pci: Option<u16>,
    pci_changes: u32,
    exit_since: Option<Instant>,
}

impl HsrAutoTracker {
    fn update(
        &mut self,
        mode: HighSpeedRailMode,
        hst_detected: bool,
        in_service: bool,
        pci: Option<u16>,
        now: Instant,
    ) -> bool {
        if mode != HighSpeedRailMode::Auto {
            *self = Self::default();
            return mode == HighSpeedRailMode::On;
        }
        if self.active {
            // 脱网不算离开专网，出隧道后重新计时。
            if !in_service || hst_detected {
                self.exit_since = None;
            } else {
                let since = *self.exit_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= HSR_AUTO_EXIT_HOLD {
                    *self = Self::default();
                }
            }
        } else if in_service {
            if !hst_detected {
                *self = Self::default();
            } else {
                let since = *self.enter_since.get_or_insert(now);
                if let Some(pci) = pci {
                    if self.last_pci.replace(pci).is_some_and(|last| last != pci) {
                        self.pci_changes = self.pci_changes.saturating_add(1);
                    }
                }
                if now.saturating_duration_since(since) >= HSR_AUTO_ENTER_HOLD
                    && self.pci_changes >= HSR_AUTO_ENTER_PCI_CHANGES
                {
                    *self = Self {
                        active: true,
                        ..Self::default()
                    };
                }
            }
        }
        self.active
    }
}

#[derive(Default)]
struct Runtime {
    services: Services,
    firewall: Firewall,
    dns_config: Option<(LanConfig, bool)>,
    wifi: wifi::AccessPoint,
    link: Option<modem::Link>,
    stall: net::StallDetector,
    last_probe: Option<Instant>,
    last_dial: Option<Instant>,
    last_ipacm_start: Option<Instant>,
    screen_off: bool,
    radio_changed: bool,
    hsr_active: bool,
    hsr_auto: HsrAutoTracker,
    port_startup: PortStartup,
    started: bool,
}

fn sync_modem_settings(snapshot: &mut TelemetrySnapshot, c: &ModemConfig) {
    snapshot.modem.apn = c.effective_apn().map(str::to_owned);
    snapshot.modem.active_apn_id.clone_from(&c.active_apn_id);
    snapshot.modem.active_apn_name = c.active_apn_profile().map(|p| p.name.clone());
    snapshot.modem.apn_profiles = c
        .apn_profiles
        .iter()
        .map(|p| ApnProfileSummary {
            id: p.id.clone(),
            name: p.name.clone(),
            apn: p.apn.clone(),
        })
        .collect();
    snapshot.modem.roaming_enabled = c.roaming;
    snapshot.modem.high_speed_rail_mode = c.high_speed_rail;
}

fn link_probe_interval(hsr_active: bool) -> Duration {
    Duration::from_secs(if hsr_active { 5 } else { 15 })
}

fn link_redial_backoff(hsr_active: bool) -> Duration {
    Duration::from_secs(if hsr_active { 3 } else { 10 })
}

fn proxy_configured(d: &dyn Device, c: &ProxyConfig) -> bool {
    proxy::config_path(c).is_ok_and(|p| d.exists(&p))
}

fn stopped_proxy_telemetry(d: &dyn Device, c: &ProxyConfig) -> ProxyTelemetry {
    if proxy_configured(d, c) {
        ProxyTelemetry {
            running: false,
            configured: true,
            engine: Some(c.engine),
            mode: Some(c.mode),
            current_node: None,
        }
    } else {
        ProxyTelemetry::default()
    }
}

impl App {
    pub fn new(mode: Mode, path: PathBuf, config: AppConfig) -> Result<Self> {
        Self::new_with_device(mode, path, config, Box::new(Linux))
    }
    fn new_with_device(
        mode: Mode,
        path: PathBuf,
        mut config: AppConfig,
        device: Box<dyn Device>,
    ) -> Result<Self> {
        if mode == Mode::Takeover {
            wifi::Factory::read(&*device, config.wifi.band).migrate(&mut config.wifi);
        }
        config.validate()?;
        let mut snapshot = TelemetrySnapshot::default();
        if mode == Mode::Takeover {
            snapshot.wifi.blacklist.clone_from(&config.wifi.blacklist);
            snapshot.proxy = stopped_proxy_telemetry(&*device, &config.proxy);
        }
        sync_modem_settings(&mut snapshot, &config.modem);
        snapshot.modem.high_speed_rail = config.modem.high_speed_rail == HighSpeedRailMode::On;
        snapshot.system.boot_mode = if mode == Mode::Takeover {
            RunningMode::Custom
        } else {
            RunningMode::Stock
        };
        Ok(Self(Arc::new(Inner {
            mode,
            auth: auth::Auth::load(path.with_file_name("state").join("admin_password"))?,
            traffic: Mutex::new(traffic::Ledger::open(
                path.with_file_name("state").join("traffic_history.json"),
            )?),
            sms: {
                let read = path.with_file_name("state").join("sms_read.json");
                match mode {
                    Mode::Takeover => modem::Sms::open(read)?,
                    Mode::Monitor => modem::Sms::open_monitor(read)?,
                }
            },
            sms_forward: sms_forward::ServerChanForwarder::new()?,
            device,
            controller: proxy::Controller::new()?,
            #[cfg(test)]
            subscription_source: None,
            #[cfg(test)]
            radio_client: None,
            path,
            config: watch::channel(config).0,
            snapshot: watch::channel(snapshot).0,
            events: broadcast::channel(128).0,
            screens: broadcast::channel(32).0,
            stop: watch::channel(None).0,
            ready: watch::channel(mode == Mode::Monitor).0,
            state: Mutex::new(Runtime::default()),
            hostnames: std::sync::Mutex::default(),
            tuning: Mutex::new(power::Tuning::default()),
            charging: Mutex::new(power::Charging::default()),
        })))
    }
    pub fn takeover(&self) -> bool {
        self.mode == Mode::Takeover
    }
    async fn radio_nas(&self) -> Result<Nas> {
        #[cfg(test)]
        if let Some(client) = &self.radio_client {
            return Ok(client.clone());
        }
        Nas::connect().await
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
    fn save_stock(&self, mut config: AppConfig) -> Result<()> {
        let _lock = self.lock_boot_state()?;
        if self.path.try_exists()? {
            config.boot = AppConfig::load(&self.path)?.boot;
        }
        config.boot.mode = BootMode::Stock;
        config.save(&self.path)?;
        Ok(())
    }

    pub fn prepare_shutdown(&self, external: bool) -> Result<()> {
        let dir = self.path.with_file_name("state");
        std::fs::create_dir_all(&dir)?;
        let _lock = self.lock_boot_state()?;
        let once = dir.join("poweroff_charger_once");
        if external {
            save_private(&once, b"1\n")?;
        } else if once.try_exists()? {
            std::fs::remove_file(once)?;
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    pub fn status(&self) -> TelemetrySnapshot {
        self.snapshot.borrow().clone()
    }
    fn roaming_blocked(&self, modem: &ModemConfig) -> bool {
        !modem.roaming && self.snapshot.borrow().modem.roaming == Some(true)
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
        let mut tasks = Vec::new();
        if self.takeover() {
            if let Err(e) = time::ensure_timezone(&Linux) {
                tracing::warn!("初始化时区失败，{e:#}");
            }
            tasks.push(tokio::spawn(self.clone().sync_clock(time::sync_once)));
        }
        tasks.extend([
            tokio::spawn(self.clone().sample()),
            tokio::spawn(self.clone().supervise()),
            tokio::spawn(modem::observe_signal(self.clone())),
            tokio::spawn(modem::observe_cards(self.clone())),
            tokio::spawn(modem::sms_events(self.clone())),
        ]);
        tasks
    }
    async fn sync_clock<F>(self, mut sync: impl FnMut() -> F)
    where
        F: std::future::Future<Output = Result<(i64, u32)>>,
    {
        let run = async {
            let mut snapshot = self.snapshot.subscribe();
            let mut backoff = [5, 15, 30].into_iter();
            let mut synced = false;
            while snapshot.wait_for(|s| s.modem.connected).await.is_ok() {
                match sync().await {
                    Ok((secs, _)) => {
                        synced = true;
                        tracing::info!(secs, "SNTP 校时成功");
                    }
                    Err(e) => tracing::warn!("SNTP 校时失败，{e:#}"),
                }
                let delay = if synced {
                    6 * 60 * 60
                } else {
                    backoff.next().unwrap_or(60)
                };
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
        };
        tokio::select! {
            biased;
            _ = self.stopped() => {}
            _ = run => {}
        }
    }
    async fn sample(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let start = Instant::now();
        let mut meter = net::Meter::default();
        let mut cpu = power::CpuMeter::default();
        let device = &*self.device;
        loop {
            tick.tick().await;
            let mut sys = power::system(
                device,
                if self.takeover() {
                    RunningMode::Custom
                } else {
                    RunningMode::Stock
                },
            );
            sys.cpu_usage_percent = cpu.sample(device);
            let mut thermal = power::thermal(device);
            let counters = net::Counters::read(&Linux);
            {
                let mut ledger = self.traffic.lock().await;
                ledger.sample(traffic::today(), counters);
                if let Err(e) = ledger.flush_if_due() {
                    tracing::warn!("保存流量历史失败，{e:#}");
                }
            }
            let traffic = counters.map(|c| meter.update(c, start.elapsed()));
            let mut charging = self.charging.lock().await;
            let battery = self
                .sample_power(&mut charging, sys.uptime_secs, &mut thermal)
                .await;
            self.snapshot.send_modify(|s| {
                sync_modem_settings(s, &self.config.borrow().modem);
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
    fn resolve_wifi(&self, mut wifi: WifiTelemetry) -> WifiTelemetry {
        self.hostnames.lock().unwrap().resolve(&mut wifi.clients);
        wifi
    }
    fn sample_stock_network(&self, d: &dyn Device) {
        let (ipv4, ipv6) = net::wan_addresses(d);
        let wifi = self.resolve_wifi(wifi::stock_status(d));
        self.snapshot.send_modify(|s| {
            s.modem.connected = ipv4.is_some() || ipv6.is_some();
            s.modem.ipv4 = ipv4;
            s.modem.ipv6 = ipv6;
            s.wifi = wifi;
        });
    }
    async fn supervise(self) {
        while !self.stopping() {
            if !self.takeover() {
                // 原厂网络无需等待 NAS 注册或取得本进程的 WDS 会话。
                let app = self.clone();
                if let Err(e) =
                    tokio::task::spawn_blocking(move || app.sample_stock_network(&Linux)).await
                {
                    tracing::warn!("原厂网络采样失败，{e}");
                }
            } else {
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
                        && rt.healthy(&self.config(), self.snapshot.borrow().wifi.enabled),
                );
                // 可选代理可能等待外部订阅或控制器。先公布核心服务的健康状态。
                if outcome.is_ok() && !self.stopping() {
                    if let Err(e) = rt.supervise_proxy(&self, &self.config()).await {
                        tracing::warn!("代理暂不可用，{e:#}");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    pub async fn cleanup(&self, action: Action) -> Result<()> {
        {
            let mut ledger = self.traffic.lock().await;
            ledger.sample(traffic::today(), net::Counters::read(&Linux));
            if let Err(e) = ledger.flush() {
                tracing::error!("退出时保存流量历史失败，{e:#}");
            }
        }
        let mut rt = self.state.lock().await;
        let power_result =
            if self.takeover() || self.charging.lock().await.active() || action != Action::Exit {
                power::reset(&*self.device)
            } else {
                Ok(())
            };
        if self.takeover() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rt.disconnect(self)).await;
            let wan_down = net::clear_wan(&Linux);
            rt.services.shutdown(&Linux);
            self.tuning.lock().await.restore(&Linux);
            if rt.hsr_active {
                net::set_high_speed_rail(&Linux, false);
            }
            Linux.remove("/tmp/mu5250/ipacm.pid");
            if rt.radio_changed {
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    Nas::connect().await?.reset_all().await
                })
                .await;
            }
            if wan_down {
                rt.firewall.clear(&Linux);
            } else {
                tracing::error!("WAN 未关闭，保留防火墙");
            }
        }
        power_result
    }
    pub async fn configure(&self, c: AppConfig) -> Result<()> {
        self.configure_inner(c, false).await
    }
    async fn configure_inner(&self, mut c: AppConfig, keep_forward: bool) -> Result<()> {
        let app = self.clone();
        tokio::spawn(async move {
            let mut rt = app.state.lock().await;
            ensure!(!app.stopping(), "守护进程正在退出");
            let current = app.config();
            if keep_forward {
                c.sms_forward = current.sms_forward;
            } else if c.sms_forward.key().is_none() {
                c.sms_forward.sendkey = current.sms_forward.sendkey;
            }
            // 表单不含密码。持锁后按 ID 取最新值，显式清空由 UpsertApnProfile 处理。
            for profile in &mut c.modem.apn_profiles {
                if profile.password.is_none() {
                    profile.password = current
                        .modem
                        .apn_profiles
                        .iter()
                        .find(|p| p.id == profile.id)
                        .and_then(|p| p.password.clone());
                }
            }
            // 普通配置表单来自脱敏快照，不能覆盖其后更新的订阅或导入时间。
            c.proxy.subscription_url = current.proxy.subscription_url;
            c.proxy.config_updated_at = current.proxy.config_updated_at;
            let ports = PortChange::between(&current.power, &c.power);
            rt.update(&app, c, false, ports).await
        })
        .await?
    }
    pub async fn subscribe_proxy(&self, url: &str) -> Result<()> {
        let app = self.clone();
        let url = url.trim().to_owned();
        tokio::spawn(async move {
            let mut rt = app.state.lock().await;
            let mut cfg = app.config().proxy;
            let url = if url.is_empty() {
                cfg.subscription_url
                    .as_ref()
                    .map(SecretString::expose)
                    .unwrap_or_default()
                    .trim()
            } else {
                &url
            };
            ensure!(!url.is_empty(), "请先填写订阅链接");
            ensure!(app.takeover() && !app.stopping(), "订阅更新需要接管模式");
            cfg.enabled = rt.services.running("proxy");
            app.apply_subscription(&cfg, url).await?;
            app.record_proxy_update(Some(url.into())).await
        })
        .await?
    }
    async fn apply_subscription(&self, cfg: &ProxyConfig, url: &str) -> Result<()> {
        #[cfg(test)]
        if let Some(source) = self.subscription_source {
            return proxy::import_config(&*self.device, cfg, source(url));
        }
        proxy::subscription(&*self.device, cfg, url).await
    }
    async fn record_proxy_update(&self, url: Option<SecretString>) -> Result<()> {
        let _charging = self.charging.lock().await;
        let mut next = self.config();
        next.proxy.subscription_url = url;
        next.proxy.config_updated_at =
            Some(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
        self.commit_settings(&next, Default::default()).await?;
        let status = stopped_proxy_telemetry(&*self.device, &next.proxy);
        self.snapshot.send_modify(|s| {
            if s.proxy.running {
                s.proxy.configured = true;
            } else {
                s.proxy = status;
            }
        });
        Ok(())
    }
    async fn clear_proxy_subscription(&self) -> Result<()> {
        let _state = self.state.lock().await;
        ensure!(!self.stopping(), "守护进程正在退出");
        let _charging = self.charging.lock().await;
        let mut next = self.config();
        next.proxy.subscription_url = None;
        self.commit_settings(&next, Default::default()).await
    }
    async fn import_proxy(&self, raw: axum::body::Bytes) -> Result<()> {
        let app = self.clone();
        tokio::spawn(async move {
            let mut rt = app.state.lock().await;
            ensure!(
                app.takeover() && !app.stopping(),
                "导入代理配置需要接管模式"
            );
            let cfg = app.config().proxy;
            let running = rt.services.running("proxy");
            let worker = app.clone();
            let config = cfg.clone();
            let old = tokio::task::spawn_blocking(move || -> Result<_> {
                let d = &*worker.device;
                let old = if running {
                    d.read(&proxy::config_path(&config)?)
                } else {
                    None
                };
                proxy::import_config(d, &config, &raw)?;
                Ok(old)
            })
            .await??;
            if running {
                proxy::reload_or_restore(&*app.device, &cfg, &app.controller, old).await?;
            }
            app.record_proxy_update(cfg.subscription_url).await
        })
        .await?
    }
    // IPC 收到完整命令即移交独立任务。断线只丢弃等待结果的 future。
    pub fn dispatch(
        &self,
        id: u64,
        req: IpcRequest,
    ) -> impl std::future::Future<Output = IpcResponse> + Send + 'static {
        let app = self.clone();
        let task = tokio::spawn(async move { app.execute(id, req).await });
        async move { task.await.unwrap_or_else(|e| error(ErrorCode::Device, e)) }
    }
    async fn execute(&self, id: u64, req: IpcRequest) -> IpcResponse {
        if let Err(e) = req.validate() {
            return error(ErrorCode::InvalidRequest, e);
        }
        match req {
            IpcRequest::GetSmsForward => {
                return IpcResponse::SmsForward {
                    status: self.forward_status(),
                }
            }
            IpcRequest::SetSmsForward {
                enabled,
                sendkey,
                clear_sendkey,
                tags,
                noip,
            } => {
                return self
                    .update_forward(sms_forward::Update {
                        enabled,
                        sendkey,
                        clear_sendkey: Some(clear_sendkey),
                        tags: Some(tags),
                        noip: Some(noip),
                    })
                    .await;
            }
            IpcRequest::TestSmsForward => return self.send_test().await,
            _ => {}
        }
        if matches!(req, IpcRequest::GetStatus) {
            return IpcResponse::Status {
                snapshot: Box::new(self.status()),
            };
        }
        if matches!(req, IpcRequest::GetTrafficHistory) {
            return IpcResponse::TrafficHistory {
                history: self.traffic.lock().await.snapshot(traffic::today()),
            };
        }
        if matches!(req, IpcRequest::GetDeviceIdentity) {
            return IpcResponse::DeviceIdentity {
                identity: modem::device_identity(&Linux).await,
            };
        }
        if matches!(req, IpcRequest::GetWifiCredentials) {
            let mut cfg = self.config().wifi;
            wifi::Factory::read(&*self.device, cfg.band).migrate(&mut cfg);
            return IpcResponse::WifiCredentials {
                ssid: cfg.ssid,
                passphrase: cfg.passphrase.map(|s| s.expose().to_owned()),
                band: cfg.band,
                channel: cfg.channel,
                bandwidth: cfg.bandwidth,
                enabled: cfg.enabled,
            };
        }
        if matches!(
            req,
            IpcRequest::Subscribe { .. } | IpcRequest::Unsubscribe | IpcRequest::RegisterScreen
        ) {
            return error(ErrorCode::InvalidRequest, "请通过 IPC 连接订阅");
        }
        if matches!(req, IpcRequest::ListProxyGroups) {
            if self.stopping() {
                return error(ErrorCode::Busy, "正在退出");
            }
            if !self.snapshot.borrow().proxy.running {
                return error(ErrorCode::Busy, "代理尚未运行，请先启动代理");
            }
            return match self.controller.proxies().await {
                Ok(raw) => IpcResponse::ProxyGroups {
                    groups: proxy::parse_groups(&raw),
                },
                Err(e) => error(
                    ErrorCode::Device,
                    format!("读取代理节点失败，请检查代理控制器：{e:#}"),
                ),
            };
        }
        if let IpcRequest::MeasureProxyGroupDelay { group } = req {
            if self.stopping() {
                return error(ErrorCode::Busy, "正在退出");
            }
            if !self.snapshot.borrow().proxy.running {
                return error(ErrorCode::Busy, "代理尚未运行，请先启动代理");
            }
            return match self
                .controller
                .group_delay(&group, "https://www.gstatic.com/generate_204", 5000)
                .await
            {
                Ok(raw) => {
                    let delays = raw
                        .as_object()
                        .map(|map| {
                            map.iter()
                                .filter_map(|(name, value)| {
                                    let ms = u32::try_from(value.as_u64()?).ok()?;
                                    (ms > 0).then(|| (name.clone(), ms))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    IpcResponse::ProxyGroupDelays { group, delays }
                }
                Err(e) => {
                    let message = match e.downcast_ref::<reqwest::Error>() {
                        Some(err)
                            if err.is_timeout()
                                || err.status() == Some(reqwest::StatusCode::GATEWAY_TIMEOUT) =>
                        {
                            "策略组测速超时，请检查节点或调整超时时间"
                        }
                        Some(err) if err.status() == Some(reqwest::StatusCode::BAD_REQUEST) => {
                            "策略组测速请求被拒绝，请检查策略组和测速地址"
                        }
                        _ => "策略组测速失败，请检查代理控制器和策略组名称",
                    };
                    error(ErrorCode::Device, message)
                }
            };
        }
        if !self.takeover()
            && matches!(
                req,
                IpcRequest::Redial
                    | IpcRequest::SetDataRoaming { .. }
                    | IpcRequest::SetHighSpeedRail { .. }
                    | IpcRequest::SetApn { .. }
                    | IpcRequest::UpsertApnProfile { .. }
                    | IpcRequest::DeleteApnProfile { .. }
                    | IpcRequest::SelectApnProfile { .. }
                    | IpcRequest::SetChargePolicy { .. }
                    | IpcRequest::SwapTypecPowerRole { .. }
                    | IpcRequest::SetPowerbankEnabled { .. }
                    | IpcRequest::SetUsbMode { .. }
                    | IpcRequest::SetBrightness { .. }
                    | IpcRequest::SetScreenPower { .. }
                    | IpcRequest::SetWifiEnabled { .. }
                    | IpcRequest::SetWifiConfig { .. }
                    | IpcRequest::BlockWifiClient { .. }
                    | IpcRequest::UnblockWifiClient { .. }
                    | IpcRequest::StartProxy { .. }
                    | IpcRequest::StopProxy
                    | IpcRequest::SetProxyMode { .. }
                    | IpcRequest::SelectProxyNode { .. }
            )
        {
            return error(ErrorCode::Unsupported, "monitor 模式不接管网络、电源与屏幕");
        }
        let mut rt = self.state.lock().await;
        if self.stopping() {
            return error(ErrorCode::Busy, "正在退出");
        }
        let list_profiles = matches!(req, IpcRequest::ListEsimProfiles { .. });
        rt.handle(self, id, req).await.unwrap_or_else(|e| {
            let code = if list_profiles {
                profile_error_code(&e)
            } else {
                ErrorCode::Device
            };
            error(code, format!("{e:#}"))
        })
    }
}
fn save_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("缺少状态目录")?;
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn error(code: ErrorCode, e: impl ToString) -> IpcResponse {
    IpcResponse::Error {
        code,
        message: e.to_string(),
    }
}

fn profile_error_code(e: &anyhow::Error) -> ErrorCode {
    if e.is::<NotEuicc>() {
        return ErrorCode::NotEuicc;
    }
    match e.downcast_ref::<QmiError>() {
        Some(QmiError::NotSupported | QmiError::InvalidCommand) => ErrorCode::Unsupported,
        Some(_) => ErrorCode::QmiError,
        None => ErrorCode::Device,
    }
}

fn sync_charge(d: &dyn Device, charging: &mut power::Charging, policy: ChargePolicy) -> Result<()> {
    let usb = power::Usb::read(d);
    charging.sync(
        d,
        policy,
        power::battery_with_usb(d, None, usb).level_percent,
        usb.external(),
        power::system(d, RunningMode::Custom).uptime_secs,
    )
}
impl Runtime {
    fn healthy(&mut self, c: &AppConfig, ap_enabled: bool) -> bool {
        self.started
            && self.services.running("dnsmasq")
            && (!c.wifi.enabled || (ap_enabled && self.services.running("hostapd")))
    }

    fn supervise_ipacm(&mut self, d: &dyn Device, ap_enabled: bool, now: Instant) {
        if self.services.running("ipacm") || !ap_enabled || !self.services.running("hostapd") {
            return;
        }
        if let Some(last) = self.last_ipacm_start {
            if now.duration_since(last) < Duration::from_secs(15) {
                return;
            }
            tracing::warn!("ipacm 未运行，尝试恢复硬件加速");
        }
        self.last_ipacm_start = Some(now);
        if let Err(e) = lan::ipacm(d, &mut self.services) {
            tracing::warn!("ipacm 启动失败，继续使用内核转发，{e:#}");
        }
    }
    fn screen(
        &self,
        app: &App,
        brightness_percent: Option<u8>,
        power_on: Option<bool>,
    ) -> Result<()> {
        let event = IpcEvent::ScreenControl {
            brightness_percent,
            power_on,
        };
        if app.screens.send(event.clone()).is_err() {
            if let Some(on) = power_on {
                power::brightness(
                    &Linux,
                    if on {
                        app.config().screen.brightness_percent
                    } else {
                        0
                    },
                )?;
            } else if let Some(level) = brightness_percent.filter(|_| !self.screen_off) {
                power::brightness(&Linux, level)?;
            }
        }
        app.emit(event);
        Ok(())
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
    async fn enforce_roaming(&mut self, app: &App, c: &ModemConfig) -> Result<bool> {
        if !app.roaming_blocked(c) {
            return Ok(false);
        }
        if self.link.is_some() {
            // 在等待基带释放双栈会话期间先停止 WAN 转发。
            net::clear_wan(&Linux);
        }
        if self.link.is_some() || app.snapshot.borrow().modem.connected {
            self.disconnect(app).await?;
        }
        self.last_dial = None;
        Ok(true)
    }
    async fn redial(&mut self, app: &App, c: &ModemConfig) -> Result<()> {
        // 首次拨号可能早于后台注册采样，切卡后也需要重新确认。
        if !c.roaming && app.snapshot.borrow().modem.roaming.is_none() {
            if let Ok(nas) = Nas::connect().await {
                if let Ok(Some(roaming)) = nas.is_roaming().await {
                    app.snapshot.send_modify(|s| {
                        s.modem.roaming.get_or_insert(roaming);
                    });
                }
            }
        }
        ensure!(
            !self.enforce_roaming(app, c).await?,
            "当前网络正在漫游，数据漫游已关闭"
        );
        if self.link.is_some() {
            self.disconnect(app).await?;
            net::clear_wan(&Linux);
        }
        self.last_dial = Some(Instant::now());
        let mut link = modem::Link::dial(c).await?;
        if app.roaming_blocked(c) {
            link.stop().await?;
            anyhow::bail!("拨号期间进入漫游网络，数据漫游已关闭");
        }
        if let Err(e) =
            net::wan(&Linux, &link.settings).and_then(|_| lan::ra(&Linux, &mut self.services))
        {
            let _ = link.stop().await;
            net::clear_wan(&Linux);
            return Err(e);
        }
        let proxy_cfg = if app.snapshot.borrow().proxy.running {
            app.config.borrow().proxy.clone()
        } else {
            ProxyConfig::default()
        };
        let _ = self.firewall.sync_wan_mtu(&*app.device, &proxy_cfg);
        app.snapshot.send_modify(|s| {
            s.modem.connected = true;
            s.modem.ipv4 = link.settings[0].ipv4;
            s.modem.ipv6 = link.settings[1].ipv6.map(|v| v.0);
        });
        self.link = Some(link);
        if self.hsr_active && app.snapshot.borrow().proxy.running {
            let _ = app.controller.close_connections(None).await;
        }
        Ok(())
    }
    fn sync_dns(&mut self, app: &App, lan: &LanConfig, proxy_dns: bool) -> Result<()> {
        if self
            .dns_config
            .as_ref()
            .is_some_and(|(prev, proxy)| prev == lan && *proxy == proxy_dns)
            && self.services.running("dnsmasq")
        {
            return Ok(());
        }
        lan::dns_with_proxy(&*app.device, &mut self.services, lan, proxy_dns)?;
        self.dns_config = Some((lan.clone(), proxy_dns));
        Ok(())
    }

    fn stop_proxy(&mut self, app: &App, lan: &LanConfig, proxy: &ProxyConfig) -> Result<()> {
        // 即使 nft 更新失败，也要尝试恢复 DNS，并让下次巡检重试失败的步骤。
        let firewall = self.firewall.apply(&*app.device, &ProxyConfig::default());
        let dns = self.sync_dns(app, lan, false);
        self.services.stop("proxy");
        let status = stopped_proxy_telemetry(&*app.device, proxy);
        app.snapshot.send_modify(|s| s.proxy = status);
        dns.and(firewall)
    }

    async fn proxy(&mut self, app: &App, cfg: &AppConfig, restart: bool) -> Result<()> {
        let c = &cfg.proxy;
        if restart || !c.enabled {
            self.stop_proxy(app, &cfg.lan, c)?;
        }
        if !c.enabled {
            return Ok(());
        }
        let d = &*app.device;
        proxy::ensure_routes(d, c).await?;
        let setup = async {
            if !self.services.running("proxy") {
                proxy::start(d, &mut self.services, c)?;
                app.controller.ready(c.mode).await?;
            } else {
                app.controller.set_mode(c.mode).await?;
            }
            app.controller.check_dns(c).await?;
            ensure!(self.services.running("proxy"), "代理进程已退出");
            self.firewall.apply(d, c)?;
            self.sync_dns(app, &cfg.lan, proxy::uses_proxy_dns(c))
        }
        .await;
        if let Err(e) = setup {
            self.stop_proxy(app, &cfg.lan, c)?;
            return Err(e);
        }
        app.snapshot.send_modify(|s| {
            s.proxy = ProxyTelemetry {
                running: true,
                configured: true,
                engine: Some(c.engine),
                mode: Some(c.mode),
                current_node: None,
            }
        });
        Ok(())
    }
    async fn tick_ports(&mut self, app: &App) {
        let failures = match self.port_startup {
            PortStartup::Pending => 0,
            PortStartup::Retry { after, failures } if tokio::time::Instant::now() >= after => {
                failures
            }
            _ => return,
        };
        self.port_startup = match app.start_ports().await {
            Ok(()) => PortStartup::Done,
            Err(e) if failures < 2 => {
                tracing::warn!("恢复 USB 与充电宝设置失败，2 秒后重试，{e:#}");
                PortStartup::Retry {
                    after: tokio::time::Instant::now() + Duration::from_secs(2),
                    failures: failures + 1,
                }
            }
            Err(e) => {
                tracing::warn!("恢复 USB 与充电宝设置连续失败 3 次，停止重试，{e:#}");
                PortStartup::Done
            }
        };
    }

    async fn tick(&mut self, app: &App) -> Result<()> {
        let c = app.config();
        if !self.started {
            Linux.mkdir("/tmp/mu5250")?;
            self.firewall.apply(&Linux, &ProxyConfig::default())?;
            net::bridge(&Linux, &c.lan)?;
        }
        self.tick_ports(app).await;
        if !self.started {
            app.tuning.lock().await.prepare(&Linux);
            let initial_active = c.modem.high_speed_rail == HighSpeedRailMode::On;
            if initial_active
                || c.modem.network_mode != NetworkMode::Auto
                || c.modem.bands != BandSelection::default()
            {
                let nas = app.radio_nas().await?;
                self.radio_changed = true;
                nas.set_mode(c.modem.effective_network_mode(initial_active))
                    .await?;
                nas.lock_bands(&c.modem.effective_bands(initial_active))
                    .await?;
            }
            net::set_high_speed_rail(&*app.device, initial_active);
            self.hsr_active = initial_active;
            self.started = true;
        }
        self.tick_hsr(app, &c.modem, Instant::now()).await;
        // 在可能阻塞的拨号前处理进程退出，避免重拨期间客户端仍拿到 Fake-IP。
        if app.snapshot.borrow().proxy.running && !self.services.running("proxy") {
            self.stop_proxy(app, &c.lan, &c.proxy)?;
        }
        let proxy_dns = app.snapshot.borrow().proxy.running && proxy::uses_proxy_dns(&c.proxy);
        self.sync_dns(app, &c.lan, proxy_dns)?;
        if c.wifi.enabled && !self.services.running("hostapd") {
            self.wifi = wifi::AccessPoint::default();
            if let Err(e) = wifi::start(&*app.device, &mut self.services, &c.wifi) {
                tracing::warn!("Wi-Fi 启动失败，{e:#}")
            }
        }
        self.sample_takeover_wifi(app, &c.wifi).await?;
        self.tick_link(app, &c.modem).await
    }
    async fn tick_hsr(&mut self, app: &App, c: &ModemConfig, now: Instant) {
        let next_active = {
            let modem = &app.snapshot.borrow().modem;
            self.hsr_auto.update(
                c.high_speed_rail,
                modem.hst_detected,
                modem.primary.is_some() || modem.connected,
                modem.primary.as_ref().and_then(|cell| cell.pci),
                now,
            )
        };
        if next_active != self.hsr_active {
            if let Err(e) = self.sync_hsr_active(app, c, c, next_active).await {
                tracing::warn!("高铁模式切换失败，等待重试，{e:#}");
            }
        }
    }

    async fn sync_hsr_active(
        &mut self,
        app: &App,
        old: &ModemConfig,
        next: &ModemConfig,
        new_active: bool,
    ) -> Result<()> {
        if old == next && self.hsr_active == new_active {
            return Ok(());
        }
        let old_mode = old.effective_network_mode(self.hsr_active);
        let new_mode = next.effective_network_mode(new_active);
        let bands = next.effective_bands(new_active);
        let change_bands = old.effective_bands(self.hsr_active) != bands;
        if old_mode != new_mode || change_bands {
            let nas = app.radio_nas().await?;
            if old_mode != new_mode {
                nas.set_mode(new_mode).await?;
                self.radio_changed = true;
            }
            if change_bands {
                if let Err(e) = nas.lock_bands(&bands).await {
                    if old_mode != new_mode {
                        if let Err(err) = nas.set_mode(old_mode).await {
                            tracing::warn!("恢复网络制式失败，{err:#}");
                        }
                    }
                    return Err(e);
                }
                self.radio_changed = true;
            }
        }
        if self.hsr_active != new_active {
            net::set_high_speed_rail(&*app.device, new_active);
            self.hsr_active = new_active;
        }
        app.snapshot.send_modify(|s| {
            s.modem.high_speed_rail = new_active;
            s.modem.high_speed_rail_mode = next.high_speed_rail;
        });
        Ok(())
    }

    async fn sample_takeover_wifi(&mut self, app: &App, cfg: &WifiConfig) -> Result<()> {
        let wifi = self.wifi.status(&*app.device, cfg);
        self.supervise_ipacm(&Linux, wifi.enabled, Instant::now());
        let worker = app.clone();
        let wifi = tokio::task::spawn_blocking(move || worker.resolve_wifi(wifi)).await?;
        app.snapshot.send_modify(|s| s.wifi = wifi);
        Ok(())
    }
    async fn tick_link(&mut self, app: &App, c: &ModemConfig) -> Result<()> {
        if self.enforce_roaming(app, c).await? {
            return Ok(());
        }
        if let Some(link) = &mut self.link {
            let mut lost = net::ssr(&Linux) || link.lost();
            if !lost
                && self
                    .last_probe
                    .is_none_or(|t| t.elapsed() >= link_probe_interval(self.hsr_active))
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
                .is_none_or(|t| t.elapsed() >= link_redial_backoff(self.hsr_active))
        {
            if let Err(e) = self.redial(app, c).await {
                tracing::warn!("重拨失败，{e:#}")
            }
        }
        Ok(())
    }
    async fn supervise_proxy(&mut self, app: &App, cfg: &AppConfig) -> Result<()> {
        let c = &cfg.proxy;
        if !c.enabled {
            let status = stopped_proxy_telemetry(&*app.device, c);
            app.snapshot.send_modify(|s| {
                if !s.proxy.running {
                    s.proxy = status;
                }
            });
            return Ok(());
        }
        if !self.services.running("proxy") {
            self.proxy(app, cfg, true).await?;
        }
        let health = async {
            let mut status = app.controller.status(c.engine).await?;
            status.configured = true;
            if status.mode != Some(c.mode) {
                app.controller.set_mode(c.mode).await?;
                status.mode = Some(c.mode);
            }
            app.controller.check_dns(c).await?;
            Ok(status)
        }
        .await;
        match health {
            Ok(status) => app.snapshot.send_modify(|s| s.proxy = status),
            Err(e) => {
                self.stop_proxy(app, &cfg.lan, c)?;
                return Err(e);
            }
        }
        Ok(())
    }
    async fn update(
        &mut self,
        app: &App,
        mut next: AppConfig,
        force_save: bool,
        ports: PortChange,
    ) -> Result<()> {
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
                    && old.modem.active_apn_id == next.modem.active_apn_id
                    && old.modem.apn_profiles == next.modem.apn_profiles
                    && old.modem.roaming == next.modem.roaming
                    && old.modem.high_speed_rail == next.modem.high_speed_rail),
            "monitor 模式不接管网络、电源与屏幕"
        );
        if old == next && !force_save && ports.is_empty() {
            return Ok(());
        }
        if next.wifi.enabled && radio_changed(&old.wifi, &next.wifi) {
            let f = wifi::Factory::read(&*app.device, next.wifi.band);
            wifi::hostapd(&next.wifi, f.country.as_deref().unwrap_or("CN"))?;
        }
        if old.lan != next.lan {
            lan::dnsmasq(&next.lan)?;
        }
        proxy::config_path(&next.proxy)?;
        // 自动档的生效态无法从磁盘配置推断，保存失败时要恢复原值和计时进度。
        let old_active = self.hsr_active;
        let new_active = match next.modem.high_speed_rail {
            HighSpeedRailMode::Off => false,
            // monitor 可保存屏幕设置，但不接管已保存的高铁配置。
            HighSpeedRailMode::On => app.takeover(),
            HighSpeedRailMode::Auto => {
                old.modem.high_speed_rail == HighSpeedRailMode::Auto && old_active
            }
        };
        let applied = self.apply(app, &old, &next, new_active).await;
        let mut charge = app.charging.lock().await;
        // 网络操作期间，采样任务可能已触发低电或过温关停。
        next.power.powerbank_enabled = ports
            .bank
            .unwrap_or(app.config.borrow().power.powerbank_enabled);
        let change_policy = applied.is_ok() && old.power.policy != next.power.policy;
        let result = async {
            applied?;
            if change_policy {
                sync_charge(&*app.device, &mut charge, next.power.policy)?;
            }
            app.commit_settings(&next, ports).await?;
            if old.modem.high_speed_rail != next.modem.high_speed_rail {
                self.hsr_auto = HsrAutoTracker::default();
            }
            // 手动切换成功后，取消尚未执行的启动恢复，包括重复指定同一模式。
            if !ports.is_empty() || old.power.usb_mode != next.power.usb_mode {
                self.port_startup = PortStartup::Done;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            if change_policy {
                let _ = sync_charge(&*app.device, &mut charge, old.power.policy);
            }
            drop(charge);
            if let Err(e) = self.apply(app, &next, &old, old_active).await {
                tracing::warn!("配置恢复失败，{e:#}")
            }
        }
        result
    }
    async fn apply(
        &mut self,
        app: &App,
        old: &AppConfig,
        next: &AppConfig,
        new_active: bool,
    ) -> Result<()> {
        self.sync_hsr_active(app, &old.modem, &next.modem, new_active)
            .await?;
        if app.takeover() && !self.enforce_roaming(app, &next.modem).await? {
            let apn_changed = modem::dial_options(&old.modem) != modem::dial_options(&next.modem);
            let roaming_enabled = !old.modem.roaming && next.modem.roaming;
            if apn_changed && self.link.is_some() {
                self.redial(app, &next.modem).await?;
            } else if self.link.is_none() && (apn_changed || roaming_enabled) {
                // 离线时也要保存设置，拨号失败由后续 tick 重试。
                if let Err(e) = self.redial(app, &next.modem).await {
                    tracing::warn!("蜂窝设置已更新，等待重拨，{e:#}");
                }
            }
        }
        if old.screen.brightness_percent != next.screen.brightness_percent {
            self.screen(app, Some(next.screen.brightness_percent), None)?;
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
            if old.proxy == next.proxy {
                let proxy_dns =
                    app.snapshot.borrow().proxy.running && proxy::uses_proxy_dns(&next.proxy);
                self.sync_dns(app, &next.lan, proxy_dns)?;
            }
        }
        if radio_changed(&old.wifi, &next.wifi) {
            wifi::start(&*app.device, &mut self.services, &next.wifi)?;
            self.wifi = wifi::AccessPoint::default();
        } else if old.wifi.blacklist != next.wifi.blacklist {
            let unique = |list: &[String]| {
                list.iter()
                    .map(|mac| mac.to_ascii_lowercase())
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let old_list = unique(&old.wifi.blacklist);
            let new_list = unique(&next.wifi.blacklist);
            for mac in new_list.difference(&old_list) {
                wifi::block_client(&*app.device, &next.wifi, mac)?;
            }
            for mac in old_list.difference(&new_list) {
                wifi::unblock_client(&*app.device, &next.wifi, mac)?;
            }
        }
        if old.proxy != next.proxy {
            self.proxy(
                app,
                next,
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
        let mut ports = PortChange::default();
        let save_modem = matches!(
            req,
            SetApn { .. }
                | UpsertApnProfile { .. }
                | DeleteApnProfile { .. }
                | SelectApnProfile { .. }
                | SetDataRoaming { .. }
                | SetHighSpeedRail { .. }
        );
        match req {
            Redial => self.redial(app, &c.modem).await?,
            SetDataRoaming { enabled } => c.modem.roaming = enabled,
            SetHighSpeedRail { mode } => c.modem.high_speed_rail = mode,
            SetApn { apn } => {
                c.modem.active_apn_id = None;
                c.modem.apn = apn.filter(|s| !s.is_empty());
            }
            UpsertApnProfile {
                mut profile,
                activate,
                preserve_password,
            } => {
                if activate {
                    c.modem.active_apn_id = Some(profile.id.clone());
                    c.modem.apn = None;
                }
                let profiles = &mut c.modem.apn_profiles;
                if let Some(old) = profiles.iter_mut().find(|p| p.id == profile.id) {
                    if preserve_password && profile.password.is_none() {
                        profile.password = old.password.take();
                    }
                    *old = profile;
                } else {
                    if profiles.len() >= ModemConfig::MAX_APN_PROFILES {
                        return Ok(error(ErrorCode::InvalidRequest, "最多保存 32 条 APN 配置"));
                    }
                    profiles.push(profile);
                }
            }
            DeleteApnProfile { id } => {
                let profiles = &mut c.modem.apn_profiles;
                let Some(index) = profiles.iter().position(|p| p.id == id) else {
                    return Ok(error(ErrorCode::InvalidRequest, "未找到该 APN 配置"));
                };
                profiles.remove(index);
                if c.modem.active_apn_id.as_ref() == Some(&id) {
                    c.modem.active_apn_id = None;
                }
            }
            SelectApnProfile { id } => {
                if id
                    .as_ref()
                    .is_some_and(|id| !c.modem.apn_profiles.iter().any(|p| p.id == *id))
                {
                    return Ok(error(ErrorCode::InvalidRequest, "未找到该 APN 配置"));
                }
                c.modem.active_apn_id = id;
                c.modem.apn = None;
            }
            SetNetworkMode { mode } => {
                if c.modem.high_speed_rail == HighSpeedRailMode::Off && c.modem.network_mode == mode
                {
                    app.radio_nas().await?.set_mode(mode).await?;
                    self.radio_changed = true
                }
                c.modem.high_speed_rail = HighSpeedRailMode::Off;
                c.modem.network_mode = mode
            }
            LockBands { bands } => {
                if c.modem.high_speed_rail == HighSpeedRailMode::Off && c.modem.bands == bands {
                    app.radio_nas().await?.lock_bands(&bands).await?;
                    self.radio_changed = true;
                }
                c.modem.high_speed_rail = HighSpeedRailMode::Off;
                c.modem.bands = bands;
            }
            UnlockBands => {
                if c.modem.high_speed_rail == HighSpeedRailMode::Off
                    && c.modem.bands == BandSelection::default()
                {
                    app.radio_nas().await?.unlock_bands().await?;
                    self.radio_changed = true
                }
                c.modem.high_speed_rail = HighSpeedRailMode::Off;
                c.modem.bands = BandSelection::default()
            }
            SetWifiEnabled { enabled } => c.wifi.enabled = enabled,
            SetWifiConfig { mut config } => {
                // 旧版配网客户端省略 blacklist，改 SSID 时保留现有访问控制。
                if config.blacklist.is_empty() {
                    config.blacklist = c.wifi.blacklist;
                }
                c.wifi = config;
            }
            BlockWifiClient { mac } => c.wifi.set_blocked(&mac, true)?,
            UnblockWifiClient { mac } => c.wifi.set_blocked(&mac, false)?,
            SetChargePolicy { policy } => {
                if policy == c.power.policy {
                    sync_charge(&*app.device, &mut *app.charging.lock().await, policy)?
                }
                c.power.policy = policy
            }
            SwapTypecPowerRole { to_source } => {
                app.swap_role(to_source).await?;
                return Ok(IpcResponse::Ok);
            }
            SetPowerbankEnabled { enabled } => {
                c.power.powerbank_enabled = enabled;
                ports.bank = Some(enabled);
            }
            SetUsbMode { mode } => {
                c.power.usb_mode = Some(mode);
                ports.usb = Some(mode);
            }
            SetBrightness { percent } => {
                if percent == c.screen.brightness_percent {
                    self.screen(app, Some(percent), None)?;
                }
                c.screen.brightness_percent = percent
            }
            SetScreenPower { on } => {
                self.screen(app, None, Some(on))?;
                self.screen_off = !on
            }
            StartProxy { engine } => {
                if c.proxy.enabled && c.proxy.engine == engine && !self.services.running("proxy") {
                    self.proxy(app, &c, true).await?;
                }
                c.proxy.enabled = true;
                c.proxy.engine = engine
            }
            StopProxy => c.proxy.enabled = false,
            SetProxyMode { mode } => c.proxy.mode = mode,
            SelectProxyNode { group, node } => {
                if !app.snapshot.borrow().proxy.running {
                    return Ok(error(ErrorCode::Busy, "代理尚未运行，请先启动代理"));
                }
                app.controller
                    .select_proxy(&group, &node)
                    .await
                    .context("切换节点失败，请检查策略组和节点名称")?;
                let _ = app.controller.close_group_connections(&group, &node).await;
                if let Ok(mut status) = app.controller.status(c.proxy.engine).await {
                    status.configured = true;
                    app.snapshot.send_modify(|s| s.proxy = status);
                }
                return Ok(IpcResponse::Ok);
            }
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
                app.snapshot.send_modify(|s| s.modem.roaming = None);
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
                        app.save_stock(c)?;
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
            GetStatus
            | GetSmsForward
            | SetSmsForward { .. }
            | TestSmsForward
            | GetTrafficHistory
            | GetDeviceIdentity
            | GetWifiCredentials
            | RegisterScreen
            | Subscribe { .. }
            | Unsubscribe
            | ListProxyGroups
            | MeasureProxyGroupDelay { .. } => unreachable!(),
            ListSms { .. }
            | MarkSmsRead { .. }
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
        self.update(app, c, save_modem, ports).await?;
        Ok(IpcResponse::Ok)
    }
}

fn radio_changed(old: &WifiConfig, next: &WifiConfig) -> bool {
    old.enabled != next.enabled
        || old.ssid != next.ssid
        || old.passphrase != next.passphrase
        || old.band != next.band
        || old.channel != next.channel
        || old.bandwidth != next.bandwidth
}

#[cfg(test)]
mod boot_tests {
    use super::*;

    #[test]
    fn hsr_auto_requires_both_dwell_time_and_movement_on_the_rail_network() {
        use HighSpeedRailMode::Auto;
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut tracker = HsrAutoTracker::default();
        // 路过高架时即使切换了两次小区，恢复普通驻网也会清空候选状态。
        for (s, pci) in [(0, 1), (15, 2), (30, 3)] {
            assert!(!tracker.update(Auto, true, true, Some(pci), at(s)));
        }
        assert!(!tracker.update(Auto, false, true, Some(4), at(31)));
        // 静止候车及 PCI 缺报均不计为切换。
        for (s, pci) in [
            (40, None),
            (50, Some(5)),
            (80, None),
            (160, Some(5)),
            (161, Some(6)),
        ] {
            assert!(!tracker.update(Auto, true, true, pci, at(s)));
        }
        assert!(tracker.update(Auto, true, true, Some(7), at(162)));
    }

    #[test]
    fn hsr_auto_preserves_entry_progress_and_restarts_exit_hold_after_tunnels() {
        use HighSpeedRailMode::Auto;
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut tracker = HsrAutoTracker::default();
        assert!(!tracker.update(Auto, true, true, Some(1), at(0)));
        assert!(!tracker.update(Auto, true, true, Some(2), at(10)));
        assert!(!tracker.update(Auto, false, false, None, at(20)));
        assert!(!tracker.update(Auto, true, true, Some(3), at(59)));
        assert!(tracker.update(Auto, true, true, Some(3), at(60)));
        assert!(tracker.update(Auto, false, true, Some(4), at(61)));
        assert!(tracker.update(Auto, false, false, None, at(150)));
        assert!(tracker.update(Auto, false, false, None, at(330)));
        assert!(tracker.update(Auto, false, true, Some(5), at(331)));
        assert!(tracker.update(Auto, true, true, Some(6), at(550)));
        assert!(tracker.update(Auto, false, true, Some(7), at(551)));
        assert!(tracker.update(Auto, false, true, None, at(790)));
        assert!(!tracker.update(Auto, false, true, None, at(791)));
        assert!(!tracker.update(Auto, true, true, Some(8), at(792)));
    }

    #[test]
    fn hsr_manual_modes_immediately_override_and_reset_auto() {
        use HighSpeedRailMode::{Auto, Off, On};
        for mode in [Off, On] {
            let start = Instant::now();
            let mut tracker = HsrAutoTracker::default();
            for (s, pci) in [(0, 1), (30, 2), (60, 3)] {
                assert_eq!(
                    tracker.update(Auto, true, true, Some(pci), start + Duration::from_secs(s)),
                    s == 60
                );
            }
            let now = start + Duration::from_secs(61);
            assert_eq!(tracker.update(mode, false, false, None, now), mode == On);
            assert!(!tracker.update(Auto, true, true, Some(4), now));
        }
    }

    #[test]
    fn high_speed_rail_shortens_link_probe_and_redial_intervals() {
        assert_eq!(link_probe_interval(false), Duration::from_secs(15));
        assert_eq!(link_redial_backoff(false), Duration::from_secs(10));
        assert_eq!(link_probe_interval(true), Duration::from_secs(5));
        assert_eq!(link_redial_backoff(true), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn clock_waits_for_wan_backs_off_then_runs_every_six_hours() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut attempts = 0;
        let task = tokio::spawn(app.clone().sync_clock(move || {
            attempts += 1;
            tx.send(attempts).unwrap();
            std::future::ready(if attempts <= 5 {
                Err(anyhow::anyhow!("离线"))
            } else {
                Ok((1_735_689_600, 0))
            })
        }));
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        app.snapshot.send_modify(|s| s.modem.connected = true);
        assert_eq!(rx.recv().await, Some(1));
        for (attempt, seconds) in (2..).zip([5, 15, 30, 60, 60, 6 * 3600]) {
            tokio::time::advance(Duration::from_secs(seconds - 1)).await;
            tokio::task::yield_now().await;
            assert!(rx.try_recv().is_err());
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert_eq!(rx.try_recv(), Ok(attempt));
        }
        app.snapshot.send_modify(|s| s.modem.connected = false);
        tokio::time::advance(Duration::from_secs(6 * 3600)).await;
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        app.snapshot.send_modify(|s| s.modem.connected = true);
        assert_eq!(rx.recv().await, Some(8));
        app.request_exit(Action::Exit);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_an_in_flight_time_query() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        app.snapshot.send_modify(|s| s.modem.connected = true);
        let task = tokio::spawn(app.clone().sync_clock(std::future::pending));
        tokio::task::yield_now().await;
        app.request_exit(Action::Exit);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn roaming_stops_traffic_and_prevents_automatic_and_manual_dial() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let mut c = app.config().modem;
        for roaming in [None, Some(false), Some(true)] {
            app.snapshot.send_modify(|s| s.modem.roaming = roaming);
            assert_eq!(app.roaming_blocked(&c), roaming == Some(true));
        }
        app.snapshot.send_modify(|s| {
            s.modem.connected = true;
            s.modem.ipv6 = Some(std::net::Ipv6Addr::LOCALHOST);
        });
        let mut rt = app.state.lock().await;
        rt.tick_link(&app, &c).await.unwrap();
        assert!(!app.status().modem.connected);
        assert!(app.status().modem.ipv6.is_none());
        assert!(rt.last_dial.is_none());
        assert!(rt.redial(&app, &c).await.is_err());
        assert!(rt.last_dial.is_none());
        c.roaming = true;
        assert!(!app.roaming_blocked(&c));
    }

    #[test]
    fn profile_errors_preserve_the_isdr_diagnosis() {
        let e = anyhow::Error::new(QmiError::Other(0x0050));
        assert_eq!(profile_error_code(&e), ErrorCode::QmiError);
        assert_eq!(
            profile_error_code(&e.context(NotEuicc)),
            ErrorCode::NotEuicc
        );
        assert_eq!(
            profile_error_code(&anyhow::Error::new(QmiError::NotSupported)),
            ErrorCode::Unsupported
        );
        assert_eq!(
            profile_error_code(&anyhow::anyhow!("I/O")),
            ErrorCode::Device
        );
    }

    #[test]
    fn monitor_tracks_single_stack_transitions_without_overwriting_radio() {
        struct Stock(&'static str, &'static str);
        impl Device for Stock {
            fn read(&self, path: &str) -> Option<String> {
                Some(
                    match path {
                        "/sys/class/net/wlan2/operstate" => self.1,
                        "/sys/class/net/wlan0/operstate" => "down",
                        "/tmp/dhcp.leases" => "0 02:00:00:00:00:01 127.0.0.1 * *",
                        _ => return None,
                    }
                    .to_owned(),
                )
            }
            fn run(&self, cmd: &str, args: &[&str]) -> Result<String> {
                Ok(match (cmd, args) {
                    ("ip", ["addr", "show", "dev", "rmnet_data0"]) => self.0,
                    ("iw", ["dev", "wlan2", "info"]) => "type AP\nssid B31 5G",
                    ("iw", ["dev", "wlan2", "station", "dump"]) => "Station 02:00:00:00:00:01",
                    ("ip", ["-6", "neigh", "show", "dev", "br-lan"]) => {
                        "2408::2 lladdr 02:00:00:00:00:01 REACHABLE"
                    }
                    _ => panic!("unexpected command {cmd} {args:?}"),
                }
                .to_owned())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        *app.hostnames.lock().unwrap() = wifi::HostnameResolver::with_probe(|ip| {
            assert_eq!(ip, std::net::Ipv4Addr::LOCALHOST);
            Some("phone".into())
        });
        app.snapshot
            .send_modify(|s| s.modem.carrier = Some("中国联通".into()));
        app.sample_stock_network(&Stock("inet 10.1.2.3/30 scope global", "up"));
        let s = app.status();
        assert!(s.modem.connected && s.wifi.enabled);
        assert_eq!(s.modem.ipv4.unwrap().to_string(), "10.1.2.3");
        assert_eq!(s.wifi.ssid.as_deref(), Some("B31 5G"));
        assert_eq!(s.wifi.clients[0].hostname.as_deref(), Some("phone"));
        assert_eq!(s.wifi.clients[0].ipv6, ["2408::2"]);

        app.sample_stock_network(&Stock("inet6 2408::1/64 scope global", "down"));
        let s = app.status();
        assert!(s.modem.connected && s.modem.ipv4.is_none());
        assert_eq!(s.modem.ipv6.unwrap().to_string(), "2408::1");
        assert_eq!(s.wifi, Default::default());

        app.sample_stock_network(&Stock("inet6 fe80::1/64 scope link", "down"));
        let s = app.status();
        assert!(!s.modem.connected && s.modem.ipv4.is_none() && s.modem.ipv6.is_none());
        assert_eq!(s.modem.carrier.as_deref(), Some("中国联通"));
    }

    #[tokio::test]
    async fn takeover_resolves_missing_names_off_the_async_thread_and_reuses_them() {
        struct Hotspot;
        impl Device for Hotspot {
            fn read(&self, path: &str) -> Option<String> {
                (path == "/tmp/mu5250/dnsmasq.leases")
                    .then(|| "0 02:00:00:00:00:01 127.0.0.1 * *".into())
            }
            fn run(&self, cmd: &str, args: &[&str]) -> Result<String> {
                Ok(match (cmd, args.last()) {
                    ("hostapd_cli", Some(&"status")) => "state=ENABLED",
                    ("hostapd_cli", Some(&"all_sta")) => "02:00:00:00:00:01",
                    _ => "",
                }
                .into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let app = App::new_with_device(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
            Box::new(Hotspot),
        )
        .unwrap();
        let async_thread = std::thread::current().id();
        let mut name = Some("laptop".to_owned());
        *app.hostnames.lock().unwrap() = wifi::HostnameResolver::with_probe(move |ip| {
            assert_ne!(std::thread::current().id(), async_thread);
            assert_eq!(ip, std::net::Ipv4Addr::LOCALHOST);
            name.take()
        });
        let mut rt = Runtime::default();
        for _ in 0..2 {
            rt.sample_takeover_wifi(&app, &app.config().wifi)
                .await
                .unwrap();
            assert_eq!(
                app.status().wifi.clients[0].hostname.as_deref(),
                Some("laptop")
            );
        }
    }

    #[tokio::test]
    async fn saving_screen_settings_preserves_promoted_boot_mode_and_leaves_radio_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut disk = AppConfig::default();
        disk.modem.high_speed_rail = HighSpeedRailMode::On;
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
        assert_eq!(saved.modem.high_speed_rail, HighSpeedRailMode::On);
        let rt = app.state.lock().await;
        assert!(!rt.hsr_active && !rt.radio_changed);
    }

    #[test]
    fn stock_preserves_new_boot_limits_and_shutdown_tracks_usb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let app = App::new(Mode::Monitor, path.clone(), AppConfig::default()).unwrap();
        let mut config = app.config();
        config.boot.mode = BootMode::Custom;
        config.boot.watchdog_secs = 120;
        config.boot.strike_limit = 7;
        config.save(&path).unwrap();
        app.save_stock(app.config()).unwrap();
        config.boot.mode = BootMode::Stock;
        assert_eq!(AppConfig::load(&path).unwrap().boot, config.boot);
        app.prepare_shutdown(true).unwrap();
        let marker = dir.path().join("state/poweroff_charger_once");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "1\n");
        app.prepare_shutdown(false).unwrap();
        assert!(!marker.exists());
    }

    struct TestDevice {
        shim: bool,
    }
    impl Device for TestDevice {
        fn read(&self, path: &str) -> Option<String> {
            match path {
                "/proc/self/mountinfo" => Some(
                    "76 1 0:9 /src /etc/data/ipa/IPACM_cfg.xml rw - tmpfs tmpfs rw\n\
                     77 1 0:9 /src /data/data_ipa/log_file.txt rw - tmpfs tmpfs rw"
                        .into(),
                ),
                "/data/mu5250_spring/lib/libmu5250_ipacm_shim.so" if self.shim => {
                    Some(String::new())
                }
                _ => None,
            }
        }
        fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn spawn(
            &self,
            _: &str,
            _: &[&str],
            _: &[(&str, &str)],
        ) -> Result<Box<dyn mu5250_sys::Process>> {
            struct Running;
            impl mu5250_sys::Process for Running {
                fn running(&mut self) -> bool {
                    true
                }
                fn stop(&mut self) {}
            }
            Ok(Box::new(Running))
        }
    }

    #[test]
    fn readiness_requires_dns_and_configured_ap_but_not_accelerators() {
        let d = TestDevice { shim: false };
        let mut c = AppConfig::default();
        c.proxy.enabled = true;
        let mut rt = Runtime::default();
        c.wifi.enabled = false;
        rt.services
            .start(&d, "dnsmasq", "dnsmasq", &[], &[])
            .unwrap();
        assert!(!rt.healthy(&c, false));
        rt.started = true;
        assert!(rt.healthy(&c, false));
        c.wifi.enabled = true;
        assert!(!rt.healthy(&c, true));
        rt.services
            .start(&d, "hostapd", "hostapd", &[], &[])
            .unwrap();
        assert!(!rt.healthy(&c, false));
        assert!(rt.healthy(&c, true));
        rt.services.stop("dnsmasq");
        assert!(!rt.healthy(&c, true));
    }

    #[test]
    fn ipacm_waits_for_ap_and_backs_off_after_failure_or_exit() {
        let d = TestDevice { shim: true };
        let start = Instant::now();
        let mut rt = Runtime {
            started: true,
            ..Runtime::default()
        };
        rt.services
            .start(&d, "dnsmasq", "dnsmasq", &[], &[])
            .unwrap();
        rt.supervise_ipacm(&d, true, start);
        rt.services
            .start(&d, "hostapd", "hostapd", &[], &[])
            .unwrap();
        rt.supervise_ipacm(&d, false, start);
        assert!(rt.last_ipacm_start.is_none());

        let c = AppConfig::default();
        rt.supervise_ipacm(&TestDevice { shim: false }, true, start);
        assert!(rt.healthy(&c, true));
        rt.supervise_ipacm(&d, true, start + Duration::from_secs(14));
        assert!(!rt.services.running("ipacm"));
        rt.supervise_ipacm(&d, true, start + Duration::from_secs(15));
        assert!(rt.services.running("ipacm"));
        rt.services.stop("ipacm");
        assert!(rt.healthy(&c, true));
        rt.supervise_ipacm(&d, true, start + Duration::from_secs(29));
        assert!(!rt.services.running("ipacm"));
        rt.supervise_ipacm(&d, true, start + Duration::from_secs(30));
        assert!(rt.services.running("ipacm"));
        rt.supervise_ipacm(&d, true, start + Duration::from_secs(50));
        assert_eq!(rt.last_ipacm_start, Some(start + Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn cancelled_waiters_finish_dispatch_and_configure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let app = App::new(Mode::Takeover, path.clone(), AppConfig::default()).unwrap();
        let mut screen = app.screens.subscribe();
        let guard = app.state.lock().await;
        drop(app.dispatch(1, IpcRequest::SetBrightness { percent: 42 }));
        drop(guard);
        let event = tokio::time::timeout(Duration::from_secs(2), screen.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            IpcEvent::ScreenControl {
                brightness_percent: Some(42),
                power_on: None
            }
        );
        let guard = app.state.lock().await;
        let mut c = app.config();
        c.screen.timeout_secs = 197;
        let mut changed = app.config.subscribe();
        let mut waiter = Box::pin(app.configure(c));
        tokio::select! {biased; _=&mut waiter=>panic!(), _=tokio::task::yield_now()=>{}}
        drop(waiter);
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), changed.changed())
            .await
            .unwrap()
            .unwrap();
        let saved = AppConfig::load(path).unwrap().screen;
        assert_eq!((saved.brightness_percent, saved.timeout_secs), (42, 197));
    }

    #[test]
    fn sync_modem_settings_exposes_apn_profile_summaries_without_secrets() {
        let modem = ModemConfig {
            apn_profiles: vec![
                ApnProfile {
                    id: "jp-roam".into(),
                    name: "日本漫游".into(),
                    apn: "jp.roam.net".into(),
                    username: Some("secret-user".into()),
                    password: Some("super-secret-pass".into()),
                    auth: ApnAuth::Chap,
                    ip_type: ApnIpType::Ipv4v6,
                },
                ApnProfile {
                    id: "corp".into(),
                    name: "公司专网".into(),
                    apn: "vpdn.corp".into(),
                    username: None,
                    password: None,
                    auth: ApnAuth::None,
                    ip_type: ApnIpType::Ipv4,
                },
            ],
            active_apn_id: Some("jp-roam".into()),
            ..Default::default()
        };
        let mut snapshot = TelemetrySnapshot::default();
        sync_modem_settings(&mut snapshot, &modem);
        assert_eq!(snapshot.modem.apn.as_deref(), Some("jp.roam.net"));
        assert_eq!(snapshot.modem.active_apn_id.as_deref(), Some("jp-roam"));
        assert_eq!(snapshot.modem.active_apn_name.as_deref(), Some("日本漫游"));
        assert_eq!(
            snapshot.modem.apn_profiles,
            vec![
                ApnProfileSummary {
                    id: "jp-roam".into(),
                    name: "日本漫游".into(),
                    apn: "jp.roam.net".into(),
                },
                ApnProfileSummary {
                    id: "corp".into(),
                    name: "公司专网".into(),
                    apn: "vpdn.corp".into(),
                },
            ]
        );
        let serialized = serde_json::to_string(&snapshot).unwrap();
        assert!(!serialized.contains("super-secret-pass"));
        assert!(!serialized.contains("secret-user"));
    }
}
