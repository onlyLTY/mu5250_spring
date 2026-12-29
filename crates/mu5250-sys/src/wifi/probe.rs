//! 仅为当前关联且 DHCP 没有提供名称的客户端做单播查询。
use mu5250_proto::telemetry::WifiClient;
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    ops::Range,
    sync::atomic::{AtomicU16, Ordering},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_millis(150);
const PTR: u16 = 12;
const NBSTAT: u16 = 0x21;
const MAX_PROBES: usize = 4;

struct Entry {
    ip: Ipv4Addr,
    name: Option<String>,
    expires: Instant,
}

pub struct HostnameResolver {
    cache: HashMap<String, Entry>,
    probe: Box<dyn FnMut(Ipv4Addr) -> Option<String> + Send>,
}

impl Default for HostnameResolver {
    fn default() -> Self {
        Self::with_probe(|ip| lookup(ip, 5353, 137))
    }
}

impl HostnameResolver {
    pub fn with_probe(probe: impl FnMut(Ipv4Addr) -> Option<String> + Send + 'static) -> Self {
        Self {
            cache: HashMap::new(),
            probe: Box::new(probe),
        }
    }

    /// 输入每轮重新采集的列表，已有名称来自 DHCP。调用会阻塞等待 UDP 响应。
    pub fn resolve(&mut self, clients: &mut [WifiClient]) {
        self.resolve_with_clock(clients, Instant::now);
    }

    fn resolve_with_clock(&mut self, clients: &mut [WifiClient], now: impl Fn() -> Instant) {
        let online: HashSet<_> = clients.iter().map(|c| c.mac.as_str()).collect();
        self.cache.retain(|mac, _| online.contains(mac.as_str()));
        let mut remaining = MAX_PROBES;
        for client in clients {
            let Some(ip) = client.ipv4.filter(|_| client.hostname.is_none()) else {
                self.cache.remove(&client.mac);
                continue;
            };
            let previous = match self.cache.get(&client.mac) {
                Some(entry) if entry.ip != ip => {
                    self.cache.remove(&client.mac);
                    None
                }
                Some(entry) if now() < entry.expires => {
                    client.hostname.clone_from(&entry.name);
                    continue;
                }
                Some(entry) => entry.name.clone(),
                None => None,
            };
            if remaining == 0 {
                client.hostname = previous;
                continue;
            }
            remaining -= 1;
            // 休眠设备可能暂时不响应，沿用同一 MAC 和 IP 上次解析的名称。
            let name = (self.probe)(ip).or(previous);
            let ttl = if name.is_some() { 300 } else { 15 };
            client.hostname.clone_from(&name);
            self.cache.insert(
                client.mac.clone(),
                Entry {
                    ip,
                    name,
                    expires: now() + Duration::from_secs(ttl),
                },
            );
        }
    }
}

fn lookup(ip: Ipv4Addr, mdns_port: u16, nbns_port: u16) -> Option<String> {
    let [a, b, c, d] = ip.octets();
    let reverse = format!("{d}.{c}.{b}.{a}.in-addr.arpa");
    let query = question(0, &reverse, PTR, 0x8001);
    exchange(SocketAddrV4::new(ip, mdns_port), &query)
        .and_then(|packet| ptr_name(&packet, &reverse))
        .or_else(|| {
            static NEXT_ID: AtomicU16 = AtomicU16::new(1);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            // RFC 1002 通配符为 '*' 加 15 个零字节，逐半字节编码为 A..P。
            let query = question(id, "CKAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", NBSTAT, 1);
            let packet = exchange(SocketAddrV4::new(ip, nbns_port), &query)?;
            nbstat_name(&packet, id)
        })
}

fn question(id: u16, name: &str, kind: u16, class: u16) -> Vec<u8> {
    let mut packet = vec![0; 12];
    packet[..2].copy_from_slice(&id.to_be_bytes());
    packet[5] = 1;
    for label in name.split('.') {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&kind.to_be_bytes());
    packet.extend_from_slice(&class.to_be_bytes());
    packet
}

