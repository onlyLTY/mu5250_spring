use crate::{Device, Services};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::{valid_mac, WifiBand, WifiBandwidth, WifiConfig},
    telemetry::{WifiClient, WifiTelemetry},
    SecretString,
};
use std::{collections::HashMap, fmt::Write, net::Ipv6Addr, time::Duration};

#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) mod ctrl;
mod probe;
pub use probe::HostnameResolver;

const INI: &str = "/etc/misc/wifi/WCNSS_qcom_cfg.ini";
const RAM_INI: &str = "/tmp/mu5250/WCNSS_qcom_cfg.ini";
const CONF: &str = "/tmp/mu5250/hostapd.conf";
const CONTROL: &str = "/tmp/mu5250/hostapd";
const DENY: &str = "/tmp/mu5250/hostapd.deny";
const WLAN0: &str = "/sys/class/net/wlan0";
const QDF_LOG: &str = "/sys/module/wlan/parameters/qdf_log_dump_at_kernel_enable";
const WLAN_MODULES: [&str; 3] = [
    "/lib/modules/5.15-perf/extra/wlan.ko",
    "/lib/modules/5.15.194-perf/extra/wlan.ko",
    "/lib/modules/wlan.ko",
];

pub fn wcnss(text: &str) -> String {
    let mut out = String::new();
    let mut inserted = false;
    for line in text.lines() {
        if matches!(
            line.split('=').next().map(str::trim),
            Some("gIPAConfig" | "TSOEnable")
        ) {
            continue;
        }
        if !inserted && line.trim() == "END" {
            out.push_str("gIPAConfig=0x6d\nTSOEnable=0\n");
            inserted = true
        }
        let _ = writeln!(out, "{line}");
    }
    if !inserted {
        out.push_str("gIPAConfig=0x6d\nTSOEnable=0\n")
    }
    out
}
pub fn prepare(d: &dyn Device, s: &mut Services) -> Result<()> {
    if !s.mounted(d, INI) {
        let base = d.read(INI).context("缺少 WCNSS 原厂配置")?;
        d.save(RAM_INI, wcnss(&base).as_bytes())?;
        s.bind(d, RAM_INI, INI)?;
    }
    Ok(())
}

fn interface(band: WifiBand) -> &'static str {
    match band {
        WifiBand::Ghz5 => "wlan2",
        WifiBand::Ghz2_4 => "wlan0",
    }
}

/// iw 会把非 ASCII 的 SSID 字节输出为 \xNN。
fn iw_ssid(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        if let [b'\\', b'x', hi, lo, suffix @ ..] = rest {
            if let (Some(h), Some(l)) = (char::from(*hi).to_digit(16), char::from(*lo).to_digit(16))
            {
                bytes.push((h * 16 + l) as u8);
                rest = suffix;
                continue;
            }
        }
        bytes.push(first);
        rest = tail;
    }
    String::from_utf8(bytes).unwrap_or_else(|_| s.to_owned())
}

/// B31 双频同时开启时优先显示 wlan2。全程只读，不能调用会修改网桥和发射功率的 AccessPoint::status。
pub fn stock_status(d: &dyn Device) -> WifiTelemetry {
    for band in [WifiBand::Ghz5, WifiBand::Ghz2_4] {
        let iface = interface(band);
        let state = d.read(&format!("/sys/class/net/{iface}/operstate"));
        let state = state.as_deref().map(str::trim);
        if !matches!(state, Some("up" | "unknown") | None) {
            continue;
        }
        let info = d.run("iw", &["dev", iface, "info"]).unwrap_or_default();
        let field = |key: &str| info.lines().find_map(|line| line.trim().strip_prefix(key));
        let ssid = field("ssid ").filter(|s| !s.is_empty()).map(iw_ssid);
        if field("type ").is_some_and(|t| t != "AP") || (state != Some("up") && ssid.is_none()) {
            continue;
        }
        let channel_info = field("channel ").unwrap_or_default();
        let channel = channel_info
            .split_ascii_whitespace()
            .next()
            .and_then(|v| v.parse().ok());
        let bandwidth = channel_info.split_once("width:").and_then(|(_, width)| {
            match width.split_ascii_whitespace().next()? {
                "20" => Some(WifiBandwidth::Eht20),
                "40" => Some(WifiBandwidth::Eht40),
                "80" => Some(WifiBandwidth::Eht80),
                "160" => Some(WifiBandwidth::Eht160),
                _ => None,
            }
        });
        let vendor = d
            .read(&format!("/data/vendor/wifi/hostapd-{iface}.conf"))
            .unwrap_or_default();
        let option = |key: &str| {
            vendor
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .filter(|s| !s.is_empty())
        };
        let ssid = ssid.or_else(|| option("ssid=").map(str::to_owned));
        let blacklist = option("deny_mac_file=")
            .and_then(|path| d.read(path.trim()))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_ascii_whitespace().next())
            .filter(|mac| valid_mac(mac))
            .map(str::to_ascii_lowercase)
            .collect();
        let stations = d
            .run("iw", &["dev", iface, "station", "dump"])
            .unwrap_or_default();
        return WifiTelemetry {
            enabled: true,
            ssid,
            band: Some(band),
            channel,
            bandwidth,
            blacklist,
            clients: clients_with_ipv6_map(
                &stations,
                &d.read("/tmp/dhcp.leases").unwrap_or_default(),
                &d.read("/proc/net/arp").unwrap_or_default(),
                &lan_ipv6_neighbors(d),
            ),
        };
    }
    WifiTelemetry::default()
}

