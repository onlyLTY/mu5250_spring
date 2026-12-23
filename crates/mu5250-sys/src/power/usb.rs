use super::{Usb, UDC};
use crate::Device;
use anyhow::{ensure, Context, Result};
use mu5250_proto::{config::UsbMode, telemetry::TypecPowerRole};
use std::time::Duration;

const ROLE: &str = "/sys/class/typec/port0/power_role";
const POWERBANK: [&str; 2] = [
    "/sys/class/power_supply/powerbank_zte/online_mbb",
    "/sys/class/power/zte_power/powerbank_zte/online_mbb",
];
const GADGET: &str = "/sys/kernel/config/usb_gadget/g1";
const CONFIG: &str = "/sys/kernel/config/usb_gadget/g1/configs/c.1";
const USB_OP: &str = "/sys/class/android_usb/android0/usb_op";

pub(super) fn role(d: &dyn Device, online: bool) -> TypecPowerRole {
    // 正常受电时读取 powerbank_zte/attached 会使 SY6998/TCPC 的事件队列溢出。
    let role = d.read(ROLE).unwrap_or_default();
    if role.contains("[source]") {
        return TypecPowerRole::Source;
    }
    let attached = online
        || d.exists("/sys/class/typec/port0/port0-partner")
        || d.number("/sys/class/power_supply/type-c_zte/typec_cc_orientation_mbb")
            .or_else(|| d.number("/sys/class/power/zte_power/type-c_zte/typec_cc_orientation_mbb"))
            .is_some_and(|v| v > 0);
    if !attached {
        TypecPowerRole::None
    } else if role.contains("[sink]") || role.trim() == "sink" {
        TypecPowerRole::Sink
    } else if role.trim() == "source" {
        TypecPowerRole::Source
    } else {
        TypecPowerRole::Unknown
    }
}

pub fn check_reverse_power(pct: Option<u8>, temp_mc: Option<i32>) -> Result<()> {
    ensure!(
        pct.context("无法读取电量，禁止反向供电")? > 15,
        "电量过低（≤15%），禁止反向供电"
    );
    ensure!(
        temp_mc.context("无法读取电池温度，禁止反向供电")? < 53000,
        "电池温度过高，禁止反向供电"
    );
    Ok(())
}

pub fn swap_typec_power_role(
    d: &dyn Device,
    to_source: bool,
    battery_pct: Option<u8>,
    battery_temp_mc: Option<i32>,
) -> Result<()> {
    ensure!(
        Usb::read(d).role != TypecPowerRole::None,
        "当前未连接 Type-C 设备"
    );
    if to_source {
        check_reverse_power(battery_pct, battery_temp_mc)?;
    }
    d.set(ROLE, if to_source { "source" } else { "sink" })
}

pub(super) fn powerbank_online(d: &dyn Device) -> bool {
    POWERBANK
        .iter()
        .find_map(|path| d.number(path))
        .is_some_and(|v| v > 0)
}

pub(super) fn powerbank_path(d: &dyn Device) -> Option<&'static str> {
    POWERBANK.into_iter().find(|p| d.exists(p))
}

pub fn set_powerbank(
    d: &dyn Device,
    enabled: bool,
    battery_pct: Option<u8>,
    battery_temp_mc: Option<i32>,
) -> Result<()> {
    if enabled {
        check_reverse_power(battery_pct, battery_temp_mc)?;
    }
    let path = powerbank_path(d).context("未找到充电宝开关")?;
    if enabled {
        unbind(d)?;
    }
    d.set(path, if enabled { "1" } else { "0" })
}

pub fn detect_usb_mode(d: &dyn Device) -> (bool, Option<UsbMode>) {
    detect(d, Usb::read(d).online)
}

pub(super) fn detect(d: &dyn Device, online: bool) -> (bool, Option<UsbMode>) {
    let Some(controller) = d.read(UDC) else {
        return (false, None);
    };
    if controller.trim().is_empty() {
        return (false, Some(UsbMode::Charging));
    }
    let attached = online
        || d.read("/sys/class/udc/a600000.dwc3/state")
            .is_some_and(|s| !s.trim().is_empty() && s.trim() != "not attached");
    let mut mode = None;
    for name in d.list(CONFIG) {
        let Some(target) = d.read_link(&format!("{CONFIG}/{name}")) else {
            continue;
        };
        match target.trim().rsplit('/').next() {
            Some("ffs.adb") => return (attached, Some(UsbMode::Debug)),
            Some("ncm.0" | "ecm.ecm") => mode = Some(UsbMode::Auto),
            Some("rndis.rndis" | "gsi.rndis") if mode.is_none() => mode = Some(UsbMode::Rndis),
            _ => {}
        }
    }
    (attached, mode)
}

