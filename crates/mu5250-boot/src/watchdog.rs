//! B31 首次就绪检查和回退诊断。单次探测也必须有超时。
use crate::{
    executable, run,
    state::{self, remove, timestamp, write},
    text, BootPaths,
};
use anyhow::{ensure, Result};
use mu5250_proto::config::BootMode;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{Ipv4Addr, TcpStream},
    process::Command,
    time::{Duration, Instant},
};

pub const POLL: Duration = Duration::from_secs(2);

fn listening_port(line: &str) -> Option<u16> {
    let mut fields = line.split_whitespace();
    let local = fields.nth(1)?;
    if !fields.nth(1)?.eq_ignore_ascii_case("0A") {
        return None;
    }
    let (_, port) = local.rsplit_once(':')?;
    if port.len() != 4 {
        return None;
    }
    u16::from_str_radix(port, 16).ok()
}

pub fn listening_ports(table: &str) -> impl Iterator<Item = u16> + '_ {
    table.lines().filter_map(listening_port)
}

pub fn ports(p: &BootPaths) -> BTreeSet<u16> {
    let mut result = BTreeSet::new();
    let mut line = String::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(file) = File::open(p.path(path)) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => result.extend(listening_port(&line)),
            }
        }
    }
    result
}

fn lan(p: &BootPaths, timeout: Duration) -> String {
    run(
        p.system("ip").args([
            "-4", "-o", "addr", "show", "dev", "br-lan", "scope", "global",
        ]),
        timeout,
    )
    .unwrap_or_default()
}

fn http(p: &BootPaths, budget: Duration) -> Result<bool> {
    let deadline = Instant::now() + budget;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut stream = TcpStream::connect_timeout(&p.health_addr, left())?;
    stream.set_write_timeout(Some(left()))?;
    stream
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
    let mut buf = [0; 512];
    let mut end = 0;
    while end < buf.len() {
        stream.set_read_timeout(Some(left()))?;
        let n = stream.read(&mut buf[end..])?;
        if n == 0 {
            break;
        }
        end += n;
        if let Some(pos) = buf[..end].iter().position(|&b| b == b'\n') {
            let mut line = std::str::from_utf8(&buf[..pos])?.split_whitespace();
            return Ok(
                matches!(line.next(), Some("HTTP/1.0" | "HTTP/1.1")) && line.next() == Some("200")
            );
        }
    }
    Ok(false)
}

#[derive(Debug, Default)]
pub struct Health {
    pub daemon: bool,
    pub lan: bool,
    pub ssh: bool,
    pub http: bool,
}

impl Health {
    pub fn probe(p: &BootPaths, daemon: bool, expected: Ipv4Addr, deadline: Instant) -> Self {
        let budget = || {
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(700))
        };
        let address = lan(p, budget());
        let lan = address.lines().any(|line| {
            let mut fields = line.split_whitespace().skip_while(|w| *w != "inet");
            fields
                .nth(1)
                .and_then(|s| s.split_once('/'))
                .and_then(|(addr, _)| addr.parse().ok())
                == Some(expected)
        });
        Self {
            daemon,
            lan,
            ssh: ports(p).contains(&22),
            http: http(p, budget()).unwrap_or(false),
        }
    }
    pub fn ready(&self) -> bool {
        self.daemon && self.lan && self.ssh && self.http
    }
}

pub fn healthy(p: &BootPaths) -> Result<()> {
    let _lock = p.lock_state()?;
    ensure!(!p.path("/tmp/mu5250/switch-stock").exists(), "switch-stock");
    let ab = p.path("/sbin/abctl");
    let timeout = Duration::from_secs(3);
    if executable(&ab)
        && matches!(
            run(Command::new(&ab).arg("--boot_slot"), timeout).as_deref(),
            Ok("_a" | "_b")
        )
    {
        if let Err(e) = run(Command::new(&ab).arg("--set_success"), timeout) {
            eprintln!("A/B 槽位确认失败，{e}");
        }
    }
    write(&p.state("boot_fail_count"), "0")?;
    write(
        &p.state("last_boot_status"),
        &format!("HEALTHY {}", timestamp()),
    )?;
    let promote = p.state("promote_on_healthy");
    if promote.try_exists()? && !p.base("DISABLE").try_exists()? {
        remove(&promote)?;
        p.save_mode(BootMode::Custom)?;
    }
    Ok(())
}

fn tail(p: &BootPaths) -> std::io::Result<String> {
    let mut f = File::open(p.state("boot.log"))?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(16384)))?;
    let mut bytes = Vec::new();
    f.take(16384).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn record_failure(p: &BootPaths, reason: &str, processes: &str) {
    let report = format!(
        "timestamp={}\nreason={reason}\nboot_fail_count={}\nbr-lan={}\nlistening={:?}\nprocesses={processes}\n--- boot.log ---\n{}",
        timestamp(), text(p.state("boot_fail_count")), lan(p, Duration::from_secs(1)), ports(p),
        tail(p).unwrap_or_default()
    );
    // 闪存空间不足时也必须继续执行每项恢复操作。
    let _lock = p.lock_state().ok();
    for result in [
        state::atomic(
            &p.state("last_rollback_report.log"),
            report.as_bytes(),
            0o600,
            true,
        ),
        remove(&p.state("promote_on_healthy")),
        write(&p.state("last_fallback_reason"), reason),
        write(
            &p.state("last_boot_status"),
            &format!("FALLBACK_TO_STOCK {} {reason}", timestamp()),
        ),
    ] {
        if let Err(e) = result {
            eprintln!("回退记录写入失败，{e}");
        }
    }
    // boot.log 仍由其它进程持有，连同其尚未刷盘的尾部一并同步。
    let _ = run(&mut p.system("sync"), Duration::from_secs(3));
}