#[derive(Default, Debug)]
pub struct Factory {
    pub ssid: Option<String>,
    pub key: Option<SecretString>,
    pub mac: Option<String>,
    pub country: Option<String>,
}
fn unquote(s: &str) -> &str {
    s.trim().trim_matches(['\'', '"'])
}
impl Factory {
    pub fn read(d: &dyn Device, band: WifiBand) -> Self {
        let name = interface(band);
        let mut f = Self::default();
        let uci = d.read("/etc/config/wireless").unwrap_or_default();
        let mut matching = false;
        for line in uci.lines().map(str::trim) {
            if let Some(section) = line.strip_prefix("config ") {
                let iface = section.starts_with("wifi-iface ");
                matching = iface
                    && if band == WifiBand::Ghz5 {
                        section.contains("main_5g")
                    } else {
                        section.contains("main_2g") || section.contains("main_2.4g")
                    };
            }
            if let Some((k, v)) = line
                .strip_prefix("option ")
                .and_then(|s| s.split_once(char::is_whitespace))
            {
                let v = unquote(v);
                if k == "country" && v.len() == 2 && v.bytes().all(|b| b.is_ascii_uppercase()) {
                    f.country = Some(v.into())
                }
                if !matching {
                    continue;
                }
                match k {
                    "ssid" => f.ssid = Some(v.into()),
                    "key" | "wpa_passphrase" if (8..=63).contains(&v.len()) => {
                        f.key = Some(v.into())
                    }
                    "macaddr" if valid_mac(v) => f.mac = Some(v.into()),
                    _ => {}
                }
            }
        }
        let vendor = d
            .read(&format!("/data/vendor/wifi/hostapd-{name}.conf"))
            .unwrap_or_default();
        for (k, v) in vendor
            .lines()
            .filter_map(|line| line.trim().split_once('='))
        {
            match k {
                "ssid" if f.ssid.is_none() => f.ssid = Some(v.into()),
                "wpa_passphrase" if f.key.is_none() => f.key = Some(v.into()),
                "bssid" if f.mac.is_none() && valid_mac(v) => f.mac = Some(v.into()),
                "country_code"
                    if f.country.is_none()
                        && v.len() == 2
                        && v.bytes().all(|b| b.is_ascii_uppercase()) =>
                {
                    f.country = Some(v.into())
                }
                _ => {}
            }
        }
        if f.mac.is_none() {
            f.mac = d
                .read(&format!("/sys/class/net/{name}/address"))
                .map(|s| s.trim().to_owned())
                .filter(|s| valid_mac(s))
        }
        f
    }
    pub fn migrate(&self, cfg: &mut WifiConfig) {
        if cfg.passphrase.is_none() {
            if cfg.ssid == WifiConfig::default().ssid {
                if let Some(s) = &self.ssid {
                    cfg.ssid.clone_from(s)
                }
            }
            cfg.passphrase = self.key.clone();
        }
    }
}

pub fn hostapd(cfg: &WifiConfig, cc: &str) -> Result<String> {
    use WifiBandwidth::*;
    cfg.validate()?;
    ensure!(
        cc.len() == 2 && cc.bytes().all(|b| b.is_ascii_uppercase()),
        "无效监管域"
    );
    let password = cfg
        .passphrase
        .as_ref()
        .context("缺少 Wi-Fi 口令，请先设置或迁移原厂凭据")?
        .expose();
    let ch = cfg.channel;
    let mut out=format!("interface={}\ndriver=nl80211\nbridge=br-lan\nctrl_interface={CONTROL}\nssid={}\nutf8_ssid=1\ncountry_code={cc}\nieee80211d=1\nchannel={ch}\nwmm_enabled=1\nauth_algs=1\ndtim_period=1\nsend_probe_response=0\nieee80211n=1\nieee80211ac=1\nieee80211ax=1\nieee80211be=1\n",interface(cfg.band),cfg.ssid);
    writeln!(out, "macaddr_acl=0\ndeny_mac_file={DENY}")?;
    let plus = if cfg.band == WifiBand::Ghz2_4 {
        ensure!(ch <= if cc == "US" { 11 } else { 13 }, "信道超出监管域");
        out.push_str("hw_mode=g\n");
        ch < 7
    } else {
        let base = match ch {
            36..=64 => 36,
            100..=144 => 100,
            149..=165 => 149,
            _ => anyhow::bail!("无效的 5 GHz 信道"),
        };
        ensure!(
            (ch - base).is_multiple_of(4) && (ch != 165 || cfg.bandwidth == Eht20),
            "无效的 5 GHz 信道与带宽组合"
        );
        let (width, center) = match cfg.bandwidth {
            Eht20 => (0, ch),
            Eht40 => (0, base + ((ch - base) / 8) * 8 + 2),
            Eht80 => (1, base + ((ch - base) / 16) * 16 + 6),
            Eht160 => {
                ensure!(
                    matches!(ch,36..=64|100..=128),
                    "EHT160 需要信道 36–64 或 100–128"
                );
                out.push_str("vht_capab=[VHT160][SHORT-GI-80][SHORT-GI-160]\n");
                (2, base + 14)
            }
        };
        out.push_str("hw_mode=a\nieee80211h=1\n");
        for p in ["vht", "he", "eht"] {
            writeln!(
                out,
                "{p}_oper_chwidth={width}\n{p}_oper_centr_freq_seg0_idx={center}"
            )?;
        }
        (ch - base).is_multiple_of(8)
    };
    if cfg.bandwidth == Eht20 {
        out.push_str("ht_capab=[SHORT-GI-20]\n")
    } else {
        writeln!(
            out,
            "ht_capab=[HT40{}][SHORT-GI-20][SHORT-GI-40]",
            if plus { "+" } else { "-" }
        )?
    }
    writeln!(out,"wpa=2\nwpa_key_mgmt=WPA-PSK SAE\nwpa_pairwise=CCMP\nrsn_pairwise=CCMP\nieee80211w=1\nsae_require_mfp=1\nsae_pwe=2\nbeacon_prot=0\nwps_cred_add_sae=1\nwpa_passphrase={password}")?;
    Ok(out)
}

fn wait_for(d: &dyn Device, path: &str, attempts: u32, interval: Duration) -> bool {
    for _ in 0..attempts {
        if d.exists(path) {
            return true;
        }
        d.delay(interval);
    }
    d.exists(path)
}

/// B31 的 S10wlan-cnss.init 只加载 cnss2。返回本次是否已通过模块参数设置国家码。
fn load_driver(d: &dyn Device, cc: &str) -> Result<bool> {
    if d.exists(WLAN0) || d.exists("/sys/module/wlan") {
        return Ok(false);
    }
    if !wait_for(d, "/sys/module/cnss2", 20, Duration::from_millis(500)) {
        tracing::warn!("等待 cnss2 超时，尝试直接加载 wlan.ko");
    }
    let ko = WLAN_MODULES
        .into_iter()
        .find(|path| d.exists(path))
        .context("找不到 wlan.ko")?;
    d.run("insmod", &[ko, &format!("country_code={cc}")])
        .with_context(|| format!("加载 {ko} 失败"))?;
    ensure!(
        wait_for(d, WLAN0, 40, Duration::from_millis(250)),
        "加载 {ko} 后等待 wlan0 超时"
    );
    Ok(true)
}

fn disable_kernel_log(d: &dyn Device) {
    if d.exists(QDF_LOG) {
        let _ = d.set(QDF_LOG, "N");
    }
}