fn unbind(d: &dyn Device) -> Result<()> {
    for iface in ["usb0", "ncm0", "rndis0"] {
        if d.exists(&format!("/sys/class/net/{iface}")) {
            d.run("ip", &["link", "set", iface, "down"])?;
            d.run("ip", &["link", "set", iface, "nomaster"])?;
        }
    }
    // ConfigFS 对已经解绑的 UDC 再次写空值会返回 ENODEV。
    if d.read(UDC).is_none_or(|s| !s.trim().is_empty()) {
        d.set(UDC, "")?;
    }
    Ok(())
}

fn bridge(d: &dyn Device, preferred: &str) -> Result<()> {
    for attempt in 0..=20 {
        for iface in [preferred, "usb0"] {
            if d.exists(&format!("/sys/class/net/{iface}")) {
                d.run("ip", &["link", "set", iface, "up"])?;
                d.run("ip", &["link", "set", iface, "master", "br-lan"])?;
                return Ok(());
            }
        }
        if attempt < 20 {
            d.delay(Duration::from_millis(50));
        }
    }
    anyhow::bail!("未找到 USB 网卡 {preferred} 或 usb0")
}

fn ethernet(d: &dyn Device, function: &str, interface: &str, qmult: &str, id: &str) -> Result<()> {
    let root = format!("{GADGET}/functions/{function}");
    d.mkdir(&root)?;
    d.set(&format!("{root}/qmult"), qmult)?;
    d.set(
        &format!("{root}/os_desc/interface.{interface}/compatible_id"),
        id,
    )?;
    let desc = format!("{GADGET}/os_desc");
    d.set(&format!("{desc}/b_vendor_code"), "0x01")?;
    d.set(&format!("{desc}/qw_sign"), "MSFT100")?;
    d.set(&format!("{desc}/use"), "1")?;
    let link = format!("{desc}/c.1");
    if !d.exists(&link) {
        d.symlink(CONFIG, &link)?;
    }
    Ok(())
}

