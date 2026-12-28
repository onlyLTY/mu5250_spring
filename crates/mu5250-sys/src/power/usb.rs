use super::{Usb, UDC};
use crate::Device;
use anyhow::{ensure, Context, Result};
use mu5250_proto::{config::UsbMode, telemetry::TypecPowerRole};
use std::time::Duration;

const ROLE: &str = "/sys/class/typec/port0/power_role";
const PARTNER: &str = "/sys/class/typec/port0/port0-partner";
const DATA_ROLE: &str = "/sys/class/typec/port0/data_role";
const USB_ROLE: &str = "/sys/class/usb_role/a600000.ssusb-role-switch/role";
const SSUSB_MODE: &str = "/sys/devices/platform/soc/a600000.ssusb/mode";
const UDC_CLASS: &str = "/sys/class/udc";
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
        || d.exists(PARTNER)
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
        || d.read(&format!("{UDC_CLASS}/{}/state", controller.trim()))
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

fn ifname(d: &dyn Device, root: &str) -> Option<String> {
    let name = d.read(&format!("{root}/ifname"))?;
    let name = name.trim();
    (!name.is_empty() && !name.contains(['(', ')', '/']) && !name.contains(char::is_whitespace))
        .then(|| name.to_owned())
}

fn unbind(d: &dyn Device) -> Result<()> {
    let linked = d
        .list(CONFIG)
        .into_iter()
        .filter(|name| name.starts_with('f'))
        .filter_map(|name| ifname(d, &format!("{CONFIG}/{name}")));
    let mut seen = std::collections::HashSet::new();
    for iface in linked.chain(["usb0", "usb1", "ncm0", "ecm0", "rndis0"].map(String::from)) {
        if seen.insert(iface.clone()) && d.exists(&format!("/sys/class/net/{iface}")) {
            // 驱动可能已注销网口，未入桥时 nomaster 也可能失败。
            let _ = d.run("ip", &["link", "set", &iface, "down"]);
            let _ = d.run("ip", &["link", "set", &iface, "nomaster"]);
        }
    }
    // ConfigFS 对已经解绑的 UDC 再次写空值会返回 ENODEV。
    if d.read(UDC).is_none_or(|s| !s.trim().is_empty()) {
        d.set(UDC, "")?;
    }
    Ok(())
}