pub fn tune_runtime(d: &dyn Device, iface: &str) {
    disable_kernel_log(d);
    crate::net::tune_queues(d, iface, "e", true);

    // PCIe MSI 中断号随驱动加载动态分配。
    let Some(interrupts) = d.read("/proc/interrupts") else {
        return;
    };
    for line in interrupts.lines() {
        let Some((irq, fields)) = line.split_once(':') else {
            continue;
        };
        let irq = irq.trim();
        if irq.is_empty() || !irq.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // 四个 MSI 共享 qcom,pcie0_msi Bank 0 父中断，统一固定在 CPU1，
        // 与 CPU2 的 GSI 和 CPU0/3 的蜂窝 RPS 隔离。
        if matches!(
            fields.split_ascii_whitespace().next_back(),
            Some("pci0_wlan_grp_dp_0" | "pci0_wlan_ce_2" | "pci0_wlan_ce_3" | "pci0_wlan_ce_7")
        ) {
            let _ = d.set(&format!("/proc/irq/{irq}/smp_affinity_list"), "1");
        }
    }
}

fn set_country(d: &dyn Device, cc: &str, set_by_module: bool) {
    let run = |cmd: &str, args: &[&str]| {
        if let Err(e) = d.run(cmd, args) {
            tracing::warn!("设置国家码 {cc} 时 {cmd} {args:?} 失败，{e:#}");
        }
    };
    run("iw", &["reg", "set", cc]);
    if set_by_module {
        return;
    }
    let reg = d.run("iw", &["reg", "get"]).unwrap_or_default();
    if reg
        .split("phy#")
        .skip(1)
        .any(|s| s.contains(&format!("country {cc}:")))
    {
        return;
    }
    // 私有 COUNTRY ioctl 需要 managed 模式。即便推送失败也要恢复 AP 模式。
    for action in ["down", "nomaster"] {
        run("ip", &["link", "set", "dev", "wlan0", action]);
    }
    run("iw", &["dev", "wlan0", "set", "type", "managed"]);
    run("ip", &["link", "set", "dev", "wlan0", "up"]);
    if let Err(e) = d.country("wlan0", cc) {
        tracing::warn!("wlan0 COUNTRY {cc} 失败，{e:#}");
    }
    d.delay(Duration::from_secs(1));
    run("ip", &["link", "set", "dev", "wlan0", "down"]);
    run("iw", &["dev", "wlan0", "set", "type", "__ap"]);
}

fn try_set_factory_mac(d: &dyn Device, iface: &str, mac: &str) {
    let has_mac = |name: &str| {
        d.read(&format!("/sys/class/net/{name}/address"))
            .is_some_and(|addr| addr.trim().eq_ignore_ascii_case(mac))
    };
    if has_mac(iface) {
        return;
    }
    // B31 的 main_5g 可能填了 wlan0 的地址，驱动已从 wlan_mac.bin 分配独立地址。
    for other in d.list("/sys/class/net") {
        if other.starts_with("wlan") && other != iface && has_mac(&other) {
            tracing::warn!("{iface} 的原厂 MAC {mac} 已由 {other} 使用，保留驱动分配的地址");
            return;
        }
    }
    if let Err(e) = d.run("ip", &["link", "set", "dev", iface, "address", mac]) {
        tracing::warn!("设置 {iface} 的原厂 MAC {mac} 失败，保留当前地址，{e:#}");
    }
}

fn is_ap(d: &dyn Device, iface: &str) -> bool {
    d.run("iw", &["dev", iface, "info"])
        .is_ok_and(|info| info.lines().any(|line| line.trim() == "type AP"))
}

pub fn write_deny_file(d: &dyn Device, list: &[String]) -> Result<()> {
    let mut text = String::new();
    for mac in list {
        ensure!(valid_mac(mac), "无效的 Wi-Fi 客户端 MAC 地址");
        writeln!(text, "{}", mac.to_ascii_lowercase())?;
    }
    d.mkdir("/tmp/mu5250")?;
    d.save(DENY, text.as_bytes())
}

fn set_denied(d: &dyn Device, cfg: &WifiConfig, mac: &str, blocked: bool) -> Result<()> {
    let mut next = cfg.clone();
    next.set_blocked(mac, blocked)?;
    write_deny_file(d, &next.blacklist)?;
    let iface = interface(cfg.band);
    if !cfg.enabled || !d.exists(&format!("{CONTROL}/{iface}")) {
        return Ok(());
    }
    let mac = mac.to_ascii_lowercase();
    let op = if blocked { "ADD_MAC" } else { "DEL_MAC" };
    let reply = d.run(
        "hostapd_cli",
        &["-p", CONTROL, "-i", iface, "deny_acl", op, &mac],
    )?;
    ensure!(reply.trim() == "OK", "hostapd 拒绝更新黑名单，{reply}");
    if blocked {
        // ADD_MAC 可能已让客户端下线，后续两条命令允许找不到该站点。
        for action in ["deauthenticate", "disassociate"] {
            let _ = d.run("hostapd_cli", &["-p", CONTROL, "-i", iface, action, &mac]);
        }
    }
    Ok(())
}

pub fn block_client(d: &dyn Device, cfg: &WifiConfig, mac: &str) -> Result<()> {
    set_denied(d, cfg, mac, true)
}

pub fn unblock_client(d: &dyn Device, cfg: &WifiConfig, mac: &str) -> Result<()> {
    set_denied(d, cfg, mac, false)
}

// ipacm 只为自身有 IPv4 地址的物理 AP 口下发上行 NAT 规则，沿用原厂链路本地地址。
pub(crate) fn ensure_ipa_ipv4(d: &dyn Device, iface: &str) {
    let cidr = match iface {
        "wlan0" => "169.254.30.1/24",
        "wlan1" => "169.254.31.1/24",
        "wlan2" => "169.254.32.1/24",
        "wlan3" => "169.254.33.1/24",
        _ => return,
    };
    if d.exists(&format!("/sys/class/net/{iface}")) {
        let _ = d.run("ip", &["addr", "replace", cidr, "dev", iface]);
    }
}

