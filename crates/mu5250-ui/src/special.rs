use crate::model::readable;
use slint::SharedString;
use std::{fs, path::Path};

pub fn stage(line: &str) -> Option<(i32, SharedString)> {
    let (percent, label) = line.trim().split_once('|')?;
    let label = label.trim();
    let mapped = if label.eq_ignore_ascii_case("Starting services") {
        "正在启动服务".into()
    } else {
        readable(label, "正在启动服务")
    };
    Some((percent.trim().parse::<i32>().ok()?.clamp(0, 100), mapped))
}

pub fn battery(dir: &Path) -> (Option<u8>, Option<i32>) {
    let read = |name: &str| {
        fs::read_to_string(dir.join(name))
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()
    };
    let level = read("capacity")
        .filter(|n| (0..=100).contains(n))
        .map(|n| n as u8);
    // Linux power_supply reports microwatts or microamps and microvolts.
    let mw = read("power_now")
        .map(|v| v / 1000)
        .or_else(|| Some(read("voltage_now")?.checked_mul(read("current_now")?)? / 1_000_000_000))
        .and_then(|v| i32::try_from(v).ok());
    let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
    (
        level,
        mw.map(|v| match status.trim() {
            "Charging" => v.saturating_abs(),
            "Discharging" => -v.saturating_abs(),
            _ => v,
        }),
    )
}

#[test]
fn stage_and_charger_units() {
    assert_eq!(stage("65|Network\n"), Some((65, "Network".into())));
    assert_eq!(
        stage("20|Starting services"),
        Some((20, "正在启动服务".into()))
    );
    assert_eq!(stage("109|启动中"), Some((100, "启动中".into())));
    assert_eq!(stage("109|🙂"), Some((100, "正在启动服务".into())));
    assert_eq!(stage("incomplete"), None);
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(battery(dir.path()), (None, None));
    for (name, text) in [
        ("capacity", "83"),
        ("voltage_now", "4010000"),
        ("current_now", "-2000000"),
        ("status", "Charging"),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    assert_eq!(battery(dir.path()), (Some(83), Some(8020)));
    fs::write(dir.path().join("power_now"), "5520000").unwrap();
    assert_eq!(battery(dir.path()), (Some(83), Some(5520)));
}
