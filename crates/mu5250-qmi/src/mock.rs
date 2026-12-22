use crate::{
    codec::{Frame, TlvBuilder},
    qrtr::{Client, QmiTransport},
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    Mutex,
};
pub struct Mock {
    tx: UnboundedSender<Vec<u8>>,
    rx: UnboundedReceiver<Vec<u8>>,
}
struct Pipe(Mutex<Mock>);
#[async_trait]
impl QmiTransport for Pipe {
    async fn send(&self, data: &[u8]) -> Result<()> {
        self.0.lock().await.tx.send(data.to_vec())?;
        Ok(())
    }
    async fn recv(&self) -> Result<Vec<u8>> {
        self.0.lock().await.rx.recv().await.context("mock closed")
    }
}
impl Mock {
    pub fn pair<const N: u32>() -> (Client<N>, Self) {
        let (tx, recv) = unbounded_channel();
        let (send, rx) = unbounded_channel();
        (
            Client::new(Pipe(Mutex::new(Self { tx: send, rx: recv }))),
            Self { tx, rx },
        )
    }
    pub async fn next(&mut self) -> Frame {
        let req = Frame::decode(&self.rx.recv().await.unwrap()).unwrap();
        assert_eq!(req.flags, 0);
        req
    }
    pub fn emit(&self, flags: u8, txn: u16, id: u16, tlvs: TlvBuilder) {
        self.tx
            .send(Frame::encode(flags, txn, id, tlvs).unwrap())
            .unwrap();
    }
    pub fn ok(&self, req: &Frame, tlvs: TlvBuilder) {
        self.emit(2, req.txn_id, req.msg_id, tlvs.put(2, [0; 4]));
    }
    pub async fn reply(&mut self, id: u16, tlvs: TlvBuilder) -> Frame {
        let req = self.next().await;
        assert_eq!(req.msg_id, id);
        self.ok(&req, tlvs);
        req
    }
}