pub fn start(d: &dyn Device, s: &mut Services, cfg: &WifiConfig) -> Result<()> {
    write_deny_file(d, &cfg.blacklist)?;
    if !cfg.enabled {
        s.stop("hostapd");
        return Ok(());
    }
    let factory = Factory::read(d, cfg.band);
    let cc = factory.country.as_deref().unwrap_or("CN");
    let conf = hostapd(cfg, cc)?;
    prepare(d, s)?;
    let set_by_module = load_driver(d, cc)?;
    disable_kernel_log(d);
    d.mkdir(CONTROL)?;
    d.save(CONF, conf.as_bytes())?;
    let iface = interface(cfg.band);
    s.stop("hostapd");
    set_country(d, cc, set_by_module);
    let created = !d.exists(&format!("/sys/class/net/{iface}"));
    if created {
        let phy = d
            .list("/sys/class/ieee80211")
            .into_iter()
            .next()
            .unwrap_or_else(|| "phy0".into());
        d.run(
            "iw",
            &["phy", &phy, "interface", "add", iface, "type", "__ap"],
        )?;
    }
    for action in ["down", "nomaster"] {
        let _ = d.run("ip", &["link", "set", "dev", iface, action]);
    }
    if let Some(mac) = factory.mac {
        try_set_factory_mac(d, iface, &mac);
    }
    if !created && !is_ap(d, iface) {
        d.run("iw", &["dev", iface, "set", "type", "__ap"])?;
    }
    ensure_ipa_ipv4(d, iface);
    d.remove(&format!("{CONTROL}/{iface}"));
    let exe = if d.exists("/usr/sbin/hostapd") {
        "/usr/sbin/hostapd"
    } else {
        "hostapd"
    };
    s.start(d, "hostapd", exe, &[CONF], &[])
}
fn ipv6_sort_key(ip: Ipv6Addr) -> (u8, String) {
    let seg0 = ip.segments()[0];
    let rank = if (seg0 & 0xe000) == 0x2000 {
        0
    } else if (seg0 & 0xffc0) == 0xfe80 {
        2
    } else {
        1
    };
    (rank, ip.to_string())
}

fn parse_ipv6_neighbors(neigh6: &str) -> HashMap<String, Vec<String>> {
    let mut grouped: HashMap<String, Vec<Ipv6Addr>> = HashMap::new();
    for line in neigh6.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty()
            || tokens
                .iter()
                .any(|t| t.eq_ignore_ascii_case("FAILED") || t.eq_ignore_ascii_case("INCOMPLETE"))
        {
            continue;
        }
        let Ok(ip6) = tokens[0].parse::<Ipv6Addr>() else {
            continue;
        };
        let Some(lladdr_pos) = tokens.iter().position(|t| *t == "lladdr") else {
            continue;
        };
        let Some(mac) = tokens.get(lladdr_pos + 1).copied() else {
            continue;
        };
        if !valid_mac(mac) {
            continue;
        }
        grouped
            .entry(mac.to_ascii_lowercase())
            .or_default()
            .push(ip6);
    }
    sorted_ipv6_neighbors(grouped)
}

fn sorted_ipv6_neighbors(grouped: HashMap<String, Vec<Ipv6Addr>>) -> HashMap<String, Vec<String>> {
    grouped
        .into_iter()
        .map(|(mac, mut addrs)| {
            addrs.sort_by_key(|ip| ipv6_sort_key(*ip));
            addrs.dedup();
            (mac, addrs.into_iter().map(|ip| ip.to_string()).collect())
        })
        .collect()
}

fn lan_ipv6_neighbors(d: &dyn Device) -> HashMap<String, Vec<String>> {
    d.ipv6_neighbors("br-lan").unwrap_or_else(|| {
        parse_ipv6_neighbors(
            &d.run("ip", &["-6", "neigh", "show", "dev", "br-lan"])
                .unwrap_or_default(),
        )
    })
}

pub fn clients(stations: &str, leases: &str, arp: &str) -> Vec<WifiClient> {
    clients_with_ipv6(stations, leases, arp, "")
}

pub fn clients_with_ipv6(stations: &str, leases: &str, arp: &str, neigh6: &str) -> Vec<WifiClient> {
    clients_with_ipv6_map(stations, leases, arp, &parse_ipv6_neighbors(neigh6))
}

fn clients_with_ipv6_map(
    stations: &str,
    leases: &str,
    arp: &str,
    ipv6_by_mac: &HashMap<String, Vec<String>>,
) -> Vec<WifiClient> {
    let mut result: Vec<WifiClient> = vec![];
    for line in stations.lines().map(str::trim) {
        // hostapd_cli all_sta 直接输出 MAC，iw station dump 输出 Station <MAC> (on <iface>)。
        let address = line
            .strip_prefix("Station ")
            .and_then(|s| s.split_ascii_whitespace().next())
            .unwrap_or(line);
        if valid_mac(address) {
            let mac = address.to_lowercase();
            let lease = leases
                .lines()
                .map(|s| s.split_whitespace().collect::<Vec<_>>())
                .find(|f| f.len() >= 4 && f[1].eq_ignore_ascii_case(&mac));
            let hostname = lease
                .as_ref()
                .map(|f| f[3])
                .filter(|s| *s != "*")
                .map(str::to_owned);
            let ipv4 = arp
                .lines()
                .find_map(|s| {
                    let a = s.split_whitespace().collect::<Vec<_>>();
                    if a.len() >= 6
                        && a[5] == "br-lan"
                        && a[2] == "0x2"
                        && a[3].eq_ignore_ascii_case(&mac)
                    {
                        a[0].parse().ok()
                    } else {
                        None
                    }
                })
                .or_else(|| lease.as_ref()?.get(2)?.parse().ok());
            let ipv6 = ipv6_by_mac.get(&mac).cloned().unwrap_or_default();
            result.push(WifiClient {
                mac,
                hostname,
                ipv4,
                ipv6,
                rssi_dbm: None,
                connected_secs: None,
            });
        } else if let Some(c) = result.last_mut() {
            if let Some(s) = line
                .strip_prefix("signal=")
                .or_else(|| line.strip_prefix("signal:"))
            {
                c.rssi_dbm = s
                    .split_ascii_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
            }
            if let Some(s) = line
                .strip_prefix("connected_time=")
                .or_else(|| line.strip_prefix("connected time:"))
            {
                c.connected_secs = s
                    .split_ascii_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
            }
        }
    }
    result
}
#[derive(Default)]
pub struct AccessPoint {
    powered: bool,
}

fn kernel_ap_enabled(d: &dyn Device, iface: &str) -> bool {
    let state = d.read(&format!("/sys/class/net/{iface}/operstate"));
    match state.as_deref().map(str::trim) {
        Some("up") => true,
        Some("unknown") | None => is_ap(d, iface),
        _ => false,
    }
}

