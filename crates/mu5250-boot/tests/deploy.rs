//! 在临时目录执行完整的部署脚本，传输、健康探测和设备端进程均在本机模拟。
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    process::Command,
};

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn deploy(transport: &[&str]) {
    let dir = tempfile::Builder::new()
        .prefix("deploy")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path();
    let device = root.join("device");
    let mock = root.join(".cargo/bin");
    for path in [&mock, &root.join("scripts"), &root.join("dist")] {
        fs::create_dir_all(path).unwrap();
    }
    let deploy = root.join("scripts/deploy.sh");
    let body = include_str!("../../../scripts/deploy.sh")
        .replace("/data/mu5250_spring", device.to_str().unwrap())
        .replace(
            "/tmp/.mu5250-monitor-",
            &format!("{}/.mu5250-monitor-", root.display()),
        );
    fs::write(&deploy, body).unwrap();
    script(
        &mock.join("ssh"),
        r#"
        if [ "$1" = -T ]; then shift; fi
        test "$1" = root@mock
        shift
        case "$*" in 'sh -s'|'cat > '*) exec sh -c "$*";; *) exit 1;; esac
    "#,
    );
    script(
        &mock.join("adb"),
        r#"
        test "$1 $2" = "-s serial-1"
        shift 2
        case "$1" in
            shell) shift; test "$1" != "-T"; exec sh -c "$*" ;;
            push) cp "$2" "$3" ;;
            *) exit 1 ;;
        esac
    "#,
    );
    script(
        &mock.join("file"),
        "echo 'ELF ARM aarch64 statically linked'",
    );
    script(&mock.join("sync"), "exit 0");
    script(&mock.join("wget"), "exit 1");
    script(
        &mock.join("curl"),
        r#"
        test "$4" = http://127.0.0.1:18080/api/health
        if [ -f state/probed ]; then
            echo '{"ok":true,"mode":"monitor"}'
        else
            touch state/probed
            echo '{"ok":true,"mode":"takeover"}'
        fi
    "#,
    );
    let _socket = UnixListener::bind(root.join("mock.sock")).unwrap();
    script(
        &root.join("dist/mu5250d"),
        r#"
        test "$1 $2" = "--mode monitor"
        test "$5" = --socket
        trap 'sleep 0.1; touch state/stopped; exit 0' TERM
        echo "$6" > state/socket
        mv "$HOME/mock.sock" "$6"
        while [ -S "$6" ]; do sleep 0.1; done
    "#,
    );
    script(
        &root.join("dist/mu5250-bootctl"),
        "test \"$1\" = init-config && touch config.toml",
    );
    for name in [
        "mu5250-ui",
        "mu5250-ctl",
        "mu5250-qmi-cli",
        "mu5250-boot",
        "libmu5250_ipacm_shim.so",
    ] {
        fs::write(root.join("dist").join(name), b"\x7fELF\0\xff\n").unwrap();
    }

    let out = Command::new("/bin/sh")
        .arg(deploy)
        .args(transport)
        .args(["--skip-build", "--monitor"])
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(r#"{"ok":true,"mode":"monitor"}"#));
    assert!(device.join("state/stopped").exists());
    let socket = fs::read_to_string(device.join("state/socket")).unwrap();
    assert!(!Path::new(socket.trim()).exists());
    for file in fs::read_dir(root.join("dist")).unwrap() {
        let src = file.unwrap().path();
        let dest = device
            .join(if src.ends_with("libmu5250_ipacm_shim.so") {
                "lib"
            } else {
                "bin"
            })
            .join(src.file_name().unwrap());
        assert_eq!(fs::read(&dest).unwrap(), fs::read(src).unwrap());
        assert!(!dest.with_added_extension("tmp").exists());
    }
}

#[test]
fn monitor_over_dropbear() {
    deploy(&["--host", "root@mock"]);
}

#[test]
fn monitor_over_adb() {
    deploy(&["--adb", "serial-1"]);
}