fn exchange(peer: SocketAddrV4, query: &[u8]) -> Option<Vec<u8>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.set_write_timeout(Some(TIMEOUT)).ok()?;
    socket.set_read_timeout(Some(TIMEOUT)).ok()?;
    socket.send_to(query, peer).ok()?;
    let mut packet = vec![0; 9000];
    let (len, source) = socket.recv_from(&mut packet).ok()?;
    if source != peer.into() {
        return None;
    }
    packet.truncate(len);
    Some(packet)
}

fn word(packet: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        packet.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

// 压缩指针终止原位置的名称。跳转只影响读取位置，不改变下一字段的位置。
fn read_name(packet: &[u8], next: &mut usize) -> Option<String> {
    let mut pos = *next;
    let mut name = String::new();
    let mut jumps = 0;
    loop {
        match *packet.get(pos)? {
            0 => {
                if jumps == 0 {
                    *next = pos + 1;
                }
                return Some(name);
            }
            len @ 1..=63 => {
                pos += 1;
                let end = pos + usize::from(len);
                if !name.is_empty() {
                    name.push('.');
                }
                name.push_str(std::str::from_utf8(packet.get(pos..end)?).ok()?);
                if name.len() > 253 {
                    return None;
                }
                pos = end;
            }
            0xc0..=0xff if jumps < 16 => {
                if jumps == 0 {
                    *next = pos + 2;
                }
                jumps += 1;
                pos = usize::from(word(packet, pos)? & 0x3fff);
            }
            _ => return None,
        }
    }
}

fn answer(packet: &[u8], kind: u16, owner: Option<&str>) -> Option<Range<usize>> {
    let flags = word(packet, 2)?;
    let questions = word(packet, 4)?;
    let answers = word(packet, 6)?;
    // 仅接受标准查询的完整成功响应，忽略 AA、RA 等标志。
    if flags & 0xfa0f != 0x8000 || answers == 0 {
        return None;
    }
    let mut pos = 12;
    for _ in 0..questions {
        read_name(packet, &mut pos)?;
        pos += 4;
    }
    for _ in 0..answers {
        let name = read_name(packet, &mut pos)?;
        let record_type = word(packet, pos)?;
        let class = word(packet, pos + 2)?;
        let len = usize::from(word(packet, pos + 8)?);
        pos += 10;
        let data = pos..pos + len;
        packet.get(data.clone())?;
        if record_type == kind
            && class & 0x7fff == 1
            && owner.is_none_or(|s| name.eq_ignore_ascii_case(s))
        {
            return Some(data);
        }
        pos += len;
    }
    None
}

fn clean(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn ptr_name(packet: &[u8], reverse: &str) -> Option<String> {
    let data = answer(packet, PTR, Some(reverse))?;
    let mut pos = data.start;
    let name = read_name(packet, &mut pos)?;
    if pos != data.end {
        return None;
    }
    let name = name.trim_end_matches('.');
    let host = match name.rsplit_once('.') {
        Some((host, zone)) if zone.eq_ignore_ascii_case("local") => host,
        _ => name,
    };
    clean(host)
}

fn nbstat_name(packet: &[u8], id: u16) -> Option<String> {
    if word(packet, 0)? != id {
        return None;
    }
    let data = &packet[answer(packet, NBSTAT, None)?];
    let (&count, names) = data.split_first()?;
    let (records, _) = names.as_chunks::<18>();
    for record in records.get(..usize::from(count))? {
        if record[16] & 0x80 == 0 && matches!(record[15], 0x00 | 0x20) {
            if let Some(name) = clean(&String::from_utf8_lossy(&record[..15])) {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{atomic::AtomicUsize, Arc},
        thread,
    };

    const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
    const REVERSE: &str = "1.0.0.127.in-addr.arpa";

    fn listener() -> UdpSocket {
        let socket = UdpSocket::bind((LOCAL, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
    }

    fn serve(
        socket: UdpSocket,
        reply: impl FnOnce(&[u8]) -> Vec<u8> + Send + 'static,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut query = [0; 512];
            let (len, source) = socket.recv_from(&mut query).unwrap();
            assert_eq!(source.ip(), LOCAL);
            socket.send_to(&reply(&query[..len]), source).unwrap();
        })
    }

    fn response(query: &[u8], data: &[u8]) -> Vec<u8> {
        let mut packet = query.to_vec();
        packet[2] = 0x84;
        packet[7] = 1;
        packet.extend_from_slice(&[0xc0, 12]);
        packet.extend_from_slice(&query[query.len() - 4..query.len() - 2]);
        packet.extend_from_slice(&[0, 1, 0, 0, 0, 60]);
        packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
        packet.extend_from_slice(data);
        packet
    }

    #[test]
    fn mdns_decodes_compressed_ptr_without_sending_nbstat() {
        let mdns = listener();
        let nbns = listener();
        let port = mdns.local_addr().unwrap().port();
        let fallback = nbns.local_addr().unwrap().port();
        let server = serve(mdns.try_clone().unwrap(), |query| {
            assert_eq!(&query[..12], &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
            assert_eq!(
                &query[12..],
                b"\x011\x010\x010\x03127\x07in-addr\x04arpa\0\0\x0c\x80\x01"
            );
            // 第一条 A 记录中的 local 标签由后面的 PTR 目标复用。
            let mut packet = query.to_vec();
            packet[2] = 0x84;
            packet[7] = 2;
            let zone = packet.len() + 2;
            packet.extend_from_slice(b"\x01x\x05LoCaL\0\0\x01\0\x01\0\0\0\x3c\0\x04\x7f\0\0\x01");
            let mut target = b"\x14onlyLTYdeMacBook-Pro".to_vec();
            target.extend_from_slice(&[0xc0, zone as u8]);
            packet.extend_from_slice(&response(query, &target)[query.len()..]);
            packet
        });
        let mut resolver = HostnameResolver::with_probe(move |ip| lookup(ip, port, fallback));
        for _ in 0..2 {
            let mut clients = [client(1)];
            resolver.resolve(&mut clients);
            assert_eq!(clients[0].hostname.as_deref(), Some("onlyLTYdeMacBook-Pro"));
        }
        server.join().unwrap();
        for socket in [mdns, nbns] {
            socket.set_nonblocking(true).unwrap();
            assert_eq!(
                socket.recv(&mut [0; 64]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn mdns_rejects_invalid_headers_owners_lengths_and_pointer_loops() {
        let query = question(0, REVERSE, PTR, 0x8001);
        let valid = response(&query, b"\x04a\x01bc\x05local\0");
        assert_eq!(ptr_name(&valid, REVERSE).as_deref(), Some("abc"));
        assert!(ptr_name(&valid, "other.in-addr.arpa").is_none());
        for len in 0..valid.len() {
            assert!(ptr_name(&valid[..len], REVERSE).is_none());
        }
        for (offset, value) in [(2, 0), (3, 1), (7, 0), (query.len() + 11, 1)] {
            let mut invalid = valid.clone();
            invalid[offset] = value;
            assert!(ptr_name(&invalid, REVERSE).is_none());
        }
        let loop_ptr = [0xc0, (query.len() + 12) as u8];
        for invalid in [
            &loop_ptr[..],
            &[0xff, 0xff],
            &[0xc0],
            &[0x40],
            b"\x02 \t\x05local\0",
        ] {
            assert!(ptr_name(&response(&query, invalid), REVERSE).is_none());
        }
        let mut chain = vec![0];
        for i in 0..17 {
            let pos = chain.len();
            chain.extend_from_slice(&[0xc0, pos.saturating_sub(2) as u8]);
            let mut next = pos;
            assert_eq!(read_name(&chain, &mut next).is_some(), i < 16);
        }
    }

    fn nbstat_data() -> Vec<u8> {
        let mut data = vec![4];
        for (name, suffix, flags) in [
            ("GROUP", 0, 0x80),
            ("BROWSER", 0x1d, 0),
            (" OFFICE\x01", 0, 0),
            ("FILES", 0x20, 0),
        ] {
            data.extend_from_slice(format!("{name:<15}").as_bytes());
            data.extend_from_slice(&[suffix, flags, 0]);
        }
        data
    }

    #[test]
    fn mdns_timeout_or_invalid_packet_falls_back_to_nbstat() {
        for timeout in [false, true] {
            let mdns = listener();
            let nbns = listener();
            let ports = (
                mdns.local_addr().unwrap().port(),
                nbns.local_addr().unwrap().port(),
            );
            let invalid = (!timeout).then(|| {
                serve(mdns.try_clone().unwrap(), |query| {
                    response(query, &[0xc0, (query.len() + 12) as u8])
                })
            });
            let server = serve(nbns, |query| {
                assert_eq!(query.len(), 50);
                assert_eq!(&query[2..12], &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                assert_eq!(
                    &query[12..],
                    b"\x20CKAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\0\0\x21\0\x01"
                );
                // NBSTAT 响应可省略问题区，直接从偏移 12 开始应答。
                let mut packet = response(query, &nbstat_data());
                packet[5] = 0;
                packet.drain(query.len() - 4..query.len() + 2);
                packet
            });
            let result = lookup(LOCAL, ports.0, ports.1);
            if let Some(handle) = invalid {
                handle.join().unwrap();
            }
            server.join().unwrap();
            assert_eq!(result.as_deref(), Some("OFFICE"));
        }
    }

    #[test]
    fn nbstat_checks_id_and_all_declared_names_before_accepting_one() {
        let query = question(123, "CKAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", NBSTAT, 1);
        let mut data = nbstat_data();
        data[1 + 2 * 18 + 16] = 0x80;
        let packet = response(&query, &data);
        assert_eq!(nbstat_name(&packet, 123).as_deref(), Some("FILES"));
        assert!(nbstat_name(&packet, 124).is_none());
        for len in 0..packet.len() {
            assert!(nbstat_name(&packet[..len], 123).is_none());
        }
        data[0] = 5;
        assert!(nbstat_name(&response(&query, &data), 123).is_none());
    }

    #[test]
    fn ignores_responses_from_a_different_udp_port() {
        let peer = listener();
        let port = peer.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (_, source) = peer.recv_from(&mut [0; 8]).unwrap();
            listener().send_to(b"wrong port", source).unwrap();
        });
        assert!(exchange(SocketAddrV4::new(LOCAL, port), b"query").is_none());
        server.join().unwrap();
    }

    fn client(n: u8) -> WifiClient {
        WifiClient {
            mac: format!("02:00:00:00:00:{n:02x}"),
            hostname: None,
            ipv4: Some(LOCAL),
            ipv6: Vec::new(),
            rssi_dbm: None,
            connected_secs: None,
        }
    }

    #[test]
    fn cache_expires_at_five_minutes_or_fifteen_seconds_after_a_miss() {
        for (name, ttl) in [(Some("book"), 300), (None, 15)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let mut resolver = HostnameResolver::with_probe(move |ip| {
                assert_eq!(ip, LOCAL);
                counter.fetch_add(1, Ordering::Relaxed);
                name.map(str::to_owned)
            });
            let start = Instant::now();
            for (elapsed, expected) in [(0, 1), (ttl - 1, 1), (ttl, 2)] {
                let mut clients = [client(1)];
                resolver.resolve_with_clock(&mut clients, || start + Duration::from_secs(elapsed));
                assert_eq!(clients[0].hostname.as_deref(), name);
                assert_eq!(calls.load(Ordering::Relaxed), expected);
            }
        }
    }

    #[test]
    fn failed_refresh_keeps_the_name_for_five_minutes_until_a_rename() {
        let mut replies = [Some("iPhone"), None, Some("renamed")].into_iter();
        let mut resolver =
            HostnameResolver::with_probe(move |_| replies.next().unwrap().map(str::to_owned));
        let start = Instant::now();
        for (elapsed, name, expires) in [
            (0, "iPhone", 300),
            (300, "iPhone", 600),
            (599, "iPhone", 600),
            (600, "renamed", 900),
        ] {
            let mut clients = [client(1)];
            resolver.resolve_with_clock(&mut clients, || start + Duration::from_secs(elapsed));
            assert_eq!(clients[0].hostname.as_deref(), Some(name));
            assert_eq!(
                resolver.cache[&clients[0].mac].expires,
                start + Duration::from_secs(expires)
            );
        }
    }

    #[test]
    fn expired_name_survives_probe_limit_and_refreshes_next_round() {
        let mut attempts = 0;
        let mut resolver = HostnameResolver::with_probe(move |_| {
            attempts += 1;
            Some(format!("host-{attempts}"))
        });
        let start = Instant::now();
        resolver.resolve_with_clock(&mut [client(0)], || start);
        let expired = start + Duration::from_secs(300);
        let mut clients: Vec<_> = (1..=MAX_PROBES as u8).map(client).collect();
        clients.push(client(0));
        resolver.resolve_with_clock(&mut clients, || expired);
        assert_eq!(clients[MAX_PROBES].hostname.as_deref(), Some("host-1"));
        assert_eq!(resolver.cache[&clients[MAX_PROBES].mac].expires, expired);

        let mut clients = [client(0)];
        resolver.resolve_with_clock(&mut clients, || expired);
        assert_eq!(
            clients[0].hostname,
            Some(format!("host-{}", MAX_PROBES + 2))
        );
    }

    #[test]
    fn failed_probe_after_ip_change_does_not_reuse_the_old_name() {
        let mut resolver = HostnameResolver::with_probe(|ip| (ip == LOCAL).then(|| "iPad".into()));
        let mut clients = [client(1)];
        resolver.resolve(&mut clients);
        assert_eq!(clients[0].hostname.as_deref(), Some("iPad"));
        clients[0].ipv4 = Some(Ipv4Addr::new(127, 0, 0, 2));
        clients[0].hostname = None;
        resolver.resolve(&mut clients);
        assert!(clients[0].hostname.is_none());
    }

    #[test]
    fn changing_ip_dhcp_and_disconnect_invalidate_the_cache() {
        let mut attempts = 0;
        let mut resolver = HostnameResolver::with_probe(move |ip| {
            attempts += 1;
            Some(format!("{ip}-{attempts}"))
        });
        let mut clients = [client(1)];
        resolver.resolve(&mut clients);
        assert_eq!(clients[0].hostname.as_deref(), Some("127.0.0.1-1"));
        clients[0].ipv4 = Some(Ipv4Addr::new(127, 0, 0, 2));
        clients[0].hostname = None;
        resolver.resolve(&mut clients);
        assert_eq!(clients[0].hostname.as_deref(), Some("127.0.0.2-2"));
        clients[0].hostname = Some("DHCP".into());
        resolver.resolve(&mut clients);
        assert_eq!(clients[0].hostname.as_deref(), Some("DHCP"));
        assert!(resolver.cache.is_empty());
        resolver.resolve(&mut [client(1)]);
        clients[0].hostname = None;
        clients[0].ipv4 = None;
        resolver.resolve(&mut clients);
        assert!(resolver.cache.is_empty());
        resolver.resolve(&mut [client(1)]);
        resolver.resolve(&mut []);
        assert!(resolver.cache.is_empty());
        let mut clients = [client(1)];
        resolver.resolve(&mut clients);
        assert_eq!(clients[0].hostname.as_deref(), Some("127.0.0.1-5"));
    }

    #[test]
    fn probes_at_most_four_clients_and_serves_cached_clients_after_the_limit() {
        let mut resolver = HostnameResolver::with_probe(|_| Some("host".into()));
        resolver.resolve(&mut [client(6)]);
        let fresh: Vec<_> = (1..=6).map(client).collect();
        let mut clients = fresh.clone();
        resolver.resolve(&mut clients);
        assert!(clients[4].hostname.is_none());
        assert_eq!(clients[5].hostname.as_deref(), Some("host"));
        assert_eq!(resolver.cache.len(), 5);
        let mut clients = fresh;
        resolver.resolve(&mut clients);
        assert!(clients
            .iter()
            .all(|c| c.hostname.as_deref() == Some("host")));
    }
}