impl AccessPoint {
    pub fn status(&mut self, d: &dyn Device, cfg: &WifiConfig) -> WifiTelemetry {
        let iface = interface(cfg.band);
        let cli = |cmd: &str| match d.hostapd_query(CONTROL, iface, cmd) {
            Some(Ok(reply)) => Ok(reply),
            _ => d.run("hostapd_cli", &["-p", CONTROL, "-i", iface, cmd]),
        };
        let status = cfg.enabled.then(|| cli("status").unwrap_or_default());
        let state = status
            .as_deref()
            .and_then(|s| s.lines().find_map(|line| line.strip_prefix("state=")));
        let enabled =
            cfg.enabled && state.map_or_else(|| kernel_ap_enabled(d, iface), |s| s == "ENABLED");
        if !enabled {
            self.powered = false;
            return WifiTelemetry {
                blacklist: cfg.blacklist.clone(),
                ..Default::default()
            };
        }
        if !self.powered {
            let _ = d.run("ip", &["link", "set", "dev", iface, "master", "br-lan"]);
            self.powered = d
                .run("iw", &["dev", iface, "set", "txpower", "fixed", "3000"])
                .or_else(|_| d.run("iw", &["dev", iface, "set", "txpower", "limit", "3000"]))
                .is_ok();
            d.offloads();
            tune_runtime(d, iface);
        }
        let stations = state
            .and_then(|_| cli("all_sta").ok())
            .or_else(|| d.run("iw", &["dev", iface, "station", "dump"]).ok())
            .unwrap_or_default();
        let clients = clients_with_ipv6_map(
            &stations,
            &d.read("/tmp/mu5250/dnsmasq.leases").unwrap_or_default(),
            &d.read("/proc/net/arp").unwrap_or_default(),
            &lan_ipv6_neighbors(d),
        );
        WifiTelemetry {
            enabled,
            ssid: Some(cfg.ssid.clone()),
            band: Some(cfg.band),
            channel: Some(cfg.channel),
            bandwidth: Some(cfg.bandwidth),
            blacklist: cfg.blacklist.clone(),
            clients,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_tunes_rx_queues_and_matches_msi_names_exactly() {
        let d = crate::mock::Fake::default();
        d.put(QDF_LOG, "Y");
        d.put("/sys/class/net/wlan2", "");
        for q in ["rx-4", "rx-2", "tx-0", "rx-0", "rx-3", "rx-1"] {
            d.put(&format!("/sys/class/net/wlan2/queues/{q}/rps_cpus"), "0");
        }
        d.put(
            "/proc/interrupts",
            "          CPU0 CPU1 CPU2 CPU3
              124: 0 1 0 0 PCI-MSI 0 Edge pci0_wlan_grp_dp_0
               87: 0 0 0 3 PCI-MSI 1 Edge pci0_wlan_ce_7
              256: 0 5 0 0 PCI-MSI 2 Edge pci0_wlan_ce_2
              301: 0 0 0 8 PCI-MSI 3 Edge pci0_wlan_ce_3
              302: 0 0 0 0 PCI-MSI 4 Edge pci0_wlan_ce_20
              303: 0 0 0 0 pci0_wlan_ce_3 other
              IPI0: 0 0 0 0 pci0_wlan_ce_2
                 : 0 0 0 0 pci0_wlan_ce_7",
        );
        for _ in 0..2 {
            tune_runtime(&d, "wlan2");
            assert_eq!(
                d.take(),
                [
                    "qdf_log_dump_at_kernel_enable=N",
                    "tc qdisc replace dev wlan2 root fq_codel",
                    "rps_cpus=e",
                    "rps_cpus=e",
                    "rps_cpus=e",
                    "rps_cpus=e",
                    "rps_cpus=e",
                    "smp_affinity_list=1",
                    "smp_affinity_list=1",
                    "smp_affinity_list=1",
                    "smp_affinity_list=1",
                ]
            );
        }
        for q in 0..5 {
            let path = format!("/sys/class/net/wlan2/queues/rx-{q}/rps_cpus");
            assert_eq!(d.read(&path).as_deref(), Some("e\n"));
        }
        for irq in [124, 87, 256, 301] {
            assert_eq!(
                d.number(&format!("/proc/irq/{irq}/smp_affinity_list")),
                Some(1)
            );
        }
    }

    #[test]
    fn runtime_skips_missing_nodes_and_continues_after_irq_write_failure() {
        let d = crate::mock::Fake::default();
        tune_runtime(&d, "wlan0");
        assert!(d.take().is_empty());
        d.put(
            "/proc/interrupts",
            "8: 0 pci0_wlan_ce_2\n9: 1 pci0_wlan_ce_7",
        );
        d.fail_next_write("/proc/irq/8/smp_affinity_list", 2);
        tune_runtime(&d, "wlan0");
        assert_eq!(d.number("/proc/irq/9/smp_affinity_list"), Some(1));
    }

    #[test]
    fn stock_wifi_prefers_live_wlan2_data_and_only_queries_iw() {
        let d = crate::mock::Fake::default();
        d.put("/sys/class/net/wlan2/operstate", "up\n");
        d.put("/sys/class/net/wlan0/operstate", "up\n");
        d.put(
            "/data/vendor/wifi/hostapd-wlan2.conf",
            "ssid=old\ndeny_mac_file=/tmp/stock.deny",
        );
        d.put("/tmp/stock.deny", "# comment\n02:03:04:AA:BB:CC\n");
        d.put("iw dev wlan2 info", "Interface wlan2\n\tssid \\xe4\\xb8\\xad 5G\n\ttype AP\n\tchannel 149 (5745 MHz), width: 80 MHz, center1: 5775 MHz\n");
        d.put("iw dev wlan2 station dump", "Station 00:11:22:aa:bb:cc (on wlan2)\n\tsignal:\t-58 dBm\n\tconnected time:\t123 seconds\n");
        let wifi = stock_status(&d);
        assert_eq!(wifi.blacklist, ["02:03:04:aa:bb:cc"]);
        assert!(wifi.enabled);
        assert_eq!(wifi.ssid.as_deref(), Some("中 5G"));
        assert_eq!(wifi.band, Some(WifiBand::Ghz5));
        assert_eq!(wifi.channel, Some(149));
        assert_eq!(wifi.bandwidth, Some(WifiBandwidth::Eht80));
        assert_eq!(wifi.clients.len(), 1);
        assert_eq!(wifi.clients[0].connected_secs, Some(123));
        assert_eq!(wifi.clients[0].rssi_dbm, Some(-58));
        assert_eq!(
            d.take(),
            [
                "iw dev wlan2 info",
                "iw dev wlan2 station dump",
                "ip -6 neigh show dev br-lan",
            ]
        );
    }
    #[test]
    fn stock_wifi_skips_managed_interfaces_and_clears_inactive_ap() {
        let d = crate::mock::Fake::default();
        d.put("/sys/class/net/wlan2/operstate", "up");
        d.put("iw dev wlan2 info", "type managed\nssid uplink");
        d.put("/sys/class/net/wlan0/operstate", "unknown");
        d.put(
            "iw dev wlan0 info",
            "type AP\nssid B31\nchannel 6 (2437 MHz), width: 20 MHz",
        );
        let wifi = stock_status(&d);
        assert_eq!(wifi.ssid.as_deref(), Some("B31"));
        assert_eq!(wifi.band, Some(WifiBand::Ghz2_4));
        assert_eq!(wifi.channel, Some(6));
        assert_eq!(wifi.bandwidth, Some(WifiBandwidth::Eht20));
        d.put("/sys/class/net/wlan2/operstate", "down");
        d.put("/sys/class/net/wlan0/operstate", "up");
        d.put("fail:iw", "");
        d.put(
            "/data/vendor/wifi/hostapd-wlan0.conf",
            "ssid=B31 2G\nchannel=0\n",
        );
        let wifi = stock_status(&d);
        assert!(wifi.enabled);
        assert_eq!(wifi.ssid.as_deref(), Some("B31 2G"));
        assert!(wifi.channel.is_none() && wifi.bandwidth.is_none());
        d.put("/sys/class/net/wlan0/operstate", "down");
        assert_eq!(stock_status(&d), WifiTelemetry::default());
    }

    #[test]
    fn factory_and_radio() {
        let d = crate::mock::Fake::default();
        d.put("/etc/config/wireless","config wifi-iface 'main_5g'\n option ssid '设备 5G'\n option macaddr 'ab:cd:ef:12:34:56'");
        d.put(
            "/data/vendor/wifi/hostapd-wlan2.conf",
            "wpa_passphrase=wifi-test",
        );
        let mut c = WifiConfig::default();
        let f = Factory::read(&d, c.band);
        f.migrate(&mut c);
        assert_eq!(f.mac.as_deref(), Some("ab:cd:ef:12:34:56"));
        let text = hostapd(&c, "CN").unwrap();
        for v in [
            "ssid=设备 5G",
            "bridge=br-lan",
            "interface=wlan2",
            "eht_oper_centr_freq_seg0_idx=155",
            "wpa_key_mgmt=WPA-PSK SAE",
            "beacon_prot=0",
            "sae_require_mfp=1",
        ] {
            assert!(text.contains(v))
        }
        c.bandwidth = WifiBandwidth::Eht160;
        assert!(hostapd(&c, "CN").is_err());
        c.channel = 36;
        assert!(hostapd(&c, "CN")
            .unwrap()
            .contains("eht_oper_centr_freq_seg0_idx=50"));
        c.band = WifiBand::Ghz2_4;
        c.channel = 11;
        c.bandwidth = WifiBandwidth::Eht40;
        assert!(hostapd(&c, "CN").unwrap().contains("HT40-"));
        assert_eq!(
            wcnss("x=1\ngIPAConfig=0\nTSOEnable=1\nEND\n"),
            "x=1\ngIPAConfig=0x6d\nTSOEnable=0\nEND\n"
        )
    }
    #[test]
    fn cold_boot_mounts_config_before_insmod_and_creates_ap_afterwards() {
        let d = crate::mock::Fake::default();
        let mut s = Services::default();
        d.put(INI, "END\n");
        d.put("/etc/config/wireless", "option country 'JP'");
        d.put("/sys/module/cnss2", "");
        for ko in WLAN_MODULES {
            d.put(ko, "");
        }
        d.put("create:insmod", WLAN0);
        d.put(QDF_LOG, "Y");
        let cfg = WifiConfig {
            passphrase: Some("wifi-test".into()),
            ..Default::default()
        };
        start(&d, &mut s, &cfg).unwrap();
        let log = d.take();
        assert_eq!(log[0], format!("mount --bind {RAM_INI} {INI}"));
        assert_eq!(
            log[1],
            format!("insmod {} country_code=JP", WLAN_MODULES[0])
        );
        assert_eq!(log[2], "qdf_log_dump_at_kernel_enable=N");
        assert!(!log.iter().any(|cmd| cmd.starts_with("delay ")));
        assert!(log[2..]
            .iter()
            .any(|cmd| cmd == "iw phy phy0 interface add wlan2 type __ap"));
        assert!(!log.iter().any(|cmd| cmd == "iw dev wlan2 set type __ap"));
        assert!(log.last().unwrap().starts_with("spawn hostapd "));
        assert!(s.running("hostapd"));
    }

    fn existing_wlan2() -> (crate::mock::Fake, WifiConfig) {
        let d = crate::mock::Fake::default();
        d.put(INI, "END\n");
        d.put(WLAN0, "");
        d.put("iw reg get", "phy#0\ncountry CN:");
        d.put("/sys/class/net/wlan2", "");
        d.put("/sys/class/net/wlan2/address", "5c:4d:bf:a6:a4:64\n");
        d.put("iw dev wlan2 info", "Interface wlan2\n\ttype AP\n");
        d.put(
            "/etc/config/wireless",
            "config wifi-iface 'main_5g'\n option macaddr '5C:4D:BF:AE:A4:64'",
        );
        let cfg = WifiConfig {
            passphrase: Some("wifi-test".into()),
            ..Default::default()
        };
        (d, cfg)
    }

    #[test]
    fn start_sets_ipa_ipv4_after_ap_mode_before_hostapd() {
        for (band, channel, iface, cidr) in [
            (WifiBand::Ghz5, 149, "wlan2", "169.254.32.1/24"),
            (WifiBand::Ghz2_4, 11, "wlan0", "169.254.30.1/24"),
        ] {
            let (d, mut cfg) = existing_wlan2();
            cfg.band = band;
            cfg.channel = channel;
            cfg.bandwidth = WifiBandwidth::Eht20;
            d.put(&format!("iw dev {iface} info"), "type managed\n");
            let ap = format!("iw dev {iface} set type __ap");
            let addr = format!("ip addr replace {cidr} dev {iface}");
            let mut s = Services::default();
            start(&d, &mut s, &cfg).unwrap();
            let log = d.take();
            let mode = log.iter().position(|cmd| cmd == &ap).unwrap();
            let address = log.iter().position(|cmd| cmd == &addr).unwrap();
            assert!(mode < address);
            assert!(log.last().unwrap().starts_with("spawn hostapd "));
        }
    }

    #[test]
    fn rejected_ipa_ipv4_does_not_block_hostapd() {
        let (d, cfg) = existing_wlan2();
        d.put("fail:ip addr replace 169.254.32.1/24 dev wlan2", "");
        let mut s = Services::default();
        start(&d, &mut s, &cfg).unwrap();
        assert!(s.running("hostapd"));
    }

    #[test]
    fn persistent_blacklist_and_live_acl_kick_offline_stations() {
        let (d, mut cfg) = existing_wlan2();
        cfg.blacklist = vec!["01:02:03:AA:bb:CC".into()];
        start(&d, &mut Services::default(), &cfg).unwrap();
        assert!(d
            .read(CONF)
            .unwrap()
            .contains("macaddr_acl=0\ndeny_mac_file=/tmp/mu5250/hostapd.deny\n"));
        assert_eq!(d.read(DENY).unwrap(), "01:02:03:aa:bb:cc\n");
        d.take();
        let cli = "hostapd_cli -p /tmp/mu5250/hostapd -i wlan2";
        d.put("/tmp/mu5250/hostapd/wlan2", "");
        let add = format!("{cli} deny_acl ADD_MAC 00:11:22:aa:bb:cc");
        let del = format!("{cli} deny_acl DEL_MAC 00:11:22:aa:bb:cc");
        let disconnect = format!("{cli} deauthenticate 00:11:22:aa:bb:cc");
        let disassociate = format!("{cli} disassociate 00:11:22:aa:bb:cc");
        d.put(&add, "OK\n");
        d.put(&del, "OK\n");
        d.put(&format!("fail:{disconnect}"), "");
        d.put(&format!("fail:{disassociate}"), "");
        let mac = "00:11:22:AA:BB:cc";
        block_client(&d, &cfg, mac).unwrap();
        assert_eq!(d.take(), [add, disconnect, disassociate]);
        assert_eq!(
            d.read(DENY).unwrap(),
            "01:02:03:aa:bb:cc\n00:11:22:aa:bb:cc\n"
        );
        cfg.set_blocked(mac, true).unwrap();
        cfg.set_blocked(&mac.to_ascii_lowercase(), true).unwrap();
        assert_eq!(cfg.blacklist.len(), 2);
        unblock_client(&d, &cfg, mac).unwrap();
        assert_eq!(d.take(), [del]);
        assert_eq!(d.read(DENY).unwrap(), "01:02:03:aa:bb:cc\n");
        cfg.enabled = false;
        assert_eq!(
            AccessPoint::default().status(&d, &cfg).blacklist,
            cfg.blacklist
        );
        block_client(&d, &cfg, mac).unwrap();
        assert!(block_client(&d, &cfg, "00:00:00:00:00:00").is_err());
        assert!(d.take().is_empty());
    }

    #[test]
    fn factory_mac_conflicting_with_wlan0_keeps_driver_address() {
        let (d, cfg) = existing_wlan2();
        d.put("/sys/class/net/wlan0/address", "5c:4d:bf:ae:a4:64\n");
        let mut s = Services::default();
        start(&d, &mut s, &cfg).unwrap();
        assert!(!d
            .take()
            .iter()
            .any(|cmd| cmd.starts_with("ip link set dev wlan2 address ")));
        assert!(s.running("hostapd"));
    }

    #[test]
    fn rejected_factory_mac_does_not_block_hostapd() {
        let (d, cfg) = existing_wlan2();
        d.put("/sys/class/net/br-lan/address", "5c:4d:bf:ae:a4:64\n");
        let set_mac = "ip link set dev wlan2 address 5C:4D:BF:AE:A4:64";
        d.put(&format!("fail:{set_mac}"), "");
        let mut s = Services::default();
        start(&d, &mut s, &cfg).unwrap();
        assert!(d.take().iter().any(|cmd| cmd == set_mac));
        assert!(s.running("hostapd"));
    }

    #[test]
    fn existing_ap_with_matching_mac_needs_no_reconfiguration() {
        let (d, cfg) = existing_wlan2();
        d.put("/sys/class/net/wlan2/address", "5c:4d:bf:ae:a4:64\n");
        let mut s = Services::default();
        start(&d, &mut s, &cfg).unwrap();
        let log = d.take();
        assert!(!log
            .iter()
            .any(|cmd| cmd.starts_with("ip link set dev wlan2 address ")));
        assert!(log.iter().any(|cmd| cmd == "iw dev wlan2 info"));
        assert!(!log.iter().any(|cmd| cmd == "iw dev wlan2 set type __ap"));
        assert!(s.running("hostapd"));
    }

    #[test]
    fn existing_managed_interface_must_switch_to_ap() {
        let (d, cfg) = existing_wlan2();
        d.put("iw dev wlan2 info", "Interface wlan2\n\ttype managed\n");
        let mut s = Services::default();
        start(&d, &mut s, &cfg).unwrap();
        assert!(d
            .take()
            .iter()
            .any(|cmd| cmd == "iw dev wlan2 set type __ap"));
        assert!(s.running("hostapd"));

        d.put("fail:iw dev wlan2 set type __ap", "");
        assert!(start(&d, &mut s, &cfg).is_err());
        assert!(!s.running("hostapd"));
    }

    #[test]
    fn driver_waits_are_bounded_and_missing_wlan0_stops_ap_setup() {
        let d = crate::mock::Fake::default();
        let mut s = Services::default();
        d.put(INI, "END\n");
        d.put(WLAN_MODULES[2], "");
        let cfg = WifiConfig {
            passphrase: Some("wifi-test".into()),
            ..Default::default()
        };
        let err = start(&d, &mut s, &cfg).unwrap_err();
        assert!(err.to_string().contains("wlan0"));
        let log = d.take();
        assert_eq!(log.iter().filter(|cmd| *cmd == "delay 500ms").count(), 20);
        assert_eq!(log[21], "insmod /lib/modules/wlan.ko country_code=CN");
        assert_eq!(log.iter().filter(|cmd| *cmd == "delay 250ms").count(), 40);
        assert!(!log.iter().any(|cmd| cmd.starts_with("iw ")));
        assert!(!s.running("hostapd"));
    }
    #[test]
    fn country_failures_do_not_block_an_existing_driver() {
        let d = crate::mock::Fake::default();
        let mut s = Services::default();
        d.put(INI, "END\n");
        d.put("/sys/module/wlan", "");
        d.put("fail:ip", "");
        d.put("fail:iw dev wlan0 set type managed", "");
        d.put("fail:iw dev wlan0 set type __ap", "");
        let cfg = WifiConfig {
            passphrase: Some("wifi-test".into()),
            ..Default::default()
        };
        start(&d, &mut s, &cfg).unwrap();
        let log = d.take();
        assert!(!log.iter().any(|cmd| cmd.starts_with("insmod ")));
        assert!(log.iter().any(|cmd| cmd == "iw dev wlan0 set type __ap"));
        assert!(s.running("hostapd"));
    }
    #[test]
    fn status_uses_native_queries_and_only_runs_commands_on_failure() {
        struct Poll(bool);
        impl Device for Poll {
            fn hostapd_query(&self, dir: &str, iface: &str, cmd: &str) -> Option<Result<String>> {
                assert_eq!((dir, iface), (CONTROL, "wlan2"));
                if !self.0 {
                    return Some(Err(anyhow::anyhow!("socket unavailable")));
                }
                Some(Ok(match cmd {
                    "status" => "state=ENABLED\n",
                    "all_sta" => "00:11:22:AA:BB:CC\nsignal=-54\n",
                    _ => panic!("unexpected command {cmd}"),
                }
                .to_owned()))
            }

            fn ipv6_neighbors(&self, iface: &str) -> Option<HashMap<String, Vec<String>>> {
                assert_eq!(iface, "br-lan");
                self.0
                    .then(|| HashMap::from([("00:11:22:aa:bb:cc".into(), vec!["2409::1".into()])]))
            }

            fn run(&self, program: &str, args: &[&str]) -> Result<String> {
                assert!(!self.0, "unexpected subprocess {program} {args:?}");
                Ok(match (program, args) {
                    ("hostapd_cli", ["-p", CONTROL, "-i", "wlan2", "status"]) => "state=ENABLED\n",
                    ("hostapd_cli", ["-p", CONTROL, "-i", "wlan2", "all_sta"]) => {
                        "00:11:22:aa:bb:cc\nsignal=-56\n"
                    }
                    ("ip", ["-6", "neigh", "show", "dev", "br-lan"]) => {
                        "2409::2 lladdr 00:11:22:aa:bb:cc REACHABLE"
                    }
                    _ => panic!("unexpected subprocess {program} {args:?}"),
                }
                .to_owned())
            }
        }
        let mut ap = AccessPoint { powered: true };
        for (native, rssi, ip) in [(true, -54, "2409::1"), (false, -56, "2409::2")] {
            let wifi = ap.status(&Poll(native), &WifiConfig::default());
            assert_eq!(wifi.clients.len(), 1);
            assert_eq!(wifi.clients[0].rssi_dbm, Some(rssi));
            assert_eq!(wifi.clients[0].ipv6, [ip]);
        }
    }
    #[test]
    fn status_falls_back_to_kernel_only_when_cli_is_unavailable() {
        let d = crate::mock::Fake::default();
        let mut ap = AccessPoint::default();
        let cfg = WifiConfig::default();
        d.put("/sys/class/net/wlan2/operstate", "up\n");
        assert!(ap.status(&d, &cfg).enabled);
        d.put(
            "hostapd_cli -p /tmp/mu5250/hostapd -i wlan2 status",
            "state=DISABLED\n",
        );
        assert!(!ap.status(&d, &cfg).enabled);
        d.put("fail:hostapd_cli", "");
        d.put(
            "iw dev wlan2 station dump",
            "Station 00:11:22:aa:bb:cc (on wlan2)\n\tsignal: -58 dBm\n",
        );
        let wifi = ap.status(&d, &cfg);
        assert!(wifi.enabled);
        assert_eq!(wifi.clients[0].rssi_dbm, Some(-58));
        d.put("/sys/class/net/wlan2/operstate", "unknown\n");
        d.put(
            "iw dev wlan2 info",
            "Interface wlan2\n\ttype AP\n\tssid MU5250\n",
        );
        assert!(ap.status(&d, &cfg).enabled);
        d.put("iw dev wlan2 info", "type managed");
        assert!(!ap.status(&d, &cfg).enabled);
    }
    #[test]
    fn radio_mount_and_txpower_wait_for_enabled() {
        let d = crate::mock::Fake::default();
        let mut s = Services::default();
        let mut ap = AccessPoint::default();
        d.put(INI, "TSOEnable=1\nEND\n");
        d.put(WLAN0, "");
        d.put("/sys/class/net/wlan2", "");
        d.put("iw reg get", "phy#0\ncountry CN:");
        d.put("/usr/sbin/hostapd", "");
        let cfg = WifiConfig {
            passphrase: Some("wifi-test".into()),
            ..Default::default()
        };
        start(&d, &mut s, &cfg).unwrap();
        assert_eq!(d.read(INI).unwrap(), "TSOEnable=1\nEND\n");
        assert!(d.read(RAM_INI).unwrap().contains("TSOEnable=0"));
        assert!(!ap.status(&d, &cfg).enabled);
        let before = d.take().join("\n");
        assert!(before.contains("mount --bind") && before.contains("spawn /usr/sbin/hostapd"));
        assert!(!before.contains("txpower"));
        assert!(!before.contains("tc qdisc"));
        d.put(
            "hostapd_cli -p /tmp/mu5250/hostapd -i wlan2 status",
            "state=ENABLED\n",
        );
        assert!(ap.status(&d, &cfg).enabled);
        let after = d.take().join("\n");
        assert!(after.contains("set txpower fixed 3000"));
        assert!(after.contains("tc qdisc replace dev wlan2 root fq_codel"));
        assert!(ap.status(&d, &cfg).enabled);
        assert!(!d.take().join("\n").contains("tc qdisc"));
        s.shutdown(&d);
        assert_eq!(d.take(), [format!("umount {INI}")]);
    }
    #[test]
    fn stations_are_authoritative() {
        let list = clients(
            "00:11:22:aa:bb:cc\nsignal=-49\nconnected_time=45",
            "2 00:11:22:AA:BB:CC 10.0.0.1 test *",
            "10.0.0.2 0x1 0x2 00:11:22:aa:bb:cc * br-lan",
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].rssi_dbm, Some(-49));
        assert_eq!(list[0].hostname.as_deref(), Some("test"));
        assert_eq!(list[0].ipv4.unwrap().to_string(), "10.0.0.2");
        assert!(list[0].ipv6.is_empty());
    }
    #[test]
    fn clients_with_ipv6_parses_dedups_sorts_and_ignores_incomplete_or_failed() {
        let neigh6 = "\
fe80::2 lladdr 00:11:22:AA:BB:CC STALE
2409:8a1e:0000::000b lladdr 00:11:22:aa:bb:cc REACHABLE
FE80::1 lladdr 00:11:22:aa:bb:cc DELAY
2409:8a1e::a lladdr 00:11:22:aa:bb:cc REACHABLE
2409:8a1e::b lladdr 00:11:22:AA:BB:CC PROBE
2409:8a1e::dead lladdr 00:11:22:aa:bb:cc FAILED
2409:8a1e::beef lladdr 00:11:22:aa:bb:cc INCOMPLETE
fe80::99 FAILED
not-an-ip lladdr 00:11:22:aa:bb:cc REACHABLE
2409:8a1e::other lladdr 66:77:88:99:aa:bb REACHABLE
";
        let list = clients_with_ipv6(
            "00:11:22:aa:bb:cc\nsignal=-51\nconnected_time=30",
            "2 00:11:22:AA:BB:CC 192.168.0.100 MacBook *",
            "",
            neigh6,
        );
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].ipv6,
            vec!["2409:8a1e::a", "2409:8a1e::b", "fe80::1", "fe80::2",]
        );
    }
}
