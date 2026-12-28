use super::*;
use mu5250_proto::telemetry::{BatteryTelemetry, ThermalTelemetry};

#[derive(Default, Clone, Copy)]
pub(super) struct PortChange {
    pub bank: Option<bool>,
    pub usb: Option<UsbMode>,
}

impl PortChange {
    pub fn between(old: &PowerConfig, next: &PowerConfig) -> Self {
        Self {
            bank: (old.powerbank_enabled != next.powerbank_enabled)
                .then_some(next.powerbank_enabled),
            usb: next.usb_mode.filter(|mode| Some(*mode) != old.usb_mode),
        }
    }

    pub fn is_empty(self) -> bool {
        self.bank.is_none() && self.usb.is_none()
    }

    fn apply(self, d: &dyn Device, battery: &BatteryTelemetry) -> Result<()> {
        if let Some(enabled) = self.bank {
            power::set_powerbank(d, enabled, battery.level_percent, battery.temperature_mc)?;
        }
        if let Some(mode) = self.usb {
            power::apply_usb_mode(d, mode)?;
        }
        Ok(())
    }
}

impl App {
    fn read_battery(&self, usb: power::Usb) -> BatteryTelemetry {
        let config = self.config.borrow();
        let mut battery = power::battery_with_usb(
            &*self.device,
            self.takeover().then_some(config.power.policy),
            usb,
        );
        battery.powerbank_enabled |= self.takeover() && config.power.powerbank_enabled;
        battery
    }

    fn refresh_battery(&self) {
        let battery = self.read_battery(power::Usb::read(&*self.device));
        self.snapshot.send_modify(|s| s.battery = battery);
    }

    pub(super) async fn swap_role(&self, to_source: bool) -> Result<()> {
        let _guard = self.charging.lock().await;
        let d = &*self.device;
        let b = power::battery(d, None);
        power::swap_typec_power_role(d, to_source, b.level_percent, b.temperature_mc)?;
        self.refresh_battery();
        Ok(())
    }

    pub(super) async fn start_ports(&self) -> Result<()> {
        let _guard = self.charging.lock().await;
        let c = self.config().power;
        let change = PortChange {
            bank: c.powerbank_enabled.then_some(true),
            usb: if c.powerbank_enabled {
                None
            } else {
                c.usb_mode
            },
        };
        if !change.is_empty() {
            let app = self.clone();
            tokio::task::spawn_blocking(move || {
                let d = &*app.device;
                change.apply(d, &power::battery(d, None))
            })
            .await??;
            self.refresh_battery();
        }
        Ok(())
    }

    fn save_settings(&self, mut next: AppConfig) -> Result<()> {
        let _boot_lock = self.lock_boot_state()?;
        if self.path.try_exists()? {
            next.boot = AppConfig::load(&self.path)
                .map_err(|_| anyhow::anyhow!("无法读取最新启动配置"))?
                .boot;
        }
        next.save(&self.path)?;
        self.config.send_replace(next);
        self.snapshot.send_modify(|s| {
            let config = self.config.borrow();
            sync_modem_settings(s, &config.modem);
            if self.takeover() {
                s.wifi.blacklist.clone_from(&config.wifi.blacklist);
            }
        });
        Ok(())
    }

    pub(super) async fn commit_settings(&self, next: &AppConfig, change: PortChange) -> Result<()> {
        let next = next.clone();
        if change.is_empty() {
            return self.save_settings(next);
        }
        let app = self.clone();
        // ConfigFS 断开和重新枚举会阻塞数百毫秒。
        tokio::task::spawn_blocking(move || {
            let d = &*app.device;
            let before = app.read_battery(power::Usb::read(d));
            if change.bank == Some(true) {
                power::check_reverse_power(before.level_percent, before.temperature_mc)?;
            }
            if matches!(change.usb, Some(mode) if mode != UsbMode::Charging) {
                ensure!(
                    !change.bank.unwrap_or(before.powerbank_enabled),
                    "请先关闭充电宝模式"
                );
            }
            let result = change
                .apply(d, &before)
                .and_then(|()| app.save_settings(next));
            if result.is_err() {
                let rollback = PortChange {
                    bank: change.bank.map(|_| before.powerbank_enabled),
                    usb: if before.powerbank_enabled {
                        None
                    } else {
                        before.usb_mode
                    },
                };
                if let Err(e) = rollback.apply(d, &power::battery(d, None)) {
                    tracing::warn!("恢复 USB 与充电宝设置失败，{e:#}");
                }
            }
            app.refresh_battery();
            result
        })
        .await?
    }