fn bridge(d: &dyn Device, function: &str, preferred: &str) -> Result<()> {
    let root = format!("{GADGET}/functions/{function}");
    for attempt in 0..=20 {
        let actual = ifname(d, &root);
        for iface in actual
            .as_deref()
            .into_iter()
            .chain([preferred, "usb0", "usb1", "rndis0", "ncm0"])
        {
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
    anyhow::bail!("未找到 {function} 对应的 USB 网卡")
}

fn reset_os_desc(d: &dyn Device) -> Result<()> {
    let link = format!("{GADGET}/os_desc/c.1");
    if d.read_link(&link).is_some() {
        d.unlink(&link)?;
    }
    let use_desc = format!("{GADGET}/os_desc/use");
    if d.exists(&use_desc) {
        d.set(&use_desc, "0")?;
    }
    Ok(())
}

fn ethernet(d: &dyn Device, function: &str) -> Result<()> {
    let (interface, qmult, id, sub_id, vendor_code) = if function == "ncm.0" {
        ("ncm", "32", "WINNCM", "", "0xbc")
    } else {
        ("rndis", "20", "RNDIS", "5162001", "0xcd")
    };
    let root = format!("{GADGET}/functions/{function}");
    d.mkdir(&root)?;
    let queue = format!("{root}/qmult");
    if d.set(&queue, qmult).is_err() {
        d.rmdir(&root)?;
        d.mkdir(&root)?;
        d.set(&queue, qmult)?;
    }
    if interface == "rndis" {
        for (key, value) in [("class", "ef"), ("subclass", "04"), ("protocol", "01")] {
            let path = format!("{root}/{key}");
            if d.exists(&path) {
                d.set(&path, value)?;
            }
        }
    }
    let iface = format!("{root}/os_desc/interface.{interface}");
    d.set(&format!("{iface}/compatible_id"), id)?;
    let sub = format!("{iface}/sub_compatible_id");
    if d.exists(&sub) {
        d.set(&sub, sub_id)?;
    }
    let desc = format!("{GADGET}/os_desc");
    d.set(&format!("{desc}/b_vendor_code"), vendor_code)?;
    d.set(&format!("{desc}/qw_sign"), "MSFT100")?;
    d.set(&format!("{desc}/use"), "1")?;
    d.symlink(CONFIG, &format!("{desc}/c.1"))
}

fn adbd_ready(d: &dyn Device) -> bool {
    d.exists("/dev/usb-ffs/adb/ep0")
        && d.list("/proc").into_iter().any(|pid| {
            !pid.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && d.read(&format!("/proc/{pid}/comm"))
                    .is_some_and(|name| name.trim() == "adbd")
        })
}

fn adbd_command(d: &dyn Device) -> Option<&'static str> {
    // adbd 常驻后台，必须断开它继承的 Command::output 管道。
    if d.exists("/etc/launch_adbd") {
        Some(
            "pkill adbd >/dev/null 2>&1 || true; /etc/launch_adbd start </dev/null >/dev/null 2>&1",
        )
    } else if d.exists("/etc/init.d/adbd.init") {
        Some("/etc/init.d/adbd.init restart </dev/null >/dev/null 2>&1")
    } else {
        None
    }
}

fn ensure_adbd(d: &dyn Device, force_restart: bool) {
    let Some(command) = adbd_command(d) else {
        return;
    };
    if !force_restart && adbd_ready(d) {
        return;
    }
    if let Err(e) = d.run("sh", &["-c", command]) {
        tracing::warn!("启动 adbd 失败，{e:#}");
    }
    for _ in 0..15 {
        d.delay(Duration::from_millis(100));
        if adbd_ready(d) {
            return;
        }
    }
    tracing::warn!("等待 adbd 和 FunctionFS ep0 超时，继续尝试绑定 UDC");
}

fn resolve_udc(d: &dyn Device) -> Result<String> {
    let in_host = d.read(USB_ROLE).as_deref().map(str::trim) == Some("host")
        || d.read(SSUSB_MODE).as_deref().map(str::trim) == Some("host");
    if !in_host {
        if let Some(controller) = d.list(UDC_CLASS).into_iter().next() {
            return Ok(controller);
        }
        if !d.exists(UDC_CLASS) {
            // 精简测试设备可能未模拟 UDC 类目录。
            return Ok("a600000.dwc3".into());
        }
    }

    // Host 模式会注销 UDC，切换数据角色后等待内核重新注册。
    if d.exists(PARTNER) && d.exists(DATA_ROLE) {
        let _ = d.set(DATA_ROLE, "device");
    }
    if d.exists(USB_ROLE) {
        let _ = d.set(USB_ROLE, "device");
    }
    for _ in 0..20 {
        d.delay(Duration::from_millis(100));
        if let Some(controller) = d.list(UDC_CLASS).into_iter().next() {
            return Ok(controller);
        }
    }
    anyhow::bail!("当前 USB 处于主机 (OTG) 模式，未检测到可用设备控制器，请先断开 OTG 外设后重试")
}

fn clear_config(d: &dyn Device) -> Result<()> {
    for name in d.list(CONFIG) {
        let path = format!("{CONFIG}/{name}");
        if name.starts_with('f') && d.read_link(&path).is_some() {
            d.unlink(&path)?;
        }
    }
    reset_os_desc(d)
}

fn configfs_conflict(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error),
        Some(libc::EINVAL | libc::EEXIST | libc::EBUSY)
    )
}

pub fn apply_usb_mode(d: &dyn Device, mode: UsbMode) -> Result<()> {
    match apply_usb_mode_once(d, mode) {
        Err(e) if configfs_conflict(&e) => {
            // Q6 启动时原厂 usb_composition 可能在清理后重建 f1..f8 并绑定 UDC。
            tracing::warn!("USB 配置冲突，400 毫秒后重新解绑并配置，{e:#}");
            d.delay(Duration::from_millis(400));
            apply_usb_mode_once(d, mode)
        }
        result => result,
    }
}

