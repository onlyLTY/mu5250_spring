use crate::drm::DisplayBackend;
use std::time::{Duration, Instant};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
};

const DEEP_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Awake,
    ShallowSleep,
    DeepSleep,
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Tick,
    Activity,
    Power,
    DoubleTap,
    SetPower(bool),
}

pub struct Power {
    pub state: State,
    since: Duration,
    pub timeout_secs: u32,
}

impl Power {
    pub fn new(now: Duration, timeout_secs: u32) -> Self {
        Self {
            state: State::Awake,
            since: now,
            timeout_secs,
        }
    }

    pub fn deep_deadline(&self) -> Option<Duration> {
        (self.state == State::ShallowSleep).then_some(self.since + DEEP_AFTER)
    }

    pub fn remaining(&self, now: Duration) -> Option<Duration> {
        let delay = match self.state {
            State::Awake if self.timeout_secs > 0 => Duration::from_secs(self.timeout_secs.into()),
            State::ShallowSleep => return self.deep_deadline().map(|end| end.saturating_sub(now)),
            _ => return None,
        };
        Some((self.since + delay).saturating_sub(now))
    }

    /// Times are CLOCK_BOOTTIME so that suspended time also counts toward deep sleep.
    pub fn update(&mut self, event: Event, now: Duration) -> Option<State> {
        use State::*;
        let expired = self.remaining(now) == Some(Duration::ZERO);
        let next = match (self.state, event) {
            (Awake, Event::Activity | Event::SetPower(true)) => {
                self.since = now;
                return None;
            }
            (Awake, Event::Power | Event::SetPower(false)) => ShallowSleep,
            (Awake, Event::Tick) if expired => ShallowSleep,
            (ShallowSleep | DeepSleep, Event::Power | Event::SetPower(true)) => Awake,
            (ShallowSleep, Event::DoubleTap) if !expired => Awake,
            (ShallowSleep, _) if expired => DeepSleep,
            _ => return None,
        };
        self.since = now;
        self.state = next;
        Some(next)
    }
}

const LED: &str = "class/leds/led:lcd/brightness";
const MAX_LED: &str = "class/leds/led:lcd/max_brightness";
const STMT: &str = "sitronix_ts_attrs/stmt";
const GESTURE: &str = "bus/i2c/devices/1-0055/sitronix_ts_i2c.0/gesture";
const LOCK: &str = "mu5250_screen_on\n";
// 100 µs 足以屏蔽 silver-c3 (663 µs) 与 silver-c4 (1550 µs)，保持 1 µs WFI 秒醒。
const AWAKE_DMA_LATENCY_US: i32 = 100;

pub struct Hardware {
    root: PathBuf,
    dma_latency_path: PathBuf,
    dma_latency: Option<File>,
    max: u32,
    level: u32,
    locked: bool,
    deep: bool,
}

impl Hardware {
    pub fn new(root: &Path) -> Self {
        let read = |name| {
            fs::read_to_string(root.join(name))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        };
        let max = read(MAX_LED).filter(|&v| v > 0).unwrap_or(255);
        let dma_latency_path = if root == Path::new("/sys") {
            PathBuf::from("/dev/cpu_dma_latency")
        } else {
            root.join("cpu_dma_latency")
        };
        Self {
            root: root.into(),
            dma_latency_path,
            dma_latency: None,
            max,
            level: read(LED).unwrap_or(0).min(max),
            locked: false,
            deep: false,
        }
    }

    fn write(&self, node: &str, value: &str) -> io::Result<()> {
        fs::write(self.root.join(node), value)
            .map_err(|e| io::Error::new(e.kind(), format!("{node}: {e}")))
    }

    fn set_level(&mut self, level: u32) -> io::Result<()> {
        if level != self.level {
            self.write(LED, &format!("{level}\n"))?;
            self.level = level;
        }
        Ok(())
    }

