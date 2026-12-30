//! B31 电池策略、温区及运行时调优。策略定时按系统运行时间计算，含休眠。
use crate::{Device, Linux, BACKLIGHT};
use anyhow::{ensure, Result};
use mu5250_proto::{
    config::ChargePolicy,
    telemetry::{BatteryTelemetry, RunningMode, SystemTelemetry, ThermalTelemetry, TypecPowerRole},
};
mod usb;
pub use usb::{
    apply_usb_mode, check_reverse_power, detect_usb_mode, set_powerbank, swap_typec_power_role,
};

const LIMIT: &str = "/sys/class/power_supply/battery/charge_control_limit";
const CHG: &str = "/sys/class/qcom-battery/restrict_chg";
const CUR: &str = "/sys/class/qcom-battery/restrict_cur";
const BATTERY_CURRENT: &str = "/sys/class/power_supply/battery/current_now";
const UI: &str = "/sys/class/power/zte_power/battery_zte/ui_chg_policy_mode";
const CUSTOMER: &str = "/sys/class/power/zte_power/battery_zte/customer_mode";
const UDC: &str = "/sys/kernel/config/usb_gadget/g1/UDC";

#[derive(Default, Clone, Copy, Debug)]
pub struct Usb {
    pub role: TypecPowerRole,
    pub powerbank_enabled: bool,
    pub online: bool,
    pub otg: bool,
    pub voltage_mv: Option<i64>,
    pub current_ma: Option<i64>,
}
impl Usb {
    pub fn read(d: &dyn Device) -> Self {
        let voltage_mv = d
            .number("/sys/class/power_supply/usb/voltage_now")
            .map(|v| v / 1000);
        let current_ma = d
            .number("/sys/class/power_supply/usb/current_now")
            .map(|v| (v / 1000).abs());
        let active = |p: &str| d.number(p).is_some_and(|v| v > 0);
        let online = voltage_mv >= Some(4000)
            || active("/sys/class/power_supply/usb/online")
            || active("/sys/class/power/zte_power/event_charger_connected")
            || active("/sys/class/power/zte_power/charger_zte/present_mbb");
        let role = usb::role(d, online);
        let powerbank_enabled = usb::powerbank_online(d);
        let otg = powerbank_enabled
            || active("/sys/class/power/zte_power/event_otg_power_bank_status")
            || active("/sys/class/power/zte_power/event_power_bank_status")
            || role == TypecPowerRole::Source
            || d.read("/sys/class/power_supply/usb/uevent")
                .is_some_and(|s| s.contains("USB_OTG_MBB=1"));
        Self {
            role,
            powerbank_enabled,
            online,
            otg,
            voltage_mv,
            current_ma,
        }
    }
    pub fn external(self) -> bool {
        self.online && !self.otg
    }
}

pub fn battery(d: &dyn Device, policy: Option<ChargePolicy>) -> BatteryTelemetry {
    battery_with_usb(d, policy, Usb::read(d))
}
pub fn battery_with_usb(
    d: &dyn Device,
    policy: Option<ChargePolicy>,
    usb: Usb,
) -> BatteryTelemetry {
    let (usb_attached, usb_mode) = usb::detect(d, usb.online);
    let num = |key: &str| d.number(&format!("/sys/class/power_supply/battery/{key}"));
    let voltage_mv = num("voltage_now").and_then(|v| u32::try_from(v / 1000).ok());
    let current_ma = num("current_now").and_then(|v| i32::try_from(v / 1000).ok());
    let soh = d
        .number("/sys/class/qcom-battery/soh")
        .filter(|s| (1..=100).contains(s))
        .or_else(|| {
            let total = num("charge_full_design")?;
            let now = num("charge_full")?;
            (total > 0 && now > 0).then(|| (now * 100 / total).clamp(1, 100))
        });
    BatteryTelemetry {
        cycle_count: num("cycle_count").and_then(|v| u32::try_from(v).ok()),
        typec_attached: usb.role != TypecPowerRole::None,
        typec_power_role: usb.role,
        powerbank_enabled: usb.powerbank_enabled,
        usb_attached,
        usb_mode,
        level_percent: num("capacity")
            .filter(|v| (0..=100).contains(v))
            .map(|n| n as u8),
        voltage_mv,
        current_ma,
        power_mw: voltage_mv
            .zip(current_ma)
            .map(|(v, i)| (v as i64 * i as i64 / 1000) as i32),
        temperature_mc: num("temp")
            .filter(|v| *v >= -400)
            .and_then(|v| i32::try_from(v).ok()?.checked_mul(100)),
        soh_percent: soh.map(|n| n as u8),
        policy: policy.or_else(|| {
            Some(if d.number(CHG)? == 1 && d.number(CUR) == Some(0) {
                ChargePolicy::Bypass
            } else if d.number(CUSTOMER) == Some(2) {
                ChargePolicy::Limited
            } else {
                ChargePolicy::Normal
            })
        }),
    }
}
pub fn thermal(d: &dyn Device) -> ThermalTelemetry {
    let mut t = ThermalTelemetry::default();
    for zone in d.list("/sys/class/thermal") {
        let Some(index) = zone
            .strip_prefix("thermal_zone")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let root = format!("/sys/class/thermal/{zone}");
        let Some(v) = d.number(&format!("{root}/temp")).filter(|&v| v >= -40000) else {
            continue;
        };
        let name = d
            .read(&format!("{root}/type"))
            .unwrap_or_default()
            .to_lowercase();
        let entry = if name.contains("cpuss") || (16..=19).contains(&index) {
            &mut t.cpu_mc
        } else if name.contains("mdmss") || name.contains("mdmq6") || matches!(index, 22 | 24..=26)
        {
            &mut t.modem_mc
        } else if name.contains("batt") {
            &mut t.battery_mc
        } else if name.contains("pmic") || name.starts_with("pm") {
            &mut t.pmic_mc
        } else {
            continue;
        };
        *entry = (*entry).max(Some(v as i32));
    }
    t
}
#[derive(Default)]
pub struct CpuMeter {
    last: Option<(u64, u64)>,
}
impl CpuMeter {
    pub fn sample(&mut self, d: &dyn Device) -> Option<u8> {
        let stat = d.read("/proc/stat")?;
        let line = stat.lines().find_map(|l| l.strip_prefix("cpu "))?;
        let mut fields = line.split_ascii_whitespace();
        // guest 和 guest_nice 已分别计入 user 和 nice。
        let mut times = [0u64; 8];
        for (index, counter) in times.iter_mut().enumerate() {
            match fields.next() {
                Some(v) => *counter = v.parse().ok()?,
                None if index < 4 => return None,
                None => break,
            }
        }
        let total = times.into_iter().try_fold(0u64, u64::checked_add)?;
        let idle = times[3] + times[4];
        let (old_total, old_idle) = self.last.replace((total, idle))?;
        let elapsed = total.checked_sub(old_total)?;
        let busy = elapsed.checked_sub(idle.checked_sub(old_idle)?)?;
        (elapsed != 0)
            .then(|| ((busy as u128 * 100 + (elapsed / 2) as u128) / elapsed as u128) as u8)
    }
}

