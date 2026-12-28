//! 每个服务端口一个收包任务，响应按两个 ID 分派，指示独立广播。
use crate::codec::{Frame, TlvBuilder, TlvReader};
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::{collections::HashMap, time::Duration};
use tokio::sync::{broadcast, mpsc, oneshot};

/// 已绑定单个远端服务的报文通道。recv 必须支持 tokio::select! 取消。
#[async_trait]
pub trait QmiTransport: Send + Sync + 'static {
    async fn send(&self, data: &[u8]) -> Result<()>;
    async fn recv(&self) -> Result<Vec<u8>>;
}
type Reply = oneshot::Sender<Result<TlvReader>>;
struct Request {
    id: u16,
    payload: TlvBuilder,
    reply: Reply,
    deadline: tokio::time::Instant,
}

#[derive(Clone)]
pub struct Client<const SERVICE: u32> {
    commands: mpsc::Sender<Request>,
    indications: broadcast::Sender<Frame>,
}
impl<const SERVICE: u32> Client<SERVICE> {
    pub fn new(transport: impl QmiTransport) -> Self {
        let (commands, rx) = mpsc::channel(64);
        let (indications, _) = broadcast::channel(128);
        tokio::spawn(dispatch(transport, rx, indications.clone()));
        Self {
            commands,
            indications,
        }
    }
    pub async fn connect() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Ok(Self::new(QrtrTransport::discover(SERVICE).await?))
        }
        #[cfg(not(target_os = "linux"))]
        {
            anyhow::bail!("原生 QRTR 仅支持 Linux")
        }
    }
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        self.commands.same_channel(&other.commands)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.indications.subscribe()
    }
    pub async fn request(&self, id: u16, tlvs: TlvBuilder) -> Result<TlvReader> {
        self.request_timeout(id, tlvs, Duration::from_secs(10))
            .await
    }
    pub async fn request_timeout(
        &self,
        id: u16,
        payload: TlvBuilder,
        wait: Duration,
    ) -> Result<TlvReader> {
        let tlvs = self.request_raw_timeout(id, payload, wait).await?;
        tlvs.check_result()
            .with_context(|| format!("QMI service {SERVICE} message {id:#06x}"))?;
        Ok(tlvs)
    }
    // 厂商服务的 TLV 0x02 未必是标准 Operation Result。
    pub(crate) async fn request_raw_timeout(
        &self,
        id: u16,
        payload: TlvBuilder,
        wait: Duration,
    ) -> Result<TlvReader> {
        let (reply, rx) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + wait;
        tokio::time::timeout_at(deadline, async {
            self.commands
                .send(Request {
                    id,
                    payload,
                    reply,
                    deadline,
                })
                .await
                .map_err(|_| anyhow::anyhow!("QRTR 已断开"))?;
            rx.await.context("QRTR 会话已关闭")?
        })
        .await
        .context("QMI 请求超时")
        .and_then(|v| v)
        .with_context(|| format!("QMI service {SERVICE} message {id:#06x}"))
    }
    pub(crate) async fn query(&self, id: u16) -> Result<TlvReader> {
        self.request(id, TlvBuilder::new()).await
    }
}

type Pending = HashMap<(u16, u16), Reply>;

async fn submit(io: &impl QmiTransport, req: Request, pending: &mut Pending, txn: &mut u16) {
    if req.reply.is_closed() {
        return;
    }
    pending.retain(|_, reply| !reply.is_closed());
    if pending.len() >= u16::MAX as usize {
        let _ = req.reply.send(Err(anyhow::anyhow!("QMI 事务号已耗尽")));
        return;
    }
    loop {
        *txn = txn.wrapping_add(1).max(1);
        if !pending.contains_key(&(*txn, req.id)) {
            break;
        }
    }
    let sent = tokio::time::timeout_at(req.deadline, async {
        io.send(&Frame::encode(0, *txn, req.id, req.payload)?).await
    })
    .await
    .context("QRTR 发送超时")
    .and_then(|r| r);
    if let Err(err) = sent {
        let _ = req.reply.send(Err(err));
    } else {
        pending.insert((*txn, req.id), req.reply);
    }
}

fn route(data: &[u8], pending: &mut Pending, ind: &broadcast::Sender<Frame>) {
    match data {
        [2, t0, t1, m0, m1, ..] => {
            let key = (
                u16::from_le_bytes([*t0, *t1]),
                u16::from_le_bytes([*m0, *m1]),
            );
            if let Some(reply) = pending.remove(&key) {
                let response = Frame::decode(data).map(|frame| frame.tlvs);
                let _ = reply.send(response);
            }
        }
        [4, ..] => {
            if let Ok(frame) = Frame::decode(data) {
                let _ = ind.send(frame);
            }
        }
        _ => {}
    }
}

