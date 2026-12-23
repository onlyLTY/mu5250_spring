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
fn server_port(data: &[u8], service: u32) -> Option<u32> {
    let mut words = data
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes);
    if data.len() != 20
        || words.next()? != 4
        || words.next()? != service
        || words.next()? >> 8 != 0
        || words.next()? != crate::MODEM_NODE
    {
        return None;
    }
    words.next().filter(|&p| p != 0 && p != 0xfffffffe)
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
    const CTRL: u32 = 0xfffffffe;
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
            let mut lookup = [0u8; 20];
            lookup[..4].copy_from_slice(&10u32.to_le_bytes());
            lookup[4..8].copy_from_slice(&service.to_le_bytes());
            let port = timeout(Duration::from_secs(3), async {
                socket.send(&lookup).await?;
                loop {
                    if let Some(p) = server_port(&socket.recv().await?, service) {
                        break Ok::<_, anyhow::Error>(p);
                    }
                }
            })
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
    #[test]
    fn only_modem_instance_zero() {
        let mut pkt = [4u32, 11, 255, 3, 37];
        let port = |p: [u32; 5]| {
            server_port(
                &p.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>(),
                11,
            )
        };
        assert_eq!(port(pkt), Some(37));
        for (i, v) in [(0, 5), (1, 3), (2, 256), (3, 1), (4, 0)] {
            let old = pkt[i];
            pkt[i] = v;
            assert_eq!(port(pkt), None);
            pkt[i] = old;
        }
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