pub fn apply_usb_mode(d: &dyn Device, mode: UsbMode) -> Result<()> {
    ensure!(
        mode == UsbMode::Charging || !powerbank_online(d),
        "请先关闭充电宝模式"
    );
    unbind(d)?;
    // 主机 xHCI 需要完整的 SuperSpeed 断开窗口。
    d.delay(Duration::from_millis(650));
    let (product, function, net) = match mode {
        UsbMode::Charging => return Ok(()),
        UsbMode::Auto => ("0x1408", "ncm.0", "ncm0"),
        UsbMode::Rndis => ("0x1403", "rndis.rndis", "rndis0"),
        UsbMode::Debug => {
            // usb_op=0 会触发原厂 Flash Protect。
            d.set(USB_OP, "1")?;
            let function = if d.exists(&format!("{GADGET}/functions/gsi.rndis")) {
                "gsi.rndis"
            } else {
                "rndis.rndis"
            };
            ("0x1404", function, "rndis0")
        }
    };
    for name in d.list(CONFIG) {
        let path = format!("{CONFIG}/{name}");
        if name.starts_with('f') && d.read_link(&path).is_some() {
            d.unlink(&path)?;
        }
    }
    for (key, value) in [
        ("max_speed", "super-speed-plus"),
        ("bcdUSB", "0x0210"),
        ("idVendor", "0x19d2"),
        ("idProduct", product),
        ("bcdDevice", "0x0519"),
    ] {
        d.set(&format!("{GADGET}/{key}"), value)?;
    }
    match function {
        "ncm.0" => ethernet(d, function, "ncm", "32", "WINNCM")?,
        "rndis.rndis" => ethernet(d, function, "rndis", "20", "RNDIS")?,
        _ => {}
    }
    d.symlink(
        &format!("{GADGET}/functions/{function}"),
        &format!("{CONFIG}/f1"),
    )?;
    if mode == UsbMode::Debug {
        d.symlink(
            &format!("{GADGET}/functions/ffs.adb"),
            &format!("{CONFIG}/f2"),
        )?;
    }
    d.set(UDC, "a600000.dwc3")?;
    bridge(d, net)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mock::Fake,
        power::{battery, reset},
    };
    use UsbMode::*;

    #[test]
    fn sink_sampling_never_reads_the_powerbank_attached_node() {
        struct Sink;
        impl Device for Sink {
            fn read(&self, path: &str) -> Option<String> {
                assert!(!path.ends_with("powerbank_zte/attached"));
                match path {
                    ROLE => Some("source [sink]\n".into()),
                    "/sys/class/power/zte_power/type-c_zte/typec_cc_orientation_mbb" => {
                        Some("2".into())
                    }
                    "/sys/class/power_supply/battery/cycle_count" => Some("357\n".into()),
                    _ => None,
                }
            }
        }
        let b = battery(&Sink, None);
        assert_eq!(b.cycle_count, Some(357));
        assert!(b.typec_attached);
        assert_eq!(b.typec_power_role, TypecPowerRole::Sink);
    }

    #[test]
    fn attachment_signals_roles_and_swaps() {
        let d = Fake::default();
        d.put(ROLE, "source [sink]");
        let b = battery(&d, None);
        assert!(!b.typec_attached);
        assert_eq!(b.typec_power_role, TypecPowerRole::None);
        assert_eq!(
            swap_typec_power_role(&d, true, Some(75), Some(34500))
                .unwrap_err()
                .to_string(),
            "当前未连接 Type-C 设备"
        );
        d.put(ROLE, "[source] sink");
        assert_eq!(battery(&d, None).typec_power_role, TypecPowerRole::Source);
        swap_typec_power_role(&d, false, Some(0), Some(55555)).unwrap();
        d.put("/sys/class/typec/port0/port0-partner", "");
        d.put(ROLE, "unknown");
        assert_eq!(battery(&d, None).typec_power_role, TypecPowerRole::Unknown);
        swap_typec_power_role(&d, true, Some(16), Some(52999)).unwrap();
        assert_eq!(d.take(), ["power_role=sink", "power_role=source"]);
    }

    #[test]
    fn reverse_power_checks_precede_all_hardware_changes() {
        let d = Fake::default();
        d.put(ROLE, "source [sink]");
        d.put("/sys/class/power_supply/usb/online", "1");
        d.put(POWERBANK[0], "0");
        for (pct, temp, reason) in [
            (Some(15), Some(32000), "电量过低（≤15%），禁止反向供电"),
            (Some(80), Some(53000), "电池温度过高，禁止反向供电"),
            (None, Some(32000), "无法读取电量，禁止反向供电"),
            (Some(80), None, "无法读取电池温度，禁止反向供电"),
        ] {
            for result in [
                swap_typec_power_role(&d, true, pct, temp),
                set_powerbank(&d, true, pct, temp),
            ] {
                assert_eq!(result.unwrap_err().to_string(), reason);
            }
        }
        assert!(d.take().is_empty());
    }

    #[test]
    fn powerbank_detaches_before_boost_and_resets_through_either_alias() {
        for path in POWERBANK {
            let d = Fake::default();
            d.put(path, "0");
            d.put(UDC, "a600000.dwc3");
            d.put("/sys/class/net/usb0", "");
            set_powerbank(&d, true, Some(16), Some(52999)).unwrap();
            assert_eq!(
                d.take(),
                [
                    "ip link set usb0 down",
                    "ip link set usb0 nomaster",
                    "UDC=",
                    "online_mbb=1"
                ]
            );
            assert!(battery(&d, None).powerbank_enabled);
            for mode in [Auto, Rndis, Debug] {
                assert_eq!(
                    apply_usb_mode(&d, mode).unwrap_err().to_string(),
                    "请先关闭充电宝模式"
                );
            }
            assert!(d.take().is_empty());
            apply_usb_mode(&d, Charging).unwrap();
            set_powerbank(&d, false, None, None).unwrap();
            assert_eq!(d.number(path), Some(0));
            d.put(path, "1");
            reset(&d).unwrap();
            assert_eq!(d.number(path), Some(0));
        }
    }

    #[test]
    fn detect_modes_and_attachment_independently() {
        let d = Fake::default();
        assert_eq!(detect_usb_mode(&d), (false, None));
        d.put(UDC, "a600000.dwc3\n");
        let state = "/sys/class/udc/a600000.dwc3/state";
        d.put(state, "not attached\n");
        for (function, expected) in [
            ("ecm.ecm", Auto),
            ("ncm.0", Auto),
            ("rndis.rndis", Rndis),
            ("gsi.rndis", Rndis),
        ] {
            d.put(
                &format!("{CONFIG}/f1"),
                &format!("../../functions/{function}"),
            );
            assert_eq!(detect_usb_mode(&d), (false, Some(expected)));
        }
        d.put(&format!("{CONFIG}/f2"), "ffs.adb");
        d.put(state, "configured\n");
        assert_eq!(detect_usb_mode(&d), (true, Some(Debug)));
        d.put(state, "not attached");
        d.put("/sys/class/power_supply/usb/online", "1");
        assert_eq!(detect_usb_mode(&d), (true, Some(Debug)));
        d.put(UDC, "\n");
        assert_eq!(detect_usb_mode(&d), (false, Some(Charging)));
    }

    #[test]
    fn switch_all_modes_with_xhci_disconnect_descriptors_and_bridge() {
        let d = Fake::default();
        d.put(UDC, "a600000.dwc3");
        d.put(&format!("{CONFIG}/f9"), "../../functions/ffs.adb");
        d.put(&format!("{CONFIG}/MaxPower"), "250");
        for iface in ["ncm0", "usb0", "rndis0"] {
            d.put(&format!("/sys/class/net/{iface}"), "");
        }
        for (mode, pid, function, net) in [
            (Auto, "0x1408", "ncm.0", "ncm0"),
            (Rndis, "0x1403", "rndis.rndis", "rndis0"),
            (Debug, "0x1404", "rndis.rndis", "rndis0"),
            (Debug, "0x1404", "gsi.rndis", "rndis0"),
        ] {
            if function == "gsi.rndis" {
                d.put(&format!("{GADGET}/functions/gsi.rndis"), "");
            }
            apply_usb_mode(&d, mode).unwrap();
            assert_eq!(detect_usb_mode(&d).1, Some(mode));
            let log = d.take();
            assert_eq!(
                &log[..8],
                [
                    "ip link set usb0 down",
                    "ip link set usb0 nomaster",
                    "ip link set ncm0 down",
                    "ip link set ncm0 nomaster",
                    "ip link set rndis0 down",
                    "ip link set rndis0 nomaster",
                    "UDC=",
                    "delay 650ms",
                ]
            );
            assert!(log.ends_with(&[
                "UDC=a600000.dwc3".into(),
                format!("ip link set {net} up"),
                format!("ip link set {net} master br-lan")
            ]));
            assert!(!log.iter().any(|l| l == "usb_op=0"));
            assert!(log.contains(&format!("idProduct={pid}")));
            assert!(log.contains(&"idVendor=0x19d2".into()));
            assert_eq!(
                d.read_link(&format!("{CONFIG}/f1")),
                Some(format!("{GADGET}/functions/{function}"))
            );
            assert_eq!(d.number(&format!("{CONFIG}/MaxPower")), Some(250));
            assert!(!d.exists(&format!("{CONFIG}/f9")));
            if mode == Debug {
                assert_eq!(d.number(USB_OP), Some(1));
                assert_eq!(
                    d.read_link(&format!("{CONFIG}/f2")),
                    Some(format!("{GADGET}/functions/ffs.adb"))
                );
            } else {
                assert!(log.contains(&if mode == Auto { "qmult=32" } else { "qmult=20" }.into()));
                assert!(log.contains(
                    &if mode == Auto {
                        "compatible_id=WINNCM"
                    } else {
                        "compatible_id=RNDIS"
                    }
                    .into()
                ));
            }
        }
        apply_usb_mode(&d, Charging).unwrap();
        assert_eq!(detect_usb_mode(&d), (false, Some(Charging)));
        assert!(d.take().ends_with(&["UDC=".into(), "delay 650ms".into()]));
    }
}
