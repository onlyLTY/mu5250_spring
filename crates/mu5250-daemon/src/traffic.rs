//! rmnet_data0 与 IPA 卸载流量账本。按当地自然日裁剪明细，累计值与明细保留期无关。
use super::{save_private, Device, Linux};
use anyhow::Result;
use chrono::{DateTime, Days, NaiveDate};
use mu5250_proto::telemetry::{DailyTraffic, TrafficHistory};
use mu5250_sys::net::Counters;
use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SAVE_INTERVAL: Duration = Duration::from_secs(60);

fn posix_offset(zone: &str) -> Option<i64> {
    let zone = zone
        .trim()
        .trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let (sign, offset) = match zone.as_bytes().first()? {
        b'-' => (1, &zone[1..]),
        b'+' => (-1, &zone[1..]),
        _ => (-1, zone),
    };
    let (hours, minutes) = offset.split_once(':').unwrap_or((offset, "0"));
    let hours = i64::from(hours.parse::<u8>().ok()?);
    let minutes = i64::from(minutes.parse::<u8>().ok()?);
    let offset = sign * (hours * 60 + minutes);
    (minutes < 60 && (-720..=840).contains(&offset)).then_some(offset * 60)
}

pub(super) fn local_time(seconds: i64, zone: &str) -> chrono::NaiveDateTime {
    // 与 time::ensure_timezone 初始化的 CST-8 保持一致。
    DateTime::from_timestamp(seconds + posix_offset(zone).unwrap_or(8 * 3600), 0)
        .unwrap_or_default()
        .naive_utc()
}

fn local_date(seconds: i64, zone: &str) -> NaiveDate {
    local_time(seconds, zone).date()
}

pub fn today() -> NaiveDate {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    local_date(seconds as i64, &Linux.read("/tmp/TZ").unwrap_or_default())
}

pub struct Ledger {
    path: PathBuf,
    history: TrafficHistory,
    last: Option<Counters>,
    date: Option<NaiveDate>,
    dirty: bool,
    last_flush: Instant,
}

