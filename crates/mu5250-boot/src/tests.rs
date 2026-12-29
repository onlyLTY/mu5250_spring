use super::*;
use crate::{decide::decide, launch::launch, state::write};
use mu5250_proto::{config::BootMode, AppConfig};
use std::{io::Read, net::TcpListener, os::unix::net::UnixListener, thread};
use tempfile::TempDir;

fn put(path: impl AsRef<Path>, value: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}

fn script(path: impl AsRef<Path>, body: &str) {
    let path = path.as_ref();
    put(path, &format!("#!/bin/sh\n{body}\n"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fixture() -> (TempDir, BootPaths) {
    let dir = tempfile::Builder::new()
        .prefix("b31 ")
        .tempdir_in("/tmp")
        .unwrap();
    let mut p = BootPaths::under(dir.path());
    p.health_addr.set_port(0);
    for dir in [
        "/etc/rc.d",
        "/tmp/mu5250",
        "/var/run",
        "/data/mu5250_spring/state",
    ] {
        fs::create_dir_all(p.path(dir)).unwrap();
    }
    for bin in ["mu5250-boot", "mu5250d"] {
        script(p.bin(bin), "exit 0");
    }
    (dir, p)
}

fn wait_for(condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(4), "等待模拟进程超时");
        thread::sleep(Duration::from_millis(20));
    }
}

fn finish_splash(p: &BootPaths) {
    let pid: i32 = text(p.tmp("bootsplash.pid")).parse().unwrap();
    // SAFETY: 回收本用例中一次性脚本的子进程。
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
}

#[test]
fn disable_precedes_gpio_but_both_restore_modem_recovery() {
    let (_dir, p) = fixture();
    let dload = p.path("/sys/module/qcom_dload_mode/parameters/download_mode");
    put(&dload, "1");
    let mss = p.path("/sys/class/remoteproc/remoteproc3");
    let other = p.path("/sys/class/remoteproc/remoteproc0");
    put(mss.join("name"), "4080000.remoteproc-mss\n");
    put(other.join("name"), "adsp");
    for rp in [&mss, &other] {
        put(rp.join("recovery"), "disabled");
    }
    p.set_mode(BootMode::Custom, false).unwrap();
    put(p.state("boot_fail_count"), "1");
    put(
        p.path("/sys/kernel/debug/gpio"),
        " gpio-93   (rst-key) in   lo IRQ\n",
    );
    put(p.base("DISABLE"), "");
    assert_eq!(decide(&p, false).unwrap().reason, "DISABLE");
    assert_eq!(text(dload), "0");
    assert_eq!(text(mss.join("recovery")), "enabled");
    assert_eq!(text(other.join("recovery")), "disabled");
    assert_eq!(text(p.state("boot_mode")), "persistent");
    fs::remove_file(p.base("DISABLE")).unwrap();
    assert_eq!(decide(&p, false).unwrap().reason, "gpio-93");
    assert_eq!(text(p.tmp("boot-decision")), "stock");
    assert_eq!(text(p.state("boot_mode")), "stock");
    assert_eq!(p.failures().unwrap(), 0);
    assert_eq!(p.config().unwrap().boot.mode, BootMode::Stock);
}

#[test]
fn reset_requires_gpio93_input_low_on_the_same_line() {
    let (_dir, p) = fixture();
    p.set_mode(BootMode::Custom, false).unwrap();
    let gpio = p.path("/sys/kernel/debug/gpio");
    for released in [
        " gpio91  : in  low  func0 2mA pull down\n gpio93  : in  high func0 2mA pull up\n",
        "gpio930 : in low\ngpio93 : out low\ngpio-93 (rst-key) in hi",
        "gpio93 : in high pull low\ngpio-93 (rst-key) in\nlo",
    ] {
        put(&gpio, released);
        assert_eq!(decide(&p, true).unwrap().mode, "custom", "{released}");
    }
    for pressed in [
        " gpio93  : in  low  func0 2mA pull up",
        "gpio93: in lo",
        "gpio-93 (rst-key) in lo IRQ",
        "gpio-93 (rst-key) in low IRQ",
    ] {
        put(&gpio, pressed);
        assert_eq!(decide(&p, true).unwrap().reason, "gpio-93", "{pressed}");
    }
}

#[test]
fn stock_missing_binaries_and_invalid_config_fail_closed() {
    let (_dir, p) = fixture();
    assert_eq!(decide(&p, false).unwrap().mode, "stock");
    p.set_mode(BootMode::Once, true).unwrap();
    for bin in ["mu5250-boot", "mu5250d"] {
        fs::remove_file(p.bin(bin)).unwrap();
        assert_eq!(decide(&p, false).unwrap().reason, format!("missing_{bin}"));
        put(p.bin(bin), "x");
        assert_eq!(decide(&p, false).unwrap().mode, "stock");
        script(p.bin(bin), "exit 0");
    }
    put(p.base("config.toml"), "[boot]\nstrike_limit=0");
    assert_eq!(decide(&p, false).unwrap().mode, "stock");
    assert_eq!(text(p.state("boot_mode")), "once");
}

#[test]
fn once_is_durable_before_splash_and_dry_run_has_no_side_effects() {
    let (_dir, p) = fixture();
    p.set_mode(BootMode::Once, true).unwrap();
    let gpio = p.path("/sys/kernel/debug/gpio");
    put(gpio, "gpio-930 (wrong) in lo\ngpio-93 (rst-key) in hi\n");
    let dload = p.path("/sys/module/qcom_dload_mode/parameters/download_mode");
    put(&dload, "1");
    let seen = p.tmp("seen");
    script(
        p.bin("mu5250-ui"),
        &format!(
            "echo \"$1\" \"$(cat '{}')\" \"$(cat '{}')\" > '{}'",
            p.state("boot_mode").display(),
            p.tmp("boot-decision").display(),
            seen.display()
        ),
    );
    assert_eq!(decide(&p, true).unwrap().mode, "custom");
    assert_eq!(text(&dload), "1");
    assert_eq!(text(p.state("boot_mode")), "once");
    assert!(!p.tmp("boot-decision").exists() && !seen.exists());
    assert_eq!(decide(&p, false).unwrap().mode, "custom");
    finish_splash(&p);
    assert_eq!(text(seen), "--bootsplash stock custom");
    assert_eq!(text(p.tmp("boot-stage")), "0|Initializing");
    assert_eq!(p.config().unwrap().boot.mode, BootMode::Stock);
    assert_eq!(decide(&p, false).unwrap().mode, "stock");
}

#[test]
fn state_write_failure_never_publishes_custom() {
    let (_dir, p) = fixture();
    p.set_mode(BootMode::Custom, false).unwrap();
    fs::create_dir(p.state("last_boot_status")).unwrap();
    assert_eq!(decide(&p, false).unwrap().mode, "stock");
    assert_eq!(text(p.tmp("boot-decision")), "stock");
    assert!(!p.tmp("bootsplash.pid").exists());
    assert_eq!(p.failures().unwrap(), 1);
}

#[test]
fn persistent_consumes_before_attempt_and_trips_on_next_boot() {
    for limit in [1, 2, 3] {
        let (_dir, p) = fixture();
        let mut config = AppConfig::default();
        config.boot.strike_limit = limit;
        config.save(p.base("config.toml")).unwrap();
        p.set_mode(BootMode::Custom, false).unwrap();
        for attempt in 1..=limit {
            assert_eq!(decide(&p, false).unwrap().mode, "custom");
            assert_eq!(p.failures().unwrap(), u32::from(attempt));
            assert_eq!(text(p.state("boot_mode")), "persistent");
        }
        assert_eq!(decide(&p, true).unwrap().mode, "stock");
        assert_eq!(p.failures().unwrap(), u32::from(limit));
        assert_eq!(decide(&p, false).unwrap().mode, "stock");
        assert_eq!(p.failures().unwrap(), 0);
        assert_eq!(text(p.state("boot_mode")), "stock");
    }
}

#[test]
fn charging_does_not_spend_a_boot_or_strike() {
    for (node, value) in [
        ("event_power_on_event", "2"),
        ("boot", "0x2"),
        ("boot", "2"),
        ("", ""),
    ] {
        for mode in [BootMode::Once, BootMode::Custom] {
            let (_dir, p) = fixture();
            p.set_mode(mode, false).unwrap();
            put(p.state("boot_fail_count"), "1");
            let marker = p.state("poweroff_charger_once");
            if node.is_empty() {
                put(&marker, "1");
            } else {
                put(p.path("/sys/class/power/zte_power").join(node), value);
            }
            script(
                p.bin("mu5250-ui"),
                &format!("echo \"$1\" > '{}'", p.tmp("ui").display()),
            );
            assert_eq!(decide(&p, true).unwrap().reason, "OFF_MODE_CHARGER");
            assert_eq!(marker.exists(), node.is_empty());
            assert_eq!(decide(&p, false).unwrap().mode, "custom");
            finish_splash(&p);
            assert!(!marker.exists());
            assert_eq!(text(p.tmp("ui")), "--charger");
            assert_eq!(text(p.tmp("offmode-charger")), state::name(mode));
            assert_eq!(text(p.state("boot_mode")), state::name(mode));
            assert_eq!(p.failures().unwrap(), 1);
        }
    }
}

#[test]
fn charge_gate_poweron_and_poweroff() {
    for on in [false, true] {
        for mode in [BootMode::Once, BootMode::Custom] {
            let (_dir, p) = fixture();
            p.set_mode(mode, false).unwrap();
            put(p.tmp("boot-decision"), "custom");
            put(p.tmp("offmode-charger"), state::name(mode));
            let gov = p.path("/sys/devices/system/cpu/cpufreq/policy0/scaling_governor");
            put(&gov, "schedutil");
            let udc = p.path("/sys/kernel/config/usb_gadget/g1/UDC");
            put(&udc, "usb");
            put(udc.with_file_name("max_speed"), "");
            put(udc.with_file_name("bcdUSB"), "");
            put(p.path("/sys/class/udc/usb"), "");
            put(
                p.tmp(if on {
                    "charger-poweron"
                } else {
                    "charger-poweroff"
                }),
                "1",
            );
            if on {
                // 模拟守护进程早退，以便观察实际消费后的状态。
                assert!(launch(&p).unwrap_err().to_string().contains("exited early"));
                assert_eq!(text(&gov), "schedutil");
                assert_eq!(text(&udc), "usb");
                assert!(!p.tmp("offmode-charger").exists());
                assert_eq!(p.failures().unwrap(), u32::from(mode == BootMode::Custom));
                if mode == BootMode::Once {
                    assert_eq!(text(p.state("boot_mode")), "stock");
                }
            } else {
                launch(&p).unwrap();
                assert_eq!(text(&gov), "powersave");
                assert_eq!(text(&udc), "");
                assert_eq!(text(p.state("boot_mode")), state::name(mode));
                assert_eq!(p.failures().unwrap(), 0);
            }
        }
    }
}

#[test]
fn proc_tcp_parses_local_listening_port_only() {
    let input = " sl local_address rem_address st\n 0: 0100007F:0016 00000000:0000 0A\n 1: 00000000:0016 00000000:0000 01\n 2: 00000000:0050 00000000:0016 0A\n 3: 00000000000000000000000000000000:01bb 00000000:0000 0a\n invalid\n";
    assert_eq!(
        watchdog::listening_ports(input).collect::<Vec<_>>(),
        [22, 80, 443]
    );
}

#[test]
fn ports_combines_available_tcp_tables() {
    let (_dir, p) = fixture();
    assert!(watchdog::ports(&p).is_empty());

    put(
        p.path("/proc/net/tcp6"),
        " 0: 00000000000000000000000000000000:01BB 00000000:0000 0A",
    );
    assert_eq!(watchdog::ports(&p), [443].into());

    put(
        p.path("/proc/net/tcp"),
        " sl local_address rem_address st\n\
         0: 00000000:0016 00000000:0000 0A\n\
         1: 0100007F:0050 0100007F:01BB 01\n\
         2: 0100007F:0016 00000000:0000 0A\n",
    );
    assert_eq!(watchdog::ports(&p), [22, 443].into());
}

#[test]
fn installer_and_shell_dispatch_preserve_stock() {
    let (_dir, p) = fixture();
    let rc = p.path("/etc/rc.common");
    let orig = p.path("/etc/rc.common.stock");
    let log = p.tmp("rc-log");
    let calls = p.tmp("calls");
    let stock = format!("echo \"${{1##*/}} $2\" >> '{}'\nexit 0\n", log.display());
    put(&rc, &stock);
    rc_common::enable(&p).unwrap();
    rc_common::enable(&p).unwrap();
    assert_eq!(fs::read_to_string(&orig).unwrap(), stock);
    assert!(rc_common::installed(&p));
    assert_eq!(text(p.state("boot_mode")), "once");
    assert!(p.state("promote_on_healthy").exists());
    assert!(Command::new("/bin/sh")
        .arg("-n")
        .arg(&rc)
        .status()
        .unwrap()
        .success());
    script(
        p.bin("mu5250-boot"),
        &format!(
            "echo \"$1\" >> '{}'\nif [ \"$1\" = decide-boot ]; then echo custom > '{}'; fi",
            calls.display(),
            p.tmp("boot-decision").display()
        ),
    );
    let invoke = |name: &str, action: &str, bypass: bool| {
        assert!(Command::new("/bin/sh")
            .arg(&rc)
            .args([&format!("/etc/rc.d/{name}"), action])
            .env("MU5250_STOCK_FALLBACK", if bypass { "1" } else { "0" })
            .status()
            .unwrap()
            .success());
    };
    let pass = [
        "S02rpmb.init",
        "S03usb",
        "S04drivers",
        "S05qrng.init",
        "S05tz_log.init",
        "S06smcinvoke.init",
        "S07qcedev.init",
        "S07sfsconfig.init",
        "S09boot",
        "S09qseecomd.init",
        "S09ssgtzd.init",
        "S10adbd.init",
        "adbd.init",
        "S10wlan-cnss.init",
        "S11sysctl",
        "S12rmtstorage.init",
        "S15init-mss.init",
        "S16proxy_vote.init",
        "S20reboot-daemon.init",
        "S50qwesd.init",
    ];
    for name in pass {
        invoke(name, "boot", false);
    }
    for name in ["S01other", "S05bad", "S50qwesd.init.extra", "S99wifi"] {
        invoke(name, "boot", false);
    }
    invoke("S98postboot.init", "boot", false);
    wait_for(|| text(&calls).contains("launch"));
    assert_eq!(text(&calls), "decide-boot\nlaunch");
    assert_eq!(
        text(p.tmp("skipped-rcd")),
        "/etc/rc.d/S01other\n/etc/rc.d/S05bad\n/etc/rc.d/S50qwesd.init.extra\n/etc/rc.d/S99wifi"
    );
    assert_eq!(
        text(&log),
        pass.into_iter()
            .chain(["S98postboot.init"])
            .map(|n| format!("{n} boot"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    invoke("S55manual", "start", false);
    invoke("S99wifi", "boot", true);
    write(&p.tmp("boot-decision"), "stock").unwrap();
    invoke("S99other", "boot", false);
    fs::remove_file(p.tmp("boot-decision")).unwrap();
    script(p.bin("mu5250-boot"), "exit 1");
    invoke("S56missing", "boot", false);
    assert_eq!(text(p.tmp("boot-decision")), "stock");
    assert!(text(&log).ends_with("S55manual start\nS99wifi boot\nS99other boot\nS56missing boot"));
    p.disable().unwrap();
    rc_common::uninstall(&p).unwrap();
    rc_common::uninstall(&p).unwrap();
    assert_eq!(fs::read_to_string(rc).unwrap(), stock);
    assert_eq!(fs::read_to_string(orig).unwrap(), stock);
    assert!(!p.base("DISABLE").exists());
    assert_eq!(text(p.state("boot_mode")), "stock");
}

#[test]
fn backup_must_be_a_valid_original() {
    let (_dir, p) = fixture();
    let rc = p.path("/etc/rc.common");
    let orig = p.path("/etc/rc.common.stock");
    put(&rc, &rc_common::render(&p));
    assert!(rc_common::enable(&p).is_err());
    assert!(rc_common::uninstall(&p).is_err());
    assert!(!orig.exists());
    put(&orig, &rc_common::render(&p));
    assert!(rc_common::uninstall(&p).is_err());
    assert!(rc_common::enable(&p).is_err());
    assert_eq!(fs::read_to_string(&orig).unwrap(), rc_common::render(&p));
}

#[test]
fn migrate_factory_wifi_once_with_special_characters() {
    let (_dir, p) = fixture();
    let conf = p.path("/data/vendor/wifi/hostapd-wlan2.conf");
    put(
        &conf,
        "ssid=热点#= 1\nwpa_passphrase=\\a'$\"1234\nchannel=44\n",
    );
    state::init_config(&p).unwrap();
    put(&conf, "ssid=changed");
    state::init_config(&p).unwrap();
    let wifi = p.config().unwrap().wifi;
    assert_eq!(wifi.ssid, "热点#= 1");
    assert_eq!(wifi.passphrase.unwrap().expose(), "\\a'$\"1234");
    assert_eq!(wifi.channel, 44);
    assert_eq!(
        p.base("config.toml")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

fn serve(p: &mut BootPaths, status: u16) -> thread::JoinHandle<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    p.health_addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let expected = b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        let mut request = vec![0; expected.len()];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(&request, expected);
        write!(stream, "HTTP/1.1 {status} OK\r\nContent-Length: 0\r\n\r\n").unwrap();
    })
}

#[test]
fn healthy_trial_promotes_confirms_slot_and_handles_manual_switch() {
    let (_dir, mut p) = fixture();
    let mut config = AppConfig::default();
    config.lan.address = [10, 5, 4, 3].into();
    config.boot.watchdog_secs = 3;
    config.save(p.base("config.toml")).unwrap();
    p.set_mode(BootMode::Once, true).unwrap();
    put(p.state("boot_fail_count"), "1");
    script(p.bin("mu5250d"), "exec sleep 30");
    assert_eq!(decide(&p, false).unwrap().mode, "custom");
    let socket = UnixListener::bind(p.socket()).unwrap();
    script(
        p.bin("mu5250-ui"),
        &format!("echo \"$*\" > '{}'; exec sleep 30", p.tmp("ui").display()),
    );
    let ab = p.tmp("abctl");
    script(
        p.path("/sbin/abctl"),
        &format!("echo \"$1\" >> '{}'; echo _b", ab.display()),
    );
    script(
        p.path("/sbin/ip"),
        "echo '3: br-lan inet 10.5.4.3/24 scope global br-lan'",
    );
    put(
        p.path("/proc/net/tcp6"),
        " 0: 00000000000000000000000000000000:0016 00000000:0000 0A",
    );
    let http = serve(&mut p, 200);
    let launch_paths = p.clone();
    let task = thread::spawn(move || launch(&launch_paths));
    wait_for(|| task.is_finished() || text(p.state("boot_mode")) == "persistent");
    assert!(
        !task.is_finished(),
        "{}",
        text(p.state("last_rollback_report.log"))
    );
    assert_eq!(text(ab), "--boot_slot\n--set_success");
    assert_eq!(p.config().unwrap().boot.mode, BootMode::Custom);
    assert!(text(p.state("last_boot_status")).starts_with("HEALTHY "));
    assert!(!p.state("promote_on_healthy").exists());
    assert_eq!(p.failures().unwrap(), 0);
    wait_for(|| text(p.tmp("ui")).starts_with("--socket "));
    drop(socket);
    put(p.path("/tmp/mu5250/switch-stock"), "1");
    task.join().unwrap().unwrap();
    http.join().unwrap();
    assert!(!p.path("/tmp/mu5250/switch-stock").exists());
    assert_eq!(text(p.state("boot_mode")), "stock");
    assert_eq!(p.config().unwrap().boot.mode, BootMode::Stock);
}

#[test]
fn watchdog_timeout_snapshots_then_cleans_and_replays() {
    let (_dir, mut p) = fixture();
    let mut config = AppConfig::default();
    config.boot.watchdog_secs = 1;
    config.save(p.base("config.toml")).unwrap();
    p.set_mode(BootMode::Once, true).unwrap();
    script(p.bin("mu5250d"), "exec sleep 30");
    assert_eq!(decide(&p, false).unwrap().mode, "custom");
    let cur = p.path("/sys/class/qcom-battery/restrict_cur");
    put(&cur, "0");
    let log = p.tmp("actions");
    script(
        p.path("/sbin/ip"),
        &format!("case \"$*\" in *rmnet_data0*) echo \"ip $*\" >> '{}' ;; *) echo '3: br-lan inet 192.168.0.10/24 scope global br-lan';; esac",log.display()),
    );
    put(
        p.path("/proc/net/tcp"),
        " 0: 00000000:0050 00000000:0016 0A",
    );
    let mounts = p.path("/proc/self/mountinfo");
    put(
        &mounts,
        &mu5250_sys::RAM_TARGETS
            .map(|target| format!("10 1 0:1 /src {target} rw - tmpfs tmpfs rw\n").repeat(2))
            .concat(),
    );
    for tool in ["umount", "nft"] {
        script(
            p.path(&format!("/sbin/{tool}")),
            &format!("echo \"{tool} $*\" >> '{}'; if [ {tool} = umount ]; then sed '1d' '{}' > '{}.new'; mv '{}.new' '{}'; fi", log.display(),mounts.display(),mounts.display(),mounts.display(),mounts.display()),
        );
    }
    script(
        p.path("/data/bin/start-dropbear.sh"),
        &format!("echo ssh >> '{}'", log.display()),
    );
    put(p.state("boot.log"), "diagnostic tail\n");
    let mut list = String::new();
    for name in ["S34lan", "S40missing", "S89wifi"] {
        let file = p.path("/etc/rc.d").join(name);
        if name != "S40missing" {
            script(
                &file,
                &format!(
                    "echo \"{name} $1 $MU5250_STOCK_FALLBACK $(cat '{}')\" >> '{}'",
                    cur.display(),
                    log.display()
                ),
            );
        }
        list.push_str(&format!("{}\n", file.display()));
    }
    put(p.tmp("skipped-rcd"), &list);
    let http = serve(&mut p, 503);
    let error = launch(&p).unwrap_err().to_string();
    http.join().unwrap();
    assert!(
        error.contains("watchdog_timeout_1s")
            && error.contains("lan: false")
            && error.contains("http: false")
            && error.contains("ssh: false"),
        "{error}"
    );
    assert_eq!(text(p.tmp("boot-decision")), "stock");
    assert!(!p.state("promote_on_healthy").exists());
    let report = text(p.state("last_rollback_report.log"));
    for value in [
        "diagnostic tail",
        "processes=",
        "timestamp=",
        "192.168.0.10",
        "80",
        &error,
    ] {
        assert!(report.contains(value), "{report}");
    }
    assert_eq!(text(p.state("last_fallback_reason")), error);
    wait_for(|| text(&log).lines().filter(|s| *s == "ssh").count() == 2);
    let events = text(log);
    assert!(events.contains("ip link set dev rmnet_data0 down"));
    assert!(events.find("ip -6 addr flush").unwrap() < events.find("nft delete").unwrap());
    assert_eq!(
        events.matches("umount -l ").count(),
        mu5250_sys::RAM_TARGETS.len() * 2
    );
    for target in mu5250_sys::RAM_TARGETS {
        assert_eq!(events.matches(target).count(), 2);
    }
    assert!(text(mounts).is_empty());
    assert!(
        events.ends_with(
            "nft delete table inet mu5250\n\
             nft delete table ip mu5250\n\
             nft delete table ip6 mu5250\n\
             S34lan boot 1 1000000\nS89wifi boot 1 1000000\nssh"
        ),
        "{events}"
    );
}

#[test]
fn offmode_usb_disconnect_resets_before_poweroff() {
    let (_dir, p) = fixture();
    put(p.tmp("boot-decision"), "custom");
    put(p.tmp("offmode-charger"), "persistent");
    let online = p.path("/sys/class/power_supply/usb/online");
    put(&online, "1");
    let restrict = p.path("/sys/class/qcom-battery/restrict_chg");
    let current = p.path("/sys/class/qcom-battery/restrict_cur");
    put(&restrict, "1");
    put(&current, "0");
    let result = p.tmp("shutdown-limit");
    script(
        p.path("/sbin/poweroff"),
        &format!(
            "cat '{}' '{}' > '{}'",
            restrict.display(),
            current.display(),
            result.display()
        ),
    );
    script(p.bin("mu5250-ui"), "exit 0");
    let paths = p.clone();
    let task = thread::spawn(move || launch(&paths));
    wait_for(|| p.tmp("bootsplash.pid").exists());
    finish_splash(&p);
    let start = Instant::now();
    put(online, "0");
    wait_for(|| result.exists() || task.is_finished());
    assert!(start.elapsed() >= Duration::from_secs(3));
    task.join().unwrap().unwrap();
    assert_eq!(text(result), "0\n1000000");
    assert_eq!(p.failures().unwrap(), 0);
}