    fn fade(&mut self, target: u32, millis: u64) -> io::Result<()> {
        let from = self.level as i64;
        let start = Instant::now();
        loop {
            let ms = start.elapsed().as_millis().min(millis as u128) as i64;
            self.set_level((from + (target as i64 - from) * ms / millis as i64) as u32)?;
            if ms == millis as i64 {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(4));
        }
    }

    pub fn brightness(&mut self, percent: u8) -> io::Result<()> {
        let target = ((self.max as u64 * percent.min(100) as u64 + 50) / 100).max(1) as u32;
        if self.level == target {
            return Ok(());
        }
        if self.level == 0 {
            self.set_level(1)?;
            thread::sleep(Duration::from_millis(20));
        }
        self.fade(target, 72)
    }

    fn unlock(&mut self) -> io::Result<()> {
        if self.locked {
            self.write("power/wake_unlock", LOCK)?;
            self.locked = false;
        }
        Ok(())
    }

    fn touch(&self, on: bool) -> io::Result<()> {
        let v = if on { "1\n" } else { "0\n" };
        self.write(STMT, v).and(self.write(GESTURE, v))
    }

    fn set_low_latency(&mut self, enable: bool) {
        if enable {
            if self.dma_latency.is_some() {
                return;
            }
            if let Ok(mut file) = OpenOptions::new().write(true).open(&self.dma_latency_path) {
                if file.write_all(&AWAKE_DMA_LATENCY_US.to_ne_bytes()).is_ok() {
                    self.dma_latency = Some(file);
                }
            }
        } else {
            self.dma_latency = None;
        }
    }

    /// On wake the caller restores the entire image before raising brightness.
    pub fn enter(&mut self, state: State, display: &mut impl DisplayBackend) -> io::Result<()> {
        match state {
            State::Awake => {
                self.write("power/wake_lock", LOCK)?;
                self.locked = true;
                self.touch(true)?;
                self.deep = false;
                self.set_low_latency(true);
            }
            State::ShallowSleep => {
                self.fade(0, 120)?;
                display.blank_black()?;
                self.unlock()?;
                self.set_low_latency(false);
            }
            State::DeepSleep => {
                self.deep = true;
                self.touch(false)?;
                self.set_low_latency(false);
            }
        }
        Ok(())
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        if self.deep {
            let _ = self.touch(true);
        }
        let _ = self.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drm::MemoryDisplay;
    use State::*;

    #[test]
    fn remote_power_is_idempotent_and_uses_absolute_deep_deadline() {
        let t = Duration::from_secs;
        let mut p = Power::new(t(0), 30);
        assert_eq!(p.update(Event::SetPower(false), t(3)), Some(ShallowSleep));
        assert_eq!(p.update(Event::SetPower(false), t(40)), None);
        assert_eq!(p.deep_deadline(), Some(t(603)));
        assert_eq!(p.update(Event::Tick, t(700)), Some(DeepSleep));
        assert_eq!(p.deep_deadline(), None);
        assert_eq!(p.update(Event::SetPower(true), t(701)), Some(Awake));
        assert_eq!(p.update(Event::SetPower(true), t(702)), None);
    }
    #[test]
    fn timeout_dt2w_and_power_only_deep_wake() {
        let t = Duration::from_secs;
        let mut p = Power::new(t(0), 30);
        assert_eq!(p.update(Event::Activity, t(20)), None);
        assert_eq!(p.update(Event::Tick, t(49)), None);
        assert_eq!(p.update(Event::Tick, t(50)), Some(ShallowSleep));
        assert_eq!(p.update(Event::Activity, t(51)), None);
        assert_eq!(p.update(Event::DoubleTap, t(52)), Some(Awake));
        assert_eq!(p.update(Event::Power, t(53)), Some(ShallowSleep));
        assert_eq!(p.update(Event::Tick, t(652)), None);
        assert_eq!(p.update(Event::Tick, t(653)), Some(DeepSleep));
        assert_eq!(p.update(Event::DoubleTap, t(654)), None);
        assert_eq!(p.remaining(t(700)), None);
        assert_eq!(p.update(Event::Power, t(701)), Some(Awake));
        p.timeout_secs = 0;
        assert_eq!(p.update(Event::Tick, t(9999)), None);
        assert_eq!(p.update(Event::Power, t(10000)), Some(ShallowSleep));
        assert_eq!(p.update(Event::DoubleTap, t(10600)), Some(DeepSleep));
    }

    #[test]
    fn fake_sysfs_keeps_black_frame_until_wake() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for node in [LED, STMT, GESTURE, "power/wake_lock"] {
            fs::create_dir_all(root.join(node).parent().unwrap()).unwrap();
        }
        fs::write(root.join(MAX_LED), "500\n").unwrap();
        let read = |name| fs::read_to_string(root.join(name)).unwrap();
        let mut hw = Hardware::new(root);
        let mut display = MemoryDisplay::new();
        hw.enter(Awake, &mut display).unwrap();
        hw.brightness(60).unwrap();
        assert_eq!(read(LED), "300\n");
        assert_eq!(read("power/wake_lock"), LOCK);
        hw.enter(ShallowSleep, &mut display).unwrap();
        assert_eq!(read(LED), "0\n");
        assert_eq!(read("power/wake_unlock"), LOCK);
        assert_eq!(read(GESTURE), "1\n");
        assert!(display.pixels().0.iter().all(|p| p.0 == 0));
        hw.enter(DeepSleep, &mut display).unwrap();
        assert_eq!(display.flushes, 1);
        for path in [GESTURE, STMT] {
            assert_eq!(read(path), "0\n");
        }
        hw.enter(Awake, &mut display).unwrap();
        for path in [GESTURE, STMT] {
            assert_eq!(read(path), "1\n");
        }
    }