    pub(super) async fn sample_power(
        &self,
        charging: &mut power::Charging,
        uptime: u64,
        thermal: &mut ThermalTelemetry,
    ) -> BatteryTelemetry {
        let d = &*self.device;
        let usb = power::Usb::read(d);
        let mut battery = self.read_battery(usb);
        thermal.battery_mc = thermal.battery_mc.or(battery.temperature_mc);
        if !self.takeover() || self.stopping() {
            return battery;
        }
        if battery.powerbank_enabled {
            if let Err(reason) = power::check_reverse_power(
                battery.level_percent,
                battery.temperature_mc.max(thermal.battery_mc),
            ) {
                // 不等待网络、拨号或 eSIM 任务持有的 state 锁，先切断升压。
                match power::set_powerbank(d, false, None, None) {
                    Ok(()) => {
                        tracing::warn!("已关闭充电宝模式，{reason}");
                        battery.powerbank_enabled = false;
                        let mut next = self.config();
                        if next.power.powerbank_enabled {
                            next.power.powerbank_enabled = false;
                            if let Err(e) = self.save_settings(next) {
                                self.config
                                    .send_modify(|c| c.power.powerbank_enabled = false);
                                tracing::error!("保存充电宝关停状态失败，{e:#}");
                            }
                        }
                    }
                    Err(e) => tracing::error!("关闭充电宝失败，{e:#}"),
                }
            }
        }
        self.tuning.lock().await.sync(d, usb, thermal.cpu_mc);
        if let Err(e) = charging.sync(
            d,
            self.config.borrow().power.policy,
            battery.level_percent,
            usb.external(),
            uptime,
        ) {
            tracing::warn!("充电策略应用失败，{e:#}");
        }
        battery
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    const PCT: &str = "/sys/class/power_supply/battery/capacity";
    const TEMP: &str = "/sys/class/power_supply/battery/temp";
    const BANK: &str = "/sys/class/power_supply/powerbank_zte/online_mbb";
    const UDC: &str = "/sys/kernel/config/usb_gadget/g1/UDC";

    #[derive(Default, Clone)]
    pub struct Ports(Arc<Mutex<HashMap<String, String>>>);
    impl Device for Ports {
        fn read(&self, path: &str) -> Option<String> {
            self.0.lock().unwrap().get(path).cloned()
        }
        fn write(&self, path: &str, value: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(path.into(), value.trim().into());
            Ok(())
        }
        fn mkdir(&self, path: &str) -> Result<()> {
            self.write(path, "")
        }
        fn symlink(&self, target: &str, path: &str) -> Result<()> {
            self.write(path, target)
        }
        fn unlink(&self, path: &str) -> Result<()> {
            self.0.lock().unwrap().remove(path);
            Ok(())
        }
        fn list(&self, path: &str) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .keys()
                .filter_map(|k| k.strip_prefix(&format!("{path}/")).map(String::from))
                .collect()
        }
        fn run(&self, program: &str, _: &[&str]) -> Result<String> {
            assert_eq!(program, "ip");
            Ok(String::new())
        }
    }

    pub fn fixture(path: PathBuf, config: AppConfig) -> (App, Ports) {
        let d = Ports::default();
        for (p, v) in [
            (PCT, "70"),
            (TEMP, "307"),
            (BANK, "0"),
            (UDC, "a600000.dwc3"),
            ("/sys/class/net/usb0", ""),
            ("/sys/class/power_supply/usb/online", "1"),
            ("/sys/class/typec/port0/power_role", "source [sink]"),
        ] {
            d.set(p, v).unwrap();
        }
        (
            App::new_with_device(Mode::Takeover, path, config, Box::new(d.clone())).unwrap(),
            d,
        )
    }