pub fn system(d: &dyn Device, boot_mode: RunningMode) -> SystemTelemetry {
    let mem = d.read("/proc/meminfo").unwrap_or_default();
    let kb = |name: &str| {
        mem.lines().find_map(|l| {
            l.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    };
    let uptime_secs = d
        .read("/proc/uptime")
        .and_then(|s| s.split(['.', ' ']).next()?.parse().ok())
        .unwrap_or_default();
    let load_avg_x1000 = d.read("/proc/loadavg").and_then(|s| {
        let mut f = s.split_whitespace();
        let mut load = || Some((f.next()?.parse::<f64>().ok()? * 1000.).round() as u32);
        Some([load()?, load()?, load()?])
    });
    let data = d
        .filesystem_blocks("/data")
        .and_then(|(blocks, free, size)| {
            if size == 0 {
                return None;
            }
            Some((
                blocks.checked_mul(size)?,
                blocks.checked_sub(free)?.checked_mul(size)?,
            ))
        });
    SystemTelemetry {
        cpu_usage_percent: None,
        cpu_freq_khz: d
            .number("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq")
            .and_then(|v| v.try_into().ok()),
        cpu_governor: d
            .read("/sys/devices/system/cpu/cpufreq/policy0/scaling_governor")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        data_total_bytes: data.map(|v| v.0),
        data_used_bytes: data.map(|v| v.1),
        boot_mode,
        memory_total_bytes: kb("MemTotal:"),
        memory_available_bytes: kb("MemAvailable:"),
        uptime_secs,
        load_avg_x1000,
    }
}

#[derive(Default)]
pub struct Charging {
    last: Option<(ChargePolicy, bool, u64)>,
    plugged_at: Option<u64>,
    last_checked: u64,
    leak_strikes: u8,
}
impl Charging {
    pub fn sync(
        &mut self,
        d: &dyn Device,
        policy: ChargePolicy,
        pct: Option<u8>,
        external: bool,
        now: u64,
    ) -> Result<()> {
        use ChargePolicy::*;
        let policy = if policy == Bypass && external && pct.is_some_and(|p| p <= 15) {
            Normal
        } else {
            policy
        };
        if !external {
            self.plugged_at = None;
        }
        let plugged = external && self.plugged_at.is_none();
        let chg = d.number(CHG);
        let cur = d.number(CUR);
        let ui = d.number(UI).unwrap_or_default();
        let customer = d.number(CUSTOMER);
        let limit = d.number(LIMIT).unwrap_or_default();
        // 79% 仅延续本策略已经进入的旁路，避免从强制旁路切回时误停充。
        let cutoff = match policy {
            Bypass => true,
            Normal => false,
            Limited => {
                external
                    && (pct >= Some(80)
                        || pct == Some(79)
                            && chg == Some(1)
                            && matches!(self.last, Some((Limited, true, _))))
            }
        };
        // ADSP 可能在协商后恢复充电，sysfs 仍显示停充。
        let current_ma = if cutoff && external {
            d.number(BATTERY_CURRENT).map(|v| v / 1000)
        } else {
            None
        };
        let leaking = current_ma.is_some_and(|ma| ma > 80);
        self.leak_strikes = if leaking {
            self.leak_strikes.saturating_add(1)
        } else {
            0
        };
        let off = chg == Some(1) && cur == Some(0);
        let drift = limit != 0
            || ui != 0
            || if cutoff {
                !off
            } else if policy == Limited {
                chg != Some(0) || cur != Some(1000000)
            } else {
                chg != Some(0) || cur.is_some_and(|n| n <= 0)
            }
            || customer.is_some_and(|v| v != 1);
        if let Some((old, was_cutoff, time)) = self.last {
            let elapsed = now.saturating_sub(time);
            let renew = external && elapsed >= 21600;
            // 稳态也推进观察窗口，续期和看门狗冷却仍从上次成功写入算起。
            let reassert = cutoff
                && (drift || leaking)
                && self.plugged_at.is_some_and(|start| {
                    [1, 2, 5].into_iter().any(|delay| {
                        let due = start.saturating_add(delay);
                        self.last_checked < due && due <= now
                    })
                });
            let leak = self.leak_strikes >= 3 && elapsed >= 5;
            if policy == old
                && cutoff == was_cutoff
                && now >= time
                && !plugged
                && !renew
                && !reassert
                && !leak
                && (!drift || elapsed < 5)
            {
                self.last_checked = now;
                return Ok(());
            }
            if leak {
                tracing::warn!(current_ma, "旁路期间检测到持续充电，重新施加 0 mA 限制");
            }
        }
        if limit != 0 {
            d.set(LIMIT, "0")?
        }
        if !cutoff {
            if chg != Some(0) {
                d.set(CHG, "0")?
            }
            if cur.unwrap_or_default() <= 0 || policy == Limited && cur != Some(1000000) {
                d.set(CUR, "1000000")?
            }
        }
        if d.exists(UI) && (!cutoff || ui != 0) {
            d.set(UI, "5")?;
            d.set(UI, "0")?;
        }
        if d.exists(CUSTOMER) {
            for step in ["2 960", "1 1", "2 35000"] {
                d.set(CUSTOMER, step)?
            }
        }
        // 保持 USB buck 供电后，用 0 → 1 边沿让驱动重新向 PMIC 投票。
        if cutoff {
            if chg == Some(1) {
                d.set(CHG, "0")?;
            }
            d.set(CUR, "0")?;
            d.set(CHG, "1")?;
        }
        ensure!(
            d.number(CHG) == Some(cutoff as i64)
                && d.number(CUR)
                    .is_some_and(|v| if cutoff { v == 0 } else { v > 0 })
                && d.number(LIMIT).unwrap_or_default() == 0
                && d.number(UI).unwrap_or_default() == 0,
            "充电限制回读失败"
        );
        self.last = Some((policy, cutoff, now));
        self.last_checked = now;
        if plugged {
            self.plugged_at = Some(now);
        }
        self.leak_strikes = 0;
        Ok(())
    }
    pub fn active(&self) -> bool {
        self.last.is_some()
    }
}
/// 即使中间一个节点写入失败，也要尝试剩下所有复位操作。
pub fn reset(d: &dyn Device) -> Result<()> {
    let mut result = usb::powerbank_path(d).map_or(Ok(()), |path| d.set(path, "0"));
    for (path, value) in [(CHG, "0"), (CUR, "1000000"), (LIMIT, "0"), (UI, "0")] {
        if let Err(e) = d.set(path, value) {
            result = Err(e)
        }
    }
    if d.exists(CUSTOMER) {
        for value in ["2 960", "1 1", "2 35000"] {
            if let Err(e) = d.set(CUSTOMER, value) {
                result = Err(e);
            }
        }
    }
    result
}
pub fn reset_charging_for_shutdown() -> Result<()> {
    reset(&Linux)
}

const DDR: &str = "/sys/devices/system/cpu/bus_dcvs/DDR";
const DDR_TYPE: &str = "/proc/device-tree/memory/ddr_device_type";
const THERMAL: &str = "/sys/class/thermal";
const ZRAM_DEV: &str = "/dev/zram0";
const ZRAM_DISKSIZE: &str = "/sys/block/zram0/disksize";
const ZRAM_COMP: &str = "/sys/block/zram0/comp_algorithm";
const VM_PAGE_CLUSTER: &str = "/proc/sys/vm/page-cluster";
const VM_SWAPPINESS: &str = "/proc/sys/vm/swappiness";

#[derive(Default)]
pub struct Tuning {
    applied: bool,
    saved: Vec<(String, String)>,
}
impl Tuning {
    fn change(&mut self, d: &dyn Device, path: &str, value: &str) {
        if let Some(orig) = d.read(path) {
            if !self.saved.iter().any(|(k, _)| k == path) {
                self.saved.push((path.into(), orig))
            }
            let _ = d.set(path, value);
        }
    }
    pub fn prepare(&mut self, d: &dyn Device) {
        let _ = d.set("/sys/power/wake_unlock", "dummy_vote_for_reboot");
        for line in d.read("/proc/interrupts").unwrap_or_default().lines() {
            let Some((id, info)) = line.split_once(':') else {
                continue;
            };
            let Ok(id) = id.trim().parse::<u32>() else {
                continue;
            };
            let mask = if info.contains("gic_msm_pci_msi") {
                "2"
            } else {
                match info.split_whitespace().last() {
                    Some("gsi" | "ipa") => "4",
                    Some("dwc3") => "8",
                    _ => continue,
                }
            };
            self.change(d, &format!("/proc/irq/{id}/smp_affinity"), mask);
        }
        self.prepare_ddr(d);
        self.prepare_thermal(d);
        self.prepare_zram(d);
    }

    fn prepare_ddr(&mut self, d: &dyn Device) {
        // 设备树通常用大端单元，也兼容类型字节位于开头的固件。
        let zones = match d.read(DDR_TYPE).as_deref().map(str::as_bytes) {
            Some([7, ..] | [.., 7]) => Some("762 1720 2086 2597 3879 5931 6515 7980 8136"),
            Some([8, ..] | [.., 8]) => Some("1720 2086 2929 3879 5931 6515 7980 12191"),
            _ => None,
        };
        let mut dirs = d.list(DDR);
        dirs.sort_unstable();
        dirs.dedup();
        for name in dirs.iter().filter(|s| s.ends_with("bwmon-ddr")) {
            let dir = format!("{DDR}/{name}");
            for (key, value) in [
                ("sample_ms", "4"),
                ("io_percent", "68"),
                ("hist_memory", "20"),
                ("down_thres", "80"),
                ("guard_band_mbps", "0"),
                ("up_scale", "250"),
                ("idle_mbps", "1600"),
                ("window_ms", "48"),
            ] {
                self.change(d, &format!("{dir}/{key}"), value);
            }
            if let Some(zones) = zones {
                self.change(d, &format!("{dir}/mbps_zones"), zones);
            }
        }
    }

    fn prepare_thermal(&mut self, d: &dyn Device) {
        let mut dirs = d.list(THERMAL);
        dirs.sort_unstable();
        dirs.dedup();
        for name in dirs.iter().filter(|s| s.starts_with("thermal_zone")) {
            let dir = format!("{THERMAL}/{name}");
            let kind = d.read(&format!("{dir}/type"));
            if !matches!(
                kind.as_deref().map(str::trim),
                Some("sys-therm-1" | "sys-therm-2" | "sys-therm-4")
            ) {
                continue;
            }
            // 仅提高壳温区前三档，保留原厂紧急阈值。
            for (idx, target) in [(0, 66000), (1, 70000), (2, 74000)] {
                let path = format!("{dir}/trip_point_{idx}_temp");
                if d.number(&path).is_some_and(|temp| temp < target) {
                    self.change(d, &path, &target.to_string());
                }
            }
        }
    }

    fn prepare_zram(&mut self, d: &dyn Device) {
        if !d.exists(ZRAM_DISKSIZE) {
            return;
        }
        self.change(d, VM_PAGE_CLUSTER, "0");
        self.change(d, VM_SWAPPINESS, "20");
        if d.read("/proc/swaps").unwrap_or_default().contains(ZRAM_DEV) {
            return;
        }
        if d.number(ZRAM_DISKSIZE).unwrap_or(0) == 0 {
            if d.read(ZRAM_COMP).is_some_and(|s| s.contains("lzo-rle")) {
                let _ = d.set(ZRAM_COMP, "lzo-rle");
            }
            if d.set(ZRAM_DISKSIZE, "268435456").is_err() {
                return;
            }
        }
        if d.run("mkswap", &[ZRAM_DEV]).is_ok() {
            let _ = d.run("swapon", &["-p", "100", ZRAM_DEV]);
        }
    }

    pub fn sync(&mut self, d: &dyn Device, _usb: Usb, _cpu: Option<i32>) {
        if self.applied {
            return;
        }
        self.applied = true;
        self.change(d, "/proc/sys/kernel/sched_util_clamp_min_rt_default", "0");
        for core in 0..4 {
            for state in 1..=2 {
                self.change(
                    d,
                    &format!("/sys/devices/system/cpu/cpu{core}/cpuidle/state{state}/disable"),
                    "0",
                );
            }
        }
        self.change(
            d,
            "/sys/devices/system/cpu/cpufreq/policy0/scaling_min_freq",
            "691200",
        );
    }
    pub fn restore(&mut self, d: &dyn Device) {
        for (p, v) in self.saved.drain(..).rev() {
            let _ = d.write(&p, &v);
        }
        self.applied = false;
    }
}
pub fn usb_bind(d: &dyn Device, enabled: bool) -> Result<()> {
    if !enabled {
        return d.set(UDC, "");
    }
    ensure!(!Usb::read(d).otg, "OTG 已开启");
    if d.read(UDC).is_some_and(|s| !s.trim().is_empty()) {
        return Ok(());
    }
    let controller = d
        .list("/sys/class/udc")
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("未找到 USB 控制器"))?;
    d.set(
        "/sys/kernel/config/usb_gadget/g1/max_speed",
        "super-speed-plus",
    )?;
    d.set("/sys/kernel/config/usb_gadget/g1/bcdUSB", "0x0210")?;
    d.set(UDC, &controller)
}
pub fn brightness(d: &dyn Device, percent: u8) -> Result<()> {
    ensure!(percent <= 100, "亮度超出范围");
    let max = d
        .number("/sys/class/leds/led:lcd/max_brightness")
        .unwrap_or(255);
    d.set(BACKLIGHT, &((max * percent as i64 + 50) / 100).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Fake;
    use ChargePolicy::*;
    const REASSERT: [&str; 6] = [
        "customer_mode=2 960",
        "customer_mode=1 1",
        "customer_mode=2 35000",
        "restrict_chg=0",
        "restrict_cur=0",
        "restrict_chg=1",
    ];

    fn initial() -> Fake {
        let d = Fake::default();
        for (k, v) in [
            (CHG, "0"),
            (CUR, "1000000"),
            (LIMIT, "1"),
            (UI, "1"),
            (CUSTOMER, "1"),
        ] {
            d.put(k, v)
        }
        d
    }
    #[test]
    fn bypass_renewal_and_normal_shutdown() {
        let d = initial();
        let mut c = Charging::default();
        d.put(BATTERY_CURRENT, "-3000");
        c.sync(&d, Bypass, Some(61), true, 10).unwrap();
        assert_eq!(
            d.take(),
            [
                "charge_control_limit=0",
                "ui_chg_policy_mode=5",
                "ui_chg_policy_mode=0",
                "customer_mode=2 960",
                "customer_mode=1 1",
                "customer_mode=2 35000",
                "restrict_cur=0",
                "restrict_chg=1"
            ]
        );
        d.put(CUSTOMER, "1");
        for t in [11, 12, 15, 21609] {
            c.sync(&d, Bypass, None, true, t).unwrap();
            assert!(d.take().is_empty(), "t={t}");
        }
        c.sync(&d, Bypass, None, true, 21610).unwrap();
        assert_eq!(d.take(), REASSERT);
        c.sync(&d, Normal, None, true, 21611).unwrap();
        assert_eq!(
            d.take(),
            [
                "restrict_chg=0",
                "restrict_cur=1000000",
                "ui_chg_policy_mode=5",
                "ui_chg_policy_mode=0",
                "customer_mode=2 960",
                "customer_mode=1 1",
                "customer_mode=2 35000"
            ]
        );
        reset(&d).unwrap();
        assert_eq!(
            d.take(),
            [
                "restrict_chg=0",
                "restrict_cur=1000000",
                "charge_control_limit=0",
                "ui_chg_policy_mode=0",
                "customer_mode=2 960",
                "customer_mode=1 1",
                "customer_mode=2 35000"
            ]
        );
    }
    #[test]
    fn low_battery_overrides_bypass_immediately() {
        let d = initial();
        let mut c = Charging::default();
        for (t, pct, off) in [(0, 16, 1), (1, 15, 0), (2, 1, 0), (3, 16, 1)] {
            c.sync(&d, Bypass, Some(pct), true, t).unwrap();
            assert_eq!(d.number(CHG), Some(off));
            assert_eq!(d.number(CUR) == Some(0), off == 1);
        }
    }
    #[test]
    fn limited_thresholds_override_debounce_and_renew_bypass() {
        let d = initial();
        let mut c = Charging::default();
        d.put(CUR, "500000");
        c.sync(&d, Limited, Some(50), true, 0).unwrap();
        assert_eq!(d.number(CHG), Some(0));
        assert_eq!(d.number(CUR), Some(1000000));
        assert_eq!(d.number(UI), Some(0));
        assert_eq!(d.take().last().unwrap(), "customer_mode=2 35000");
        c.sync(&d, Limited, Some(79), true, 1).unwrap();
        assert!(d.take().is_empty());
        let bypass = [
            "customer_mode=2 960",
            "customer_mode=1 1",
            "customer_mode=2 35000",
            "restrict_cur=0",
            "restrict_chg=1",
        ];
        c.sync(&d, Limited, Some(80), true, 2).unwrap();
        assert_eq!(d.take(), bypass);
        d.put(CUSTOMER, "1");
        d.put(CUR, "1000000");
        c.sync(&d, Limited, Some(79), true, 5).unwrap();
        assert_eq!(d.take(), REASSERT);
        d.put(CUSTOMER, "1");
        c.sync(&d, Limited, Some(79), true, 21604).unwrap();
        assert!(d.take().is_empty());
        c.sync(&d, Limited, Some(79), true, 21605).unwrap();
        assert_eq!(d.take(), REASSERT);
        c.sync(&d, Limited, Some(78), true, 21606).unwrap();
        assert_eq!(d.number(CHG), Some(0));
        assert_eq!(d.number(CUR), Some(1000000));
        assert_eq!(d.take().last().unwrap(), "customer_mode=2 35000");
    }
    #[test]
    fn limited_replug_reasserts_on_leaks_at_each_plug_window() {
        let d = initial();
        let mut c = Charging::default();
        c.sync(&d, Limited, Some(81), true, 0).unwrap();
        d.take();
        d.put(BATTERY_CURRENT, "1200000");
        c.sync(&d, Limited, Some(81), true, 2).unwrap();
        assert_eq!(d.take(), REASSERT);
        c.sync(&d, Limited, Some(81), false, 3).unwrap();
        assert_eq!(d.number(CHG), Some(0));
        d.take();
        c.sync(&d, Limited, Some(81), false, 5).unwrap();
        assert!(d.take().is_empty());

        c.sync(&d, Limited, Some(80), true, 10).unwrap();
        assert_eq!(d.number(CHG), Some(1));
        assert_eq!(d.number(CUR), Some(0));
        d.take();
        for t in 11..=16 {
            d.put(CUSTOMER, "1");
            let leak = matches!(t, 11 | 12 | 15);
            d.put(BATTERY_CURRENT, if leak { "1200000" } else { "-3000" });
            c.sync(&d, Limited, Some(80), true, t).unwrap();
            if leak {
                assert_eq!(d.take(), REASSERT);
            } else {
                assert!(d.take().is_empty(), "t={t}");
            }
        }
    }

    #[test]
    fn bypass_reasserts_immediately_on_drift_in_each_plug_window() {
        let d = initial();
        let mut c = Charging::default();
        d.put(BATTERY_CURRENT, "-3000");
        c.sync(&d, Bypass, Some(61), true, 0).unwrap();
        d.take();
        for t in [1, 2, 5] {
            d.put(CUR, "1000000");
            c.sync(&d, Bypass, Some(61), true, t).unwrap();
            assert_eq!(d.take(), REASSERT);
            assert_eq!(d.number(CUR), Some(0));
            assert_eq!(d.number(CHG), Some(1));
        }
    }

    #[test]
    fn skipped_plug_windows_do_not_reassert_on_later_spikes() {
        let d = initial();
        let mut c = Charging::default();
        c.sync(&d, Bypass, Some(61), true, 0).unwrap();
        d.take();
        for (t, current) in [
            (1, "80000"),
            (1, "1200000"),
            (2, "80000"),
            (3, "1200000"),
            (5, "-3000"),
            (6, "1200000"),
        ] {
            d.put(BATTERY_CURRENT, current);
            c.sync(&d, Bypass, Some(61), true, t).unwrap();
            assert!(d.take().is_empty(), "t={t}");
        }
    }

    fn settled_bypass() -> (Fake, Charging) {
        let d = initial();
        let mut c = Charging::default();
        for t in [0, 1, 2, 5] {
            c.sync(&d, Limited, Some(80), true, t).unwrap();
        }
        d.take();
        d.put(CUSTOMER, "1");
        (d, c)
    }

    #[test]
    fn sustained_charging_despite_cached_cutoff_reasserts_with_cooldown() {
        let (d, mut c) = settled_bypass();
        d.put(BATTERY_CURRENT, "1200000");
        for t in 10..=17 {
            assert_eq!(d.number(CHG), Some(1));
            assert_eq!(d.number(CUR), Some(0));
            c.sync(&d, Limited, Some(80), true, t).unwrap();
            if matches!(t, 12 | 17) {
                assert_eq!(d.take(), REASSERT);
                d.put(CUSTOMER, "1");
            } else {
                assert!(d.take().is_empty(), "t={t}");
            }
        }
    }

    #[test]
    fn bypass_noise_and_interrupted_leaks_do_not_reassert() {
        let (d, mut c) = settled_bypass();
        let currents = [
            "-6000", "30000", "30000", "30000", "1200000", "1200000", "80000", "1200000",
        ];
        for (t, current) in (10..).zip(currents) {
            d.put(BATTERY_CURRENT, current);
            c.sync(&d, Limited, Some(80), true, t).unwrap();
            assert!(d.take().is_empty(), "t={t}");
        }
    }

    #[test]
    fn normal_charging_skips_plug_reassertions_and_leak_checks() {
        let d = initial();
        let mut c = Charging::default();
        d.put(BATTERY_CURRENT, "1200000");
        c.sync(&d, Normal, Some(80), true, 0).unwrap();
        d.take();
        for t in 1..=6 {
            c.sync(&d, Normal, Some(80), true, t).unwrap();
            assert!(d.take().is_empty(), "t={t}");
        }
    }
    #[test]
    fn limited_above_threshold_matches_bypass_until_unplugged() {
        let d = initial();
        let mut c = Charging::default();
        c.sync(&d, Limited, Some(92), true, 0).unwrap();
        let direct = initial();
        Charging::default()
            .sync(&direct, Bypass, Some(92), true, 0)
            .unwrap();
        assert_eq!(d.take(), direct.take());
        c.sync(&d, Limited, Some(92), false, 1).unwrap();
        assert_eq!(d.number(CHG), Some(0));
        assert_eq!(d.number(CUR), Some(1000000));
        assert_eq!(d.take().last().unwrap(), "customer_mode=2 35000");
        c.sync(&d, Bypass, Some(79), true, 2).unwrap();
        c.sync(&d, Limited, Some(79), true, 3).unwrap();
        assert_eq!(d.number(CHG), Some(0));
    }
    #[test]
    fn filter_and_power_sign() {
        let d = Fake::default();
        for (i, temp) in [
            (16, "-40001"),
            (17, "-40000"),
            (22, "-99999"),
            (24, "42123"),
            (25, "48000"),
        ] {
            d.put(&format!("/sys/class/thermal/thermal_zone{i}/temp"), temp);
        }
        let t = thermal(&d);
        assert_eq!(
            (t.cpu_mc, t.modem_mc, t.pmic_mc),
            (Some(-40000), Some(48000), None)
        );
        d.put("/sys/class/power_supply/battery/current_now", "-1200000");
        d.put("/sys/class/power_supply/battery/voltage_now", "4110000");
        assert_eq!(battery(&d, None).power_mw, Some(-4932));
    }
    #[test]
    fn scheduling_allows_idle_on_external_power_and_restores_once() {
        let d = Fake::default();
        let freq = "/sys/devices/system/cpu/cpufreq/policy0/scaling_min_freq";
        let clamp = "/proc/sys/kernel/sched_util_clamp_min_rt_default";
        d.put(freq, "1324800\n");
        d.put(clamp, "1024");
        let idle =
            |core, state| format!("/sys/devices/system/cpu/cpu{core}/cpuidle/state{state}/disable");
        for core in 0..4 {
            for state in 1..=2 {
                d.put(&idle(core, state), "1");
            }
        }
        let original = d.files.lock().unwrap().clone();
        let mut t = Tuning::default();
        let usb = Usb {
            online: true,
            ..Default::default()
        };
        t.sync(&d, usb, Some(50000));
        assert_eq!(d.number(freq), Some(691200));
        assert_eq!(d.number(clamp), Some(0));
        for core in 0..4 {
            for state in 1..=2 {
                assert_eq!(d.number(&idle(core, state)), Some(0));
            }
        }
        assert_eq!(d.take().len(), 10);
        t.sync(&d, usb, Some(68000));
        t.sync(&d, Usb::default(), None);
        assert!(d.take().is_empty());
        t.restore(&d);
        assert_eq!(*d.files.lock().unwrap(), original);
        d.take();
        t.sync(&d, Usb::default(), None);
        assert_eq!(d.take().len(), 10);
    }

    #[test]
    fn prepare_distributes_irqs_and_restores_masks() {
        let d = Fake::default();
        d.put("/proc/interrupts", " 10: 0 gic_msm_pci_msi pci0_wlan_grp_dp_0\n11: 1 gsi\n12: 2 ipa\n13: 3 dwc3\n14: 0 other");
        let path = |id| format!("/proc/irq/{id}/smp_affinity");
        for id in 10..=14 {
            d.put(&path(id), "f\n");
        }
        let mut t = Tuning::default();
        t.prepare(&d);
        assert_eq!(
            d.read("/sys/power/wake_unlock").unwrap(),
            "dummy_vote_for_reboot\n"
        );
        for (id, mask) in [(10, "2"), (11, "4"), (12, "4"), (13, "8"), (14, "f")] {
            assert_eq!(d.read(&path(id)).unwrap().trim(), mask);
        }
        t.restore(&d);
        for id in 10..=14 {
            assert_eq!(d.read(&path(id)).unwrap(), "f\n");
        }
    }

    #[test]
    fn prepare_applies_bwmon_settings_for_each_ddr_type() {
        for (kind, zones) in [
            ("\0\0\0\x07", "762 1720 2086 2597 3879 5931 6515 7980 8136"),
            ("\x08\0\0\0", "1720 2086 2929 3879 5931 6515 7980 12191"),
            ("\0\0\0\x06", "stock"),
        ] {
            let d = Fake::default();
            d.put(DDR_TYPE, kind);
            let settings = [
                ("sample_ms", "4"),
                ("io_percent", "68"),
                ("hist_memory", "20"),
                ("down_thres", "80"),
                ("guard_band_mbps", "0"),
                ("up_scale", "250"),
                ("idle_mbps", "1600"),
                ("window_ms", "48"),
                ("mbps_zones", zones),
            ];
            for name in ["b-bwmon-ddr", "a-bwmon-ddr", "bwmon-ddr-other"] {
                for (key, _) in settings {
                    d.put(&format!("{DDR}/{name}/{key}"), "stock\n");
                }
            }
            let mut t = Tuning::default();
            t.prepare(&d);
            for (key, value) in settings {
                for name in ["a-bwmon-ddr", "b-bwmon-ddr"] {
                    assert_eq!(
                        d.read(&format!("{DDR}/{name}/{key}")).unwrap().trim(),
                        value
                    );
                }
                assert_eq!(
                    d.read(&format!("{DDR}/bwmon-ddr-other/{key}")).unwrap(),
                    "stock\n"
                );
            }
            t.restore(&d);
            assert!(d
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path.starts_with(DDR))
                .all(|(_, value)| value == "stock\n"));
        }
    }

    #[test]
    fn prepare_raises_only_lower_shell_trips_and_restores_every_change() {
        let d = Fake::default();
        let zones = [
            "sys-therm-1",
            "sys-therm-2",
            "sys-therm-4",
            "sys-therm-3",
            "mdmss-0",
            "pmx75_tz",
            "cpuss-0",
            "sdr0_pa",
        ];
        let trip = |zone, idx| format!("{THERMAL}/thermal_zone{zone}/trip_point_{idx}_temp");
        for (zone, name) in zones.iter().enumerate() {
            d.put(
                &format!("{THERMAL}/thermal_zone{zone}/type"),
                &format!("{name}\n"),
            );
            for (idx, temp) in ["60000", "64000", "68000", "80000"].iter().enumerate() {
                d.put(&trip(zone, idx), temp);
            }
        }
        d.put(&trip(1, 1), "70000");
        d.put(&trip(1, 2), "75000");
        d.put(&trip(2, 1), "invalid");
        d.remove(&trip(2, 0));
        d.put("/sys/power/wake_unlock", "dummy_vote_for_reboot\n");
        let original = d.files.lock().unwrap().clone();
        let mut expected = original.clone();
        for (zone, idx, value) in [
            (0, 0, 66000),
            (0, 1, 70000),
            (0, 2, 74000),
            (1, 0, 66000),
            (2, 2, 74000),
        ] {
            expected.insert(trip(zone, idx), format!("{value}\n"));
        }
        let mut t = Tuning::default();
        t.prepare(&d);
        assert_eq!(*d.files.lock().unwrap(), expected);
        assert_eq!(d.take().len(), 6);
        t.restore(&d);
        assert_eq!(*d.files.lock().unwrap(), original);
    }

    #[test]
    fn prepare_zram_initializes_once_and_restores_vm_knobs() {
        let d = Fake::default();
        d.put(ZRAM_DISKSIZE, "0\n");
        d.put(ZRAM_COMP, "lzo [lzo-rle] lz4 zstd\n");
        d.put("/proc/swaps", "Filename\tType\tSize\tUsed\tPriority\n");
        d.put(VM_PAGE_CLUSTER, "3\n");
        d.put(VM_SWAPPINESS, "60\n");

        let mut t = Tuning::default();
        t.prepare(&d);
        assert_eq!(d.read(VM_PAGE_CLUSTER).as_deref(), Some("0\n"));
        assert_eq!(d.read(VM_SWAPPINESS).as_deref(), Some("20\n"));
        assert_eq!(d.read(ZRAM_COMP).as_deref(), Some("lzo-rle\n"));
        assert_eq!(d.read(ZRAM_DISKSIZE).as_deref(), Some("268435456\n"));
        assert_eq!(
            d.take(),
            [
                "wake_unlock=dummy_vote_for_reboot",
                "page-cluster=0",
                "swappiness=20",
                "comp_algorithm=lzo-rle",
                "disksize=268435456",
                "mkswap /dev/zram0",
                "swapon -p 100 /dev/zram0",
            ]
        );

        t.restore(&d);
        assert_eq!(d.read(VM_PAGE_CLUSTER).as_deref(), Some("3\n"));
        assert_eq!(d.read(VM_SWAPPINESS).as_deref(), Some("60\n"));
    }

    #[test]
    fn prepare_zram_skips_when_already_active_or_absent() {
        let d = Fake::default();
        d.put(ZRAM_DISKSIZE, "268435456\n");
        d.put(ZRAM_COMP, "lzo [lzo-rle] lz4 zstd\n");
        d.put(
            "/proc/swaps",
            "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 262140 0 100\n",
        );
        d.put(VM_PAGE_CLUSTER, "3\n");
        d.put(VM_SWAPPINESS, "60\n");

        let mut t = Tuning::default();
        t.prepare(&d);
        assert_eq!(
            d.take(),
            [
                "wake_unlock=dummy_vote_for_reboot",
                "page-cluster=0",
                "swappiness=20",
            ]
        );
        t.restore(&d);
        assert_eq!(d.read(VM_PAGE_CLUSTER).as_deref(), Some("3\n"));
        assert_eq!(d.read(VM_SWAPPINESS).as_deref(), Some("60\n"));

        let missing = Fake::default();
        missing.put(VM_PAGE_CLUSTER, "3\n");
        missing.put(VM_SWAPPINESS, "60\n");
        let mut t = Tuning::default();
        t.prepare(&missing);
        assert_eq!(missing.take(), ["wake_unlock=dummy_vote_for_reboot"]);
        assert_eq!(missing.read(VM_PAGE_CLUSTER).as_deref(), Some("3\n"));
        assert_eq!(missing.read(VM_SWAPPINESS).as_deref(), Some("60\n"));
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use crate::mock::Fake;

    #[test]
    fn cpu_deltas_skip_guest_idle_and_iowait_and_recover_after_reset() {
        let d = Fake::default();
        let mut meter = CpuMeter::default();
        for (line, expected) in [
            ("cpu0 1 2 3 4", None),
            ("cpu  100 0 20 500 20 0 0 0 50 0", None),
            ("cpu  115 0 24 565 30 1 2 3 65 0", Some(25)),
            ("cpu  115 0 24 565 30 1 2 3 65 0", None),
            ("cpu  120 0 24 565 30 1 2 3 65 0", Some(100)),
            ("cpu  120 0 24 570 30 1 2 3 65 0", Some(0)),
            ("cpu  0 0 0 0", None),
            ("cpu  1 X 2 3", None),
            ("cpu  1 0 0 2", Some(33)),
        ] {
            d.put("/proc/stat", line);
            assert_eq!(meter.sample(&d), expected, "{line}");
        }
    }

    #[test]
    fn system_uses_free_blocks_and_rejects_invalid_capacity() {
        struct Resources(u64, u64);
        impl Device for Resources {
            fn filesystem_blocks(&self, path: &str) -> Option<(u64, u64, u64)> {
                assert_eq!(path, "/data");
                Some((self.0, self.1, 4096))
            }
            fn read(&self, path: &str) -> Option<String> {
                match path.strip_prefix("/sys/devices/system/cpu/cpufreq/policy0/")? {
                    "scaling_cur_freq" => Some("1324800\n".into()),
                    "scaling_governor" => Some("schedutil\n".into()),
                    _ => None,
                }
            }
        }
        let sys = system(&Resources(1024, 300), RunningMode::Custom);
        assert_eq!(sys.cpu_freq_khz, Some(1324800));
        assert_eq!(sys.cpu_governor.as_deref(), Some("schedutil"));
        assert_eq!(sys.data_total_bytes, Some(1024 * 4096));
        assert_eq!(sys.data_used_bytes, Some(724 * 4096));
        for d in [Resources(1, 2), Resources(u64::MAX, 0)] {
            let sys = system(&d, RunningMode::Stock);
            assert_eq!((sys.data_total_bytes, sys.data_used_bytes), (None, None));
        }
    }
}