    #[test]
    fn awake_writes_dma_latency_and_sleep_releases_handle() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for node in [LED, STMT, GESTURE, "power/wake_lock"] {
            fs::create_dir_all(root.join(node).parent().unwrap()).unwrap();
        }
        fs::write(root.join(MAX_LED), "255\n").unwrap();
        let latency_node = root.join("cpu_dma_latency");
        fs::write(&latency_node, b"").unwrap();

        let mut hw = Hardware::new(root);
        let mut display = MemoryDisplay::new();
        assert_eq!(hw.dma_latency_path, latency_node);
        assert!(hw.dma_latency.is_none());

        hw.enter(Awake, &mut display).unwrap();
        assert!(hw.dma_latency.is_some());
        assert_eq!(
            fs::read(&latency_node).unwrap(),
            AWAKE_DMA_LATENCY_US.to_ne_bytes()
        );

        hw.enter(ShallowSleep, &mut display).unwrap();
        assert!(hw.dma_latency.is_none());

        hw.enter(Awake, &mut display).unwrap();
        assert!(hw.dma_latency.is_some());
        assert_eq!(
            fs::read(&latency_node).unwrap(),
            AWAKE_DMA_LATENCY_US.to_ne_bytes()
        );

        hw.enter(DeepSleep, &mut display).unwrap();
        assert!(hw.dma_latency.is_none());
    }

    #[test]
    fn missing_dma_latency_file_degrades_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for node in [LED, STMT, GESTURE, "power/wake_lock"] {
            fs::create_dir_all(root.join(node).parent().unwrap()).unwrap();
        }
        fs::write(root.join(MAX_LED), "255\n").unwrap();

        let mut hw = Hardware::new(root);
        let mut display = MemoryDisplay::new();
        hw.enter(Awake, &mut display).unwrap();
        assert!(hw.dma_latency.is_none());
        assert!(!root.join("cpu_dma_latency").exists());

        hw.enter(ShallowSleep, &mut display).unwrap();
        assert!(hw.dma_latency.is_none());
        assert_eq!(
            Hardware::new(Path::new("/sys")).dma_latency_path,
            Path::new("/dev/cpu_dma_latency")
        );
    }
}