async fn dispatch(
    io: impl QmiTransport,
    mut rx: mpsc::Receiver<Request>,
    ind: broadcast::Sender<Frame>,
) {
    let mut pending = Pending::new();
    let mut txn = 0;
    loop {
        tokio::select! {
            req = rx.recv() => {
                let Some(req) = req else { break };
                submit(&io, req, &mut pending, &mut txn).await;
            }
            data = io.recv() => match data {
                Ok(data) => route(&data, &mut pending, &ind),
                Err(e) => {
                    for (_, reply) in pending.drain() {
                        let _ = reply.send(Err(anyhow::anyhow!("{e:#}")));
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
const CTRL: u32 = 0xfffffffe;

#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, PartialEq)]
enum LookupReply {
    Server(u32, u32), // instance, port
    End,
}

#[cfg(any(test, target_os = "linux"))]
fn lookup_reply(data: &[u8], service: u32) -> Option<LookupReply> {
    let (words, []) = data.as_chunks::<4>() else {
        return None;
    };
    let words: [[u8; 4]; 5] = words.try_into().ok()?;
    match words.map(u32::from_le_bytes) {
        [4, 0, 0, 0, 0] => Some(LookupReply::End),
        [4, svc, version_and_inst, crate::MODEM_NODE, port]
            if svc == service && port != 0 && port != CTRL =>
        {
            Some(LookupReply::Server(version_and_inst >> 8, port))
        }
        _ => None,
    }
}

#[cfg(any(test, target_os = "linux"))]
fn preferred_server(best: Option<(u32, u32)>, instance: u32, port: u32) -> (u32, u32) {
    // 标准服务优先实例 0，ZTE 服务 256 在 MU5250 上仅注册实例 1。
    best.filter(|&(current, _)| current <= instance)
        .unwrap_or((instance, port))
}

#[cfg(any(test, target_os = "linux"))]
async fn discover_port(socket: &impl QmiTransport, service: u32) -> Result<u32> {
    let mut lookup = [0u8; 20];
    lookup[..4].copy_from_slice(&10u32.to_le_bytes());
    lookup[4..8].copy_from_slice(&service.to_le_bytes());
    loop {
        socket.send(&lookup).await?;
        let mut best = None;
        loop {
            match lookup_reply(&socket.recv().await?, service) {
                Some(LookupReply::Server(instance, port)) => {
                    best = Some(preferred_server(best, instance, port));
                }
                Some(LookupReply::End) => break,
                None => continue,
            }
        }
        if let Some((_, port)) = best {
            return Ok(port);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(target_os = "linux")]
pub use linux::QrtrTransport;
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use anyhow::ensure;
    use std::{
        io,
        mem::size_of,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };
    use tokio::io::unix::AsyncFd;
    use tokio::time::timeout;
    const AF_QIPCRTR: i32 = 42;
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    #[repr(C)]
    struct Addr {
        family: u16,
        pad: u16,
        node: u32,
        port: u32,
    }
    const LEN: libc::socklen_t = size_of::<Addr>() as _;
    pub struct QrtrTransport {
        fd: AsyncFd<OwnedFd>,
        peer: Addr,
    }
    impl QrtrTransport {
        pub async fn discover(service: u32) -> Result<Self> {
            // SAFETY: socket 成功时返回独占文件描述符，只交给 OwnedFd 一次。
            let raw = unsafe {
                libc::socket(
                    AF_QIPCRTR,
                    libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let mut peer = Addr::default();
            let mut len = LEN;
            // SAFETY: Addr 与 Linux sockaddr_qrtr 布局一致，len 是缓冲区大小。
            if unsafe { libc::getsockname(raw, (&raw mut peer).cast(), &mut len) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            ensure!(
                len == LEN && peer.family == AF_QIPCRTR as u16,
                "无效 QRTR 地址"
            );
            peer.port = CTRL;
            // SAFETY: OwnedFd 独占描述符，直到 AsyncFd 析构才释放。
            let fd = unsafe { AsyncFd::register(fd) }?;
            let mut socket = Self { fd, peer };
            let port = timeout(Duration::from_secs(3), discover_port(&socket, service))
                .await
                .with_context(|| format!("QRTR 服务 {service} 发现超时"))??;
            socket.peer.node = crate::MODEM_NODE;
            socket.peer.port = port;
            Ok(socket)
        }
    }

    #[async_trait]
    impl QmiTransport for QrtrTransport {
        async fn send(&self, data: &[u8]) -> Result<()> {
            let n = self
                .fd
                .async_io(tokio::io::Interest::WRITABLE, |fd| {
                    // SAFETY: 报文和地址在同步系统调用期间有效。
                    let n = unsafe {
                        libc::sendto(
                            fd.as_raw_fd(),
                            data.as_ptr().cast(),
                            data.len(),
                            0,
                            (&raw const self.peer).cast(),
                            LEN,
                        )
                    };
                    if n < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(n as usize)
                    }
                })
                .await?;
            ensure!(n == data.len(), "QRTR 发送不完整");
            Ok(())
        }
        async fn recv(&self) -> Result<Vec<u8>> {
            let mut buf = vec![0; 65535 + 7];
            loop {
                let mut from = Addr::default();
                let mut len = LEN;
                let n = self
                    .fd
                    .async_io(tokio::io::Interest::READABLE, |fd| {
                        // SAFETY: 两个输出缓冲区都按实际容量传入，MSG_TRUNC 的返回值先检查再使用。
                        let n = unsafe {
                            libc::recvfrom(
                                fd.as_raw_fd(),
                                buf.as_mut_ptr().cast(),
                                buf.len(),
                                libc::MSG_TRUNC,
                                (&raw mut from).cast(),
                                &mut len,
                            )
                        };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    })
                    .await?;
                if len == LEN
                    && from.node == self.peer.node
                    && from.port == self.peer.port
                    && n <= buf.len()
                {
                    buf.truncate(n);
                    return Ok(buf);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Mock;
    fn packet(words: [u32; 5]) -> Vec<u8> {
        words.into_iter().flat_map(u32::to_le_bytes).collect()
    }

    #[test]
    fn lookup_filters_invalid_entries_and_recognizes_only_the_full_sentinel() {
        let parse = |words| lookup_reply(&packet(words), 256);
        assert_eq!(
            parse([4, 256, 0x101, 3, 15]),
            Some(LookupReply::Server(1, 15))
        );
        assert_eq!(parse([4, 0, 0, 0, 0]), Some(LookupReply::End));
        assert_eq!(lookup_reply(&[], 256), None);
        assert_eq!(lookup_reply(&[4; 21], 256), None);
        for words in [
            [5, 256, 1, 3, 15],
            [4, 11, 1, 3, 15],
            [4, 256, 1, 1, 15],
            [4, 256, 1, 3, CTRL],
            [4, 256, 1, 3, 0],
            [4, 0, 0, 3, 0],
        ] {
            assert_eq!(parse(words), None);
        }
    }

    #[test]
    fn preferred_server_uses_instance_before_port() {
        assert_eq!(preferred_server(None, 1, 15), (1, 15));
        assert_eq!(preferred_server(Some((2, 7)), 1, 15), (1, 15));
        assert_eq!(preferred_server(Some((1, 15)), 0, 37), (0, 37));
        assert_eq!(preferred_server(Some((0, 37)), 1, 15), (0, 37));
    }

    #[tokio::test]
    async fn lookup_drains_each_round_retries_empty_and_prefers_lowest_instance() {
        struct Directory(std::sync::Mutex<std::vec::IntoIter<[u32; 5]>>);
        #[async_trait]
        impl QmiTransport for Directory {
            async fn send(&self, data: &[u8]) -> Result<()> {
                assert_eq!(data, packet(self.0.lock().unwrap().next().unwrap()));
                Ok(())
            }
            async fn recv(&self) -> Result<Vec<u8>> {
                Ok(packet(self.0.lock().unwrap().next().unwrap()))
            }
        }
        let query = [10, 256, 0, 0, 0];
        let end = [4, 0, 0, 0, 0];
        let zte = [4, 256, 0x101, 3, 15];
        let zero = [4, 256, 0xff, 3, 37];
        let other = [4, 256, 0x201, 3, 7];
        let socket = Directory(std::sync::Mutex::new(
            vec![
                query, end, query, zte, end, query, zte, zero, other, end, query, other, zte, end,
            ]
            .into_iter(),
        ));
        for port in [15, 37, 15] {
            assert_eq!(discover_port(&socket, 256).await.unwrap(), port);
        }
        assert_eq!(socket.0.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn matches_both_ids_delivers_indication_and_times_out() {
        let (client, mut modem) = Mock::pair::<1>();
        let mut indications = client.subscribe();
        let server = async {
            let a = modem.next().await;
            let b = modem.next().await;
            modem.emit(4, a.txn_id, 0x22, TlvBuilder::new());
            modem.emit(2, b.txn_id, a.msg_id, TlvBuilder::new());
            modem.ok(&b, TlvBuilder::new().put(1, [6]));
            modem.ok(&a, TlvBuilder::new().put(1, [4]));
        };
        let (a, b, _) = tokio::join!(client.query(5), client.query(6), server);
        assert_eq!(a.unwrap().u8(1).unwrap(), 4);
        assert_eq!(b.unwrap().u8(1).unwrap(), 6);
        assert_eq!(indications.recv().await.unwrap().msg_id, 0x22);
        assert!(client
            .request_timeout(1, TlvBuilder::new(), Duration::from_millis(10))
            .await
            .unwrap_err()
            .is::<tokio::time::error::Elapsed>());
    }
}