    #[tokio::test]
    async fn startup_leaves_default_alone_restores_usb_or_prioritizes_powerbank() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        for (enabled, mode, expected) in [
            (false, None, None),
            (false, Some(UsbMode::Debug), Some(UsbMode::Debug)),
            (true, Some(UsbMode::Auto), Some(UsbMode::Charging)),
        ] {
            cfg.power.powerbank_enabled = enabled;
            cfg.power.usb_mode = mode;
            let (app, d) = fixture(dir.path().join("config.toml"), cfg.clone());
            app.start_ports().await.unwrap();
            assert_eq!(d.number(BANK), Some(enabled as i64));
            assert_eq!(power::detect_usb_mode(&d).1, expected);
            assert_eq!(app.status().battery.powerbank_enabled, enabled);
        }
    }

    async fn failed_debug_startup(dir: &tempfile::TempDir) -> (App, Ports) {
        let mut cfg = AppConfig::default();
        cfg.power.usb_mode = Some(UsbMode::Debug);
        let (app, d) = fixture(dir.path().join("config.toml"), cfg);
        // 控制器尚未注册，首次恢复只能解绑。
        d.set("/sys/class/udc", "").unwrap();
        app.state.lock().await.tick_ports(&app).await;
        assert_eq!(power::detect_usb_mode(&d).1, Some(UsbMode::Charging));
        (app, d)
    }

    #[tokio::test(start_paused = true)]
    async fn port_startup_retries_after_two_seconds_and_stops_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let (app, d) = failed_debug_startup(&dir).await;
        let mut rt = app.state.lock().await;
        d.set("/sys/class/udc/test.dwc3", "").unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        rt.tick_ports(&app).await;
        assert_eq!(power::detect_usb_mode(&d).1, Some(UsbMode::Charging));
        tokio::time::advance(Duration::from_secs(1)).await;
        rt.tick_ports(&app).await;
        assert_eq!(power::detect_usb_mode(&d).1, Some(UsbMode::Debug));
        assert_eq!(app.status().battery.usb_mode, Some(UsbMode::Debug));
        assert!(matches!(rt.port_startup, PortStartup::Done));
    }

    #[tokio::test(start_paused = true)]
    async fn port_startup_stops_after_two_failed_retries() {
        let dir = tempfile::tempdir().unwrap();
        let (app, d) = failed_debug_startup(&dir).await;
        let mut rt = app.state.lock().await;
        for expected in [1, 2] {
            assert!(
                matches!(rt.port_startup, PortStartup::Retry { failures, .. } if failures == expected)
            );
            tokio::time::advance(Duration::from_secs(2)).await;
            rt.tick_ports(&app).await;
        }
        d.set("/sys/class/udc/test.dwc3", "").unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        rt.tick_ports(&app).await;
        assert_eq!(power::detect_usb_mode(&d).1, Some(UsbMode::Charging));
        assert!(matches!(rt.port_startup, PortStartup::Done));
    }

    #[tokio::test(start_paused = true)]
    async fn manual_port_changes_cancel_pending_startup_retry() {
        for request in [
            IpcRequest::SetUsbMode {
                mode: UsbMode::Rndis,
            },
            IpcRequest::SetPowerbankEnabled { enabled: true },
            IpcRequest::SetPowerbankEnabled { enabled: false },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (app, d) = failed_debug_startup(&dir).await;
            d.set("/sys/class/udc/test.dwc3", "").unwrap();
            assert_eq!(app.dispatch(1, request).await, IpcResponse::Ok);
            let mode = power::detect_usb_mode(&d);
            let bank = d.number(BANK);
            tokio::time::advance(Duration::from_secs(2)).await;
            let mut rt = app.state.lock().await;
            assert!(matches!(rt.port_startup, PortStartup::Done));
            rt.tick_ports(&app).await;
            assert_eq!(power::detect_usb_mode(&d), mode);
            assert_eq!(d.number(BANK), bank);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sample_shuts_off_and_persists_while_network_lock_is_held() {
        for (path, value) in [(PCT, "15"), (TEMP, "530")] {
            let dir = tempfile::tempdir().unwrap();
            let (app, d) = fixture(dir.path().join("config.toml"), AppConfig::default());
            assert_eq!(
                app.dispatch(1, IpcRequest::SetPowerbankEnabled { enabled: true })
                    .await,
                IpcResponse::Ok
            );
            assert!(AppConfig::load(&app.path).unwrap().power.powerbank_enabled);
            assert!(app.status().battery.powerbank_enabled);
            let _busy = app.state.lock().await;
            d.set("/proc/stat", "cpu  1 0 0 0").unwrap();
            let mut changed = app.snapshot.subscribe();
            let sampling = tokio::spawn(app.clone().sample());
            changed.changed().await.unwrap();
            assert_eq!(d.number(BANK), Some(1));
            d.set(path, value).unwrap();
            d.set("/proc/stat", "cpu  2 0 0 3").unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::time::timeout(Duration::from_secs(1), changed.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(d.number(BANK), Some(0));
            assert_eq!(app.status().system.cpu_usage_percent, Some(25));
            assert!(!app.status().battery.powerbank_enabled);
            assert!(!app.config().power.powerbank_enabled);
            assert!(!AppConfig::load(&app.path).unwrap().power.powerbank_enabled);
            sampling.abort();
        }
    }

    #[tokio::test]
    async fn failed_persistence_restores_the_previous_usb_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (app, d) = fixture(dir.path().join("config.toml"), AppConfig::default());
        assert_eq!(
            app.dispatch(
                1,
                IpcRequest::SetUsbMode {
                    mode: UsbMode::Auto
                }
            )
            .await,
            IpcResponse::Ok
        );
        std::fs::write(&app.path, "[invalid").unwrap();
        assert!(matches!(
            app.dispatch(2, IpcRequest::SetPowerbankEnabled { enabled: true })
                .await,
            IpcResponse::Error { .. }
        ));
        assert_eq!(d.number(BANK), Some(0));
        assert_eq!(app.status().battery.usb_mode, Some(UsbMode::Auto));
        assert!(!app.config().power.powerbank_enabled);
    }
}