fn apply_usb_mode_once(d: &dyn Device, mode: UsbMode) -> Result<()> {
    ensure!(
        mode == UsbMode::Charging || !powerbank_online(d),
        "请先关闭充电宝模式"
    );
    unbind(d)?;
    // 主机 xHCI 需要完整的 SuperSpeed 断开窗口。
    d.delay(Duration::from_millis(650));
    let (product, mut function, net) = match mode {
        UsbMode::Charging => return Ok(()),
        UsbMode::Auto => ("0x1408", "ncm.0", "ncm0"),
        UsbMode::Rndis => ("0x1403", "rndis.rndis", "rndis0"),
        UsbMode::Debug => {
            // usb_op=0 会触发原厂 Flash Protect。
            if d.exists(USB_OP) && d.read(USB_OP).is_none_or(|value| value.trim() != "1") {
                d.set(USB_OP, "1")?;
            }
            ("0x1404", "rndis.rndis", "rndis0")
        }
    };
    clear_config(d)?;
    // 旧软件网卡即使已经解绑也会占用 usb0。
    for old in ["ncm.0", "ecm.ecm", "rndis.rndis"] {
        if old != function {
            let _ = d.rmdir(&format!("{GADGET}/functions/{old}"));
        }
    }
    let (class, subclass, protocol) = if mode == UsbMode::Auto {
        ("0x00", "0x00", "0x00")
    } else {
        ("0xef", "0x02", "0x01")
    };
    for (key, value) in [
        ("max_speed", "super-speed-plus"),
        ("bcdUSB", "0x0210"),
        ("idVendor", "0x19d2"),
        ("idProduct", product),
        ("bcdDevice", "0x0519"),
        ("bDeviceClass", class),
        ("bDeviceSubClass", subclass),
        ("bDeviceProtocol", protocol),
    ] {
        d.set(&format!("{GADGET}/{key}"), value)?;
    }
    if let Err(e) = ethernet(d, function) {
        if mode != UsbMode::Debug || !d.exists(&format!("{GADGET}/functions/gsi.rndis")) {
            return Err(e);
        }
        tracing::warn!("软件 RNDIS 初始化失败，改用 gsi.rndis，{e:#}");
        reset_os_desc(d)?;
        let _ = d.rmdir(&format!("{GADGET}/functions/{function}"));
        function = "gsi.rndis";
    }
    d.symlink(
        &format!("{GADGET}/functions/{function}"),
        &format!("{CONFIG}/f1"),
    )?;
    if mode == UsbMode::Debug {
        let adb = format!("{GADGET}/functions/ffs.adb");
        if !d.exists(&adb) {
            let _ = d.mkdir(&adb);
            ensure!(d.exists(&adb), "未找到 ADB 功能节点 ffs.adb");
        }
        ensure_adbd(d, false);
        d.symlink(&adb, &format!("{CONFIG}/f2"))?;
    }
    let controller = resolve_udc(d)?;
    if let Err(e) = d.set(UDC, &controller) {
        if configfs_conflict(&e) || mode != UsbMode::Debug || adbd_command(d).is_none() {
            return Err(e);
        }
        // 即使 ep0 文件存在，adbd 也可能尚未写入 FunctionFS 描述符。
        tracing::warn!("绑定 UDC 失败，重启 adbd 后重试，{e:#}");
        ensure_adbd(d, true);
        d.set(UDC, &controller)?;
    }
    if let Err(e) = bridge(d, function, net) {
        if mode != UsbMode::Debug {
            return Err(e);
        }
        // 未插主机时 GSI 网卡可能尚未出现，保留已绑定的 ADB。
        tracing::warn!("ADB 已绑定，USB 网卡桥接失败，{e:#}");
    }
    Ok(())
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
        d.put(PARTNER, "");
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
        d.put(USB_OP, "0");
        d.put(&format!("{GADGET}/functions/gsi.rndis"), "");
        d.put(&format!("{CONFIG}/f9"), "../../functions/ffs.adb");
        d.put(&format!("{CONFIG}/MaxPower"), "250");
        for iface in ["ncm0", "usb0", "rndis0"] {
            d.put(&format!("/sys/class/net/{iface}"), "");
        }
        for (mode, pid, function, net) in [
            (Auto, "0x1408", "ncm.0", "ncm0"),
            (Rndis, "0x1403", "rndis.rndis", "rndis0"),
            (Debug, "0x1404", "rndis.rndis", "rndis0"),
        ] {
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

    #[test]
    fn auto_to_debug_replaces_os_descriptors_and_uses_the_actual_interface() {
        let d = Fake::default();
        let ncm = format!("{GADGET}/functions/ncm.0");
        let rndis = format!("{GADGET}/functions/rndis.rndis");
        let os_link = format!("{GADGET}/os_desc/c.1");
        d.put("/sys/class/net/usb0", "");
        d.put("/sys/class/udc/test.dwc3/state", "configured");
        d.put(
            &format!("{ncm}/os_desc/interface.ncm/sub_compatible_id"),
            "old",
        );
        apply_usb_mode(&d, Auto).unwrap();
        let log = d.take();
        for value in [
            "bDeviceClass=0x00",
            "bDeviceSubClass=0x00",
            "bDeviceProtocol=0x00",
            "sub_compatible_id=",
            "b_vendor_code=0xbc",
        ] {
            assert!(log.contains(&value.into()));
        }
        d.put("/sys/class/net/usb1", "");
        d.put("/sys/class/net/rndis0", "");
        d.put(&format!("{rndis}/ifname"), "usb1\n");
        for attr in [
            "class",
            "subclass",
            "protocol",
            "os_desc/interface.rndis/sub_compatible_id",
        ] {
            d.put(&format!("{rndis}/{attr}"), "");
        }
        apply_usb_mode(&d, Debug).unwrap();
        let log = d.take();
        let unlink = log
            .iter()
            .position(|l| l == &format!("unlink {os_link}"))
            .unwrap();
        assert_eq!(log[unlink - 1], format!("unlink {CONFIG}/f1"));
        assert_eq!(log[unlink + 1], "use=0");
        assert_eq!(log[unlink + 2], format!("rmdir {ncm}"));
        assert!(!d.exists(&ncm));
        assert!(!d.exists(&format!("{ncm}/qmult")));
        assert_eq!(d.read_link(&os_link).as_deref(), Some(CONFIG));
        assert_eq!(d.number(&format!("{GADGET}/os_desc/use")), Some(1));
        for value in [
            "bDeviceClass=0xef",
            "bDeviceSubClass=0x02",
            "bDeviceProtocol=0x01",
            "class=ef",
            "subclass=04",
            "protocol=01",
            "qmult=20",
            "compatible_id=RNDIS",
            "sub_compatible_id=5162001",
            "b_vendor_code=0xcd",
        ] {
            assert!(log.contains(&value.into()), "{value}");
        }
        assert_eq!(d.read_link(&format!("{CONFIG}/f1")), Some(rndis));
        assert_eq!(
            d.read_link(&format!("{CONFIG}/f2")),
            Some(format!("{GADGET}/functions/ffs.adb"))
        );
        assert!(d.exists(&format!("{GADGET}/functions/ffs.adb")));
        assert_eq!(detect_usb_mode(&d), (true, Some(Debug)));
        assert!(log.ends_with(&[
            "UDC=test.dwc3".into(),
            "ip link set usb1 up".into(),
            "ip link set usb1 master br-lan".into()
        ]));
    }

    #[test]
    fn debug_rebuilds_config_once_after_stock_usb_script_recreates_links() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RacingDevice {
            d: Fake,
            attempts: AtomicUsize,
            persistent: bool,
        }
        impl Device for RacingDevice {
            fn read(&self, path: &str) -> Option<String> {
                self.d.read(path)
            }
            fn list(&self, path: &str) -> Vec<String> {
                self.d.list(path)
            }
            fn write(&self, path: &str, value: &str) -> Result<()> {
                self.d.write(path, value)
            }
            fn mkdir(&self, path: &str) -> Result<()> {
                self.d.mkdir(path)
            }
            fn unlink(&self, path: &str) -> Result<()> {
                self.d.unlink(path)
            }
            fn symlink(&self, target: &str, path: &str) -> Result<()> {
                if path == format!("{CONFIG}/f2") {
                    assert!(!self.exists(path));
                    if self.attempts.fetch_add(1, Ordering::Relaxed) == 0 || self.persistent {
                        self.d.put(path, "../../functions/ffs.diag");
                        self.d
                            .put(&format!("{CONFIG}/f6"), "../../functions/ffs.adb");
                        self.d.put(UDC, "stock.dwc3");
                        return Err(std::io::Error::from_raw_os_error(libc::EINVAL))
                            .with_context(|| path.to_owned());
                    }
                }
                self.d.symlink(target, path)
            }
            fn run(&self, program: &str, args: &[&str]) -> Result<String> {
                self.d.run(program, args)
            }
            fn delay(&self, duration: Duration) {
                self.d.delay(duration);
            }
        }

        for persistent in [false, true] {
            let device = RacingDevice {
                d: Fake::default(),
                attempts: AtomicUsize::new(0),
                persistent,
            };
            let d = &device.d;
            d.put(UDC, "");
            d.put("/sys/class/net/usb0", "");
            let result = apply_usb_mode(&device, Debug);
            assert_eq!(device.attempts.load(Ordering::Relaxed), 2);
            let log = d.take();
            assert_eq!(log.iter().filter(|l| *l == "delay 400ms").count(), 1);
            assert_eq!(log.iter().filter(|l| *l == "UDC=").count(), 1);
            for link in ["f1", "f2", "f6"] {
                assert!(log.contains(&format!("unlink {CONFIG}/{link}")));
            }
            assert!(log.contains(&format!("unlink {GADGET}/os_desc/c.1")));
            if persistent {
                assert!(configfs_conflict(&result.unwrap_err()));
                continue;
            }
            result.unwrap();
            assert!(!d.exists(&format!("{CONFIG}/f6")));
            for (link, function) in [("f1", "rndis.rndis"), ("f2", "ffs.adb")] {
                assert_eq!(
                    d.read_link(&format!("{CONFIG}/{link}")),
                    Some(format!("{GADGET}/functions/{function}"))
                );
            }
            assert_eq!(d.read(UDC).unwrap().trim(), "a600000.dwc3");
        }
    }

    #[test]
    fn debug_retries_configfs_bind_conflict_before_restarting_adbd() {
        for errno in [libc::EBUSY, libc::EEXIST, libc::EINVAL] {
            let d = Fake::default();
            d.put(UDC, "");
            d.put("/etc/launch_adbd", "");
            d.put("/proc/123/comm", "adbd");
            d.put("/dev/usb-ffs/adb/ep0", "");
            d.put("/sys/class/net/usb0", "");
            d.fail_next_write(UDC, errno);
            apply_usb_mode(&d, Debug).unwrap();
            let log = d.take();
            assert_eq!(log.iter().filter(|l| *l == "delay 400ms").count(), 1);
            assert!(!log.iter().any(|line| line.starts_with("sh ")));
            assert_eq!(detect_usb_mode(&d).1, Some(Debug));
        }
    }

    #[test]
    fn debug_switches_host_to_device_and_waits_for_udc_registration() {
        struct SwitchingDevice<'a>(&'a Fake);
        impl Device for SwitchingDevice<'_> {
            fn read(&self, path: &str) -> Option<String> {
                self.0.read(path)
            }
            fn list(&self, path: &str) -> Vec<String> {
                self.0.list(path)
            }
            fn write(&self, path: &str, value: &str) -> Result<()> {
                self.0.write(path, value)
            }
            fn mkdir(&self, path: &str) -> Result<()> {
                self.0.mkdir(path)
            }
            fn symlink(&self, target: &str, path: &str) -> Result<()> {
                self.0.symlink(target, path)
            }
            fn run(&self, program: &str, args: &[&str]) -> Result<String> {
                self.0.run(program, args)
            }
            fn delay(&self, duration: Duration) {
                self.0.delay(duration);
                if self.read(USB_ROLE).as_deref().map(str::trim) == Some("device") {
                    self.0.put("/sys/class/udc/a600000.dwc3", "");
                }
            }
        }

        let d = Fake::default();
        d.put(UDC, "");
        d.put(UDC_CLASS, "");
        d.put(USB_ROLE, "host\n");
        d.put(PARTNER, "");
        d.put(DATA_ROLE, "[host] device");
        d.put("/sys/class/net/usb0", "");
        apply_usb_mode(&SwitchingDevice(&d), Debug).unwrap();
        assert!(d.take().windows(4).any(|events| events
            == [
                "data_role=device",
                "role=device",
                "delay 100ms",
                "UDC=a600000.dwc3"
            ]));
        assert_eq!(detect_usb_mode(&d).1, Some(Debug));
    }

    #[test]
    fn debug_times_out_without_binding_when_udc_stays_empty() {
        for role in ["host", "none"] {
            let d = Fake::default();
            d.put(UDC, "");
            d.put(UDC_CLASS, "");
            d.put(USB_ROLE, role);
            d.put(DATA_ROLE, "[host] device");
            assert_eq!(
                apply_usb_mode(&d, Debug).unwrap_err().to_string(),
                "当前 USB 处于主机 (OTG) 模式，未检测到可用设备控制器，请先断开 OTG 外设后重试"
            );
            let log = d.take();
            assert!(log.iter().any(|l| l == "role=device"));
            assert!(!log.iter().any(|l| l.starts_with("data_role=")));
            assert_eq!(log.iter().filter(|l| *l == "delay 100ms").count(), 20);
            assert!(!log.iter().any(|l| l.starts_with("UDC=")));
        }
    }

    #[test]
    fn ssusb_host_mode_forces_a_role_switch_even_with_a_listed_udc() {
        let d = Fake::default();
        d.put(USB_ROLE, "none");
        d.put(SSUSB_MODE, "host\n");
        d.put(PARTNER, "");
        d.put(DATA_ROLE, "[host] device");
        d.fail_next_write(DATA_ROLE, libc::EBUSY);
        d.put("/sys/class/udc/test.dwc3", "");
        assert_eq!(resolve_udc(&d).unwrap(), "test.dwc3");
        assert_eq!(d.take(), ["data_role=device", "role=device", "delay 100ms"]);
    }

    #[test]
    fn debug_only_restarts_a_running_adbd_after_a_failed_bind() {
        let d = Fake::default();
        d.put(UDC, "");
        d.put("/etc/launch_adbd", "");
        d.put("/etc/init.d/adbd.init", "");
        d.put("/proc/123/comm", "adbd\n");
        d.put("/dev/usb-ffs/adb/ep0", "");
        d.put("/sys/class/net/usb0", "");
        d.fail_next_write(UDC, libc::ENODEV);
        apply_usb_mode(&d, Debug).unwrap();
        let log = d.take();
        let events: Vec<_> = log
            .iter()
            .filter(|s| s.starts_with("UDC=") || s.starts_with("sh "))
            .map(String::as_str)
            .collect();
        assert_eq!(events, [
            "UDC=a600000.dwc3",
            "sh -c pkill adbd >/dev/null 2>&1 || true; /etc/launch_adbd start </dev/null >/dev/null 2>&1",
            "UDC=a600000.dwc3",
        ]);
        assert_eq!(detect_usb_mode(&d).1, Some(Debug));
        apply_usb_mode(&d, Debug).unwrap();
        assert!(!d.take().iter().any(|line| line.starts_with("sh ")));
    }

    #[test]
    fn debug_starts_adbd_when_process_or_ep0_is_missing() {
        let d = Fake::default();
        d.put("/etc/launch_adbd", "");
        d.put("/proc/self/comm", "adbd");
        d.put("/proc/123/comm", "other");
        d.put("/dev/usb-ffs/adb/ep0", "");
        apply_usb_mode(&d, Debug).unwrap();
        let log = d.take();
        let launch = log
            .iter()
            .position(|l| l.contains("/etc/launch_adbd start </dev/null >/dev/null 2>&1"))
            .unwrap();
        assert!(launch < log.iter().position(|l| l == "UDC=a600000.dwc3").unwrap());
        assert_eq!(log.iter().filter(|l| *l == "delay 100ms").count(), 15);

        d.remove("/etc/launch_adbd");
        d.put("/etc/init.d/adbd.init", "");
        d.put("/proc/123/comm", "adbd");
        d.remove("/dev/usb-ffs/adb/ep0");
        d.put("create:sh", "/dev/usb-ffs/adb/ep0");
        apply_usb_mode(&d, Debug).unwrap();
        let log = d.take();
        assert!(
            log.contains(&"sh -c /etc/init.d/adbd.init restart </dev/null >/dev/null 2>&1".into())
        );
        assert_eq!(log.iter().filter(|l| *l == "delay 100ms").count(), 1);
    }

    #[test]
    fn debug_requires_ffs_and_propagates_bind_failure_without_a_launcher() {
        let d = Fake::default();
        d.put(UDC, "");
        let fail = format!("fail:mkdir {GADGET}/functions/ffs.adb");
        d.put(&fail, "");
        assert_eq!(
            apply_usb_mode(&d, Debug).unwrap_err().to_string(),
            "未找到 ADB 功能节点 ffs.adb"
        );
        d.remove(&fail);
        d.fail_next_write(UDC, libc::ENODEV);
        assert!(apply_usb_mode(&d, Debug).is_err());
        assert_eq!(d.take().iter().filter(|l| l.starts_with("UDC=")).count(), 1);
    }

    #[test]
    fn debug_falls_back_to_gsi_and_keeps_adb_bound_without_network() {
        let d = Fake::default();
        let gsi = format!("{GADGET}/functions/gsi.rndis");
        let rndis = format!("{GADGET}/functions/rndis.rndis");
        d.put(&gsi, "");
        d.put(&format!("fail:mkdir {rndis}"), "");
        apply_usb_mode(&d, Debug).unwrap();
        assert_eq!(d.read_link(&format!("{CONFIG}/f1")), Some(gsi));
        assert_eq!(detect_usb_mode(&d).1, Some(Debug));
        d.remove(&format!("fail:mkdir {rndis}"));
        for mode in [Auto, Rndis] {
            assert!(apply_usb_mode(&d, mode)
                .unwrap_err()
                .to_string()
                .contains("未找到"));
        }
    }

    #[test]
    fn debug_skips_missing_or_enabled_usb_op_and_recreates_stale_rndis() {
        let d = Fake::default();
        let rndis = format!("{GADGET}/functions/rndis.rndis");
        d.put("/sys/class/net/usb1", "");
        d.fail_next_write(&format!("{rndis}/qmult"), libc::EBUSY);
        apply_usb_mode(&d, Debug).unwrap();
        assert!(!d.exists(USB_OP));
        d.put(USB_OP, "1\n");
        d.put(&format!("{rndis}/ifname"), "(unnamed)");
        d.put("/sys/class/net/(unnamed)", "");
        apply_usb_mode(&d, Debug).unwrap();
        let log = d.take();
        assert!(!log.iter().any(|l| l.starts_with("usb_op=")));
        assert!(log.contains(&format!("rmdir {rndis}")));
        assert_eq!(log.last().unwrap(), "ip link set usb1 master br-lan");
    }

    #[test]
    fn unbind_deduplicates_linked_interfaces_and_ignores_detach_errors() {
        let d = Fake::default();
        d.put(UDC, "test.dwc3");
        for (link, iface) in [("f1", "usb7"), ("f2", "usb1")] {
            d.put(&format!("{CONFIG}/{link}/ifname"), iface);
            d.put(&format!("/sys/class/net/{iface}"), "");
            d.put(&format!("fail:ip link set {iface} down"), "");
            d.put(&format!("fail:ip link set {iface} nomaster"), "");
        }
        apply_usb_mode(&d, Charging).unwrap();
        let log = d.take();
        for iface in ["usb7", "usb1"] {
            let cmd = format!("ip link set {iface} nomaster");
            assert_eq!(log.iter().filter(|line| *line == &cmd).count(), 1);
        }
        assert!(log.ends_with(&["UDC=".into(), "delay 650ms".into()]));
    }
}