impl Ledger {
    pub fn open(path: PathBuf) -> Result<Self> {
        let history = match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == ErrorKind::NotFound => TrafficHistory::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path,
            history,
            last: None,
            date: None,
            dirty: false,
            last_flush: Instant::now(),
        })
    }

    fn roll_day(&mut self, date: NaiveDate) {
        if self.date == Some(date) {
            return;
        }
        self.date = Some(date);
        let oldest = (date - Days::new(29)).to_string();
        let today = date.to_string();
        let h = &mut self.history;
        let count = h.daily.len();
        // 开机校时之前日期可能暂时回退，保留已有的较新明细。
        h.daily.retain(|row| row.date >= oldest);
        h.daily.sort_unstable_by(|a, b| a.date.cmp(&b.date));
        h.daily.drain(..h.daily.len().saturating_sub(30));
        let (rx, tx) = h
            .daily
            .iter()
            .find(|row| row.date == today)
            .map(|row| (row.rx_bytes, row.tx_bytes))
            .unwrap_or_default();
        self.dirty |= count != h.daily.len() || (rx, tx) != (h.today_rx_bytes, h.today_tx_bytes);
        (h.today_rx_bytes, h.today_tx_bytes) = (rx, tx);
    }

    pub fn snapshot(&mut self, date: NaiveDate) -> TrafficHistory {
        self.roll_day(date);
        self.history.clone()
    }

    pub fn sample(&mut self, date: NaiveDate, counters: Option<Counters>) {
        self.roll_day(date);
        let Some(c) = counters else { return };
        // 新进程首次读取只建立基线，避免重复计入同一接口此前的流量。
        let Some(prev) = self.last.replace(c) else {
            return;
        };
        let increment = c.increments_since(&prev);
        let (rx, tx) = (increment.total_rx_bytes(), increment.total_tx_bytes());
        if rx == 0 && tx == 0 {
            return;
        }
        let h = &mut self.history;
        h.total_rx_bytes = h.total_rx_bytes.saturating_add(rx);
        h.total_tx_bytes = h.total_tx_bytes.saturating_add(tx);
        h.today_rx_bytes = h.today_rx_bytes.saturating_add(rx);
        h.today_tx_bytes = h.today_tx_bytes.saturating_add(tx);
        let row = DailyTraffic {
            date: date.to_string(),
            rx_bytes: h.today_rx_bytes,
            tx_bytes: h.today_tx_bytes,
        };
        match h.daily.binary_search_by(|d| d.date.cmp(&row.date)) {
            Ok(i) => h.daily[i] = row,
            Err(i) => h.daily.insert(i, row),
        }
        if h.daily.len() > 30 {
            h.daily.drain(..h.daily.len() - 30);
        }
        self.dirty = true;
    }

    pub fn flush_if_due(&mut self) -> Result<()> {
        if self.last_flush.elapsed() >= SAVE_INTERVAL {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.dirty {
            self.last_flush = Instant::now();
            save_private(&self.path, &serde_json::to_vec(&self.history)?)?;
            self.dirty = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(rx_bytes: u64, tx_bytes: u64) -> Option<Counters> {
        Some(Counters {
            rx_bytes,
            tx_bytes,
            ..Default::default()
        })
    }

    #[test]
    fn local_dates_use_posix_sign_and_minutes() {
        assert_eq!(local_date(16 * 3600, "CST-8\n").to_string(), "1970-01-02");
        assert_eq!(local_date(2 * 3600, "UTC+3:30").to_string(), "1969-12-31");
        assert_eq!(local_date(16 * 3600, "UTC0").to_string(), "1970-01-01");
        assert_eq!(posix_offset("UTC-5:45"), Some(20700));
        assert_eq!(posix_offset("UTC+1:75"), None);
    }

    #[test]
    fn reset_missing_sample_midnight_and_restart_do_not_double_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/traffic_history.json");
        let mut l = Ledger::open(path.clone()).unwrap();
        let date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let next = date + Days::new(1);
        assert_eq!(l.snapshot(date), TrafficHistory::default());
        l.sample(date, counters(100, 200));
        l.sample(date, counters(201, 240));
        l.sample(date, None);
        l.sample(date, counters(17, 260));
        l.flush_if_due().unwrap();
        assert!(!path.exists());
        l.last_flush -= SAVE_INTERVAL;
        l.flush_if_due().unwrap();
        assert!(path.exists());
        let mut l = Ledger::open(path.clone()).unwrap();
        let h = l.snapshot(date);
        assert_eq!((h.today_rx_bytes, h.today_tx_bytes), (118, 60));
        l.sample(date, counters(17, 260));
        assert!(!l.dirty);
        assert_eq!(l.snapshot(next).today_rx_bytes, 0);
        l.sample(next, counters(20, 5));
        let h = l.snapshot(next);
        assert_eq!((h.today_rx_bytes, h.today_tx_bytes), (3, 5));
        assert_eq!((h.total_rx_bytes, h.total_tx_bytes), (121, 65));
        assert_eq!(h.daily.len(), 2);
        l.flush().unwrap();
        assert_eq!(Ledger::open(path).unwrap().snapshot(next), h);
        assert_eq!(fs::read_dir(dir.path().join("state")).unwrap().count(), 1);
    }

    #[test]
    fn independent_rmnet_and_ipa_resets_preserve_daily_and_lifetime_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traffic_history.json");
        let mut ledger = Ledger::open(path.clone()).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let next = date + Days::new(1);
        let sample = |rx_bytes, tx_bytes, hw_rx_bytes, hw_tx_bytes| {
            Some(Counters {
                rx_bytes,
                tx_bytes,
                hw_rx_bytes,
                hw_tx_bytes,
                ..Default::default()
            })
        };
        ledger.sample(date, sample(100, 200, 1_000, 2_000));
        assert_eq!(ledger.snapshot(date), TrafficHistory::default());
        ledger.sample(date, sample(110, 220, 1_100, 2_200));
        ledger.sample(date, sample(3, 5, 1_150, 2_280)); // rmnet 重置
        let h = ledger.snapshot(date);
        assert_eq!((h.today_rx_bytes, h.today_tx_bytes), (163, 305));
        assert_eq!((h.total_rx_bytes, h.total_tx_bytes), (163, 305));

        ledger.sample(next, sample(13, 25, 7, 11)); // IPA 重置
        ledger.sample(next, sample(14, 26, 10, 15));
        let h = ledger.snapshot(next);
        assert_eq!((h.today_rx_bytes, h.today_tx_bytes), (21, 36));
        assert_eq!((h.total_rx_bytes, h.total_tx_bytes), (184, 341));
        assert_eq!((h.daily[1].rx_bytes, h.daily[1].tx_bytes), (21, 36));
        ledger.flush().unwrap();
        let mut restarted = Ledger::open(path).unwrap();
        restarted.sample(next, sample(14, 26, 10, 15));
        assert_eq!(restarted.snapshot(next), h);
    }

    #[test]
    fn calendar_window_keeps_permanent_totals_and_saturates() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::open(dir.path().join("traffic_history.json")).unwrap();
        let start = NaiveDate::from_ymd_opt(2025, 12, 1).unwrap();
        for i in 0..=32 {
            l.sample(start + Days::new(i), counters(2 * i, i));
        }
        assert_eq!(l.history.daily.len(), 30);
        assert_eq!(l.history.daily[0].date, "2025-12-04");
        assert_eq!(l.history.total_rx_bytes, 64);
        let date = start + Days::new(65);
        let h = l.snapshot(date);
        assert!(h.daily.is_empty());
        assert_eq!((h.total_rx_bytes, h.total_tx_bytes), (64, 32));
        l.sample(date, counters(u64::MAX, u64::MAX));
        l.sample(date, counters(1, 1));
        assert_eq!(l.history.total_tx_bytes, u64::MAX);
        assert_eq!(l.history.total_rx_bytes, u64::MAX);
    }
}
