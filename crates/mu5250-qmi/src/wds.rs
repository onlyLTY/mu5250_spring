//! IPv4 和 IPv6 各持有一个 WDS 端口，句柄只在所属会话上使用。
use crate::{
    codec::{Frame, TlvBuilder, TlvReader},
    dpm::{embedded, Dpm},
    wda::Wda,
    Client,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::esim::SimSlot;
use serde::Serialize;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};
use tokio::sync::broadcast;

pub type Wds = Client<1>;
#[derive(Default, Debug, Clone)]
pub struct DialOptions {
    pub subscription: Option<SimSlot>,
    pub apn: Option<String>,
    pub profile: Option<u8>,
}
#[derive(Debug, Serialize, Default, Clone)]
pub struct Settings {
    pub apn: Option<String>,
    pub mtu: Option<u32>,
    pub ipv4: Option<Ipv4Addr>,
    pub mask: Option<Ipv4Addr>,
    pub gateway4: Option<Ipv4Addr>,
    pub dns4: [Option<Ipv4Addr>; 2],
    pub ipv6: Option<(Ipv6Addr, u8)>,
    pub gateway6: Option<(Ipv6Addr, u8)>,
    pub dns6: [Option<Ipv6Addr>; 2],
}
impl Settings {
    pub fn parse(t: &TlvReader) -> Result<Self> {
        let v4 = |id| t.get(id).map(|_| t.u32(id).map(Ipv4Addr::from)).transpose();
        let v6 = |id| {
            t.get(id)
                .map(|v| Ok::<_, anyhow::Error>(Ipv6Addr::from(<[u8; 16]>::try_from(v)?)))
                .transpose()
        };
        let prefix = |id| {
            t.get(id)
                .map(|v| {
                    ensure!(v.len() == 17 && v[16] <= 128, "IPv6 前缀错误");
                    Ok::<_, anyhow::Error>((Ipv6Addr::from(<[u8; 16]>::try_from(&v[..16])?), v[16]))
                })
                .transpose()
        };
        Ok(Self {
            apn: t.get(0x14).map(|_| t.string(0x14)).transpose()?,
            mtu: t.get(0x29).map(|_| t.u32(0x29)).transpose()?,
            ipv4: v4(0x1e)?,
            mask: v4(0x21)?,
            gateway4: v4(0x20)?,
            dns4: [v4(0x15)?, v4(0x16)?],
            ipv6: prefix(0x25)?,
            gateway6: prefix(0x26)?,
            dns6: [v6(0x27)?, v6(0x28)?],
        })
    }
}
#[derive(Debug, Serialize)]
pub struct PacketStatus {
    pub status: u8,
    pub reconfigure: bool,
    pub family: Option<u8>,
    pub reason: Option<u16>,
}
impl PacketStatus {
    pub fn parse(frame: &Frame) -> Result<Self> {
        ensure!(
            frame.flags == 4 && frame.msg_id == 0x22,
            "非 WDS 连接状态指示"
        );
        let t = &frame.tlvs;
        let [status, change] = *t.require(1)? else {
            anyhow::bail!("WDS 状态错误")
        };
        Ok(Self {
            status,
            reconfigure: change != 0,
            family: t.get(0x12).map(|_| t.u8(0x12)).transpose()?,
            reason: t.get(0x10).map(|_| t.u16(0x10)).transpose()?,
        })
    }
}
impl Wds {
    async fn start(&self, family: u8, opt: &DialOptions) -> Result<u32> {
        let mut start = TlvBuilder::new().put(0x19, [family]);
        if let Some(apn) = &opt.apn {
            ensure!(
                (1..=100).contains(&apn.len()) && apn.is_ascii() && !apn.contains('\0'),
                "APN 无效"
            );
            start = start.put(0x14, apn);
        }
        if let Some(index) = opt.profile {
            ensure!(index > 0, "Profile 编号须大于零");
            start = start.put(0x31, [index]);
        }
        if let Some(slot) = opt.subscription {
            self.request(0xaf, TlvBuilder::new().put(1, (slot as u32).to_le_bytes()))
                .await?;
            ensure!(
                self.query(0xb0).await?.u32(0x10)? == slot as u32,
                "WDS 订阅回读不匹配"
            );
        }
        self.request(
            0xa2,
            TlvBuilder::new()
                .put(0x10, embedded(1))
                .put(0x11, [1])
                .put(0x13, 1u32.to_le_bytes()),
        )
        .await?;
        self.request(0x4d, TlvBuilder::new().put(1, [family]))
            .await?;
        self.request_timeout(0x20, start, Duration::from_secs(45))
            .await?
            .u32(1)
    }
    pub async fn current_settings(&self) -> Result<Settings> {
        let mask = 0xa318u32;
        Settings::parse(
            &self
                .request(0x2d, TlvBuilder::new().put(0x10, mask.to_le_bytes()))
                .await?,
        )
    }
    async fn stop(&self, handle: u32) -> Result<()> {
        self.request(0x21, TlvBuilder::new().put(1, handle.to_le_bytes()))
            .await?;
        Ok(())
    }
}

pub struct WdsDialer {
    v4: Wds,
    v6: Wds,
    handles: [Option<u32>; 2],
    // 持有端口直至呼叫结束。
    _ports: Option<(Dpm, Wda)>,
}
impl WdsDialer {
    pub fn new(v4: Wds, v6: Wds) -> Result<Self> {
        ensure!(!v4.same_session(&v6), "双栈需要两个独立 WDS 端口");
        Ok(Self {
            v4,
            v6,
            handles: [None; 2],
            _ports: None,
        })
    }
    pub async fn connect() -> Result<Self> {
        let dpm = Dpm::connect().await?;
        dpm.open_port(1, 2, 30).await?;
        let wda = Wda::connect().await?;
        wda.ensure_data_format(1).await?;
        let mut dialer = Self::new(Wds::connect().await?, Wds::connect().await?)?;
        dialer._ports = Some((dpm, wda));
        Ok(dialer)
    }
    pub fn subscribe(&self) -> [broadcast::Receiver<Frame>; 2] {
        [self.v4.subscribe(), self.v6.subscribe()]
    }
    pub async fn dial(&mut self, opt: &DialOptions) -> Result<[Settings; 2]> {
        ensure!(self.handles == [None; 2], "请先停止现有数据会话");
        let started: Result<_> = async {
            self.handles[0] = Some(self.v4.start(4, opt).await?);
            let v4 = self.v4.current_settings().await?;
            self.handles[1] = Some(self.v6.start(6, opt).await?);
            let v6 = self.v6.current_settings().await?;
            Ok([v4, v6])
        }
        .await;
        if let Err(e) = started {
            self.stop()
                .await
                .with_context(|| format!("拨号失败 ({e:#})，释放会话失败"))?;
            return Err(e);
        }
        started
    }
    pub async fn stop(&mut self) -> Result<()> {
        let mut result = Ok(());
        for (slot, client) in self.handles.iter_mut().zip([&self.v4, &self.v6]).rev() {
            if let Some(handle) = *slot {
                match client.stop(handle).await {
                    Ok(()) => *slot = None,
                    Err(e) => result = Err(e),
                }
            }
        }
        result
    }
}
impl Drop for WdsDialer {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            for (handle, client) in self
                .handles
                .into_iter()
                .zip([self.v4.clone(), self.v6.clone()])
            {
                if let Some(handle) = handle {
                    runtime.spawn(async move {
                        let _ = client.stop(handle).await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Mock;
    async fn session(mut io: Mock, family: u8) {
        let reply = TlvBuilder::new;
        let r = io.reply(0xaf, reply()).await;
        assert_eq!(r.tlvs.u32(1).unwrap(), 2);
        io.reply(0xb0, reply().put(0x10, 2u32.to_le_bytes())).await;
        let r = io.reply(0xa2, reply()).await;
        assert_eq!(r.tlvs.require(0x10).unwrap(), embedded(1));
        assert_eq!(r.tlvs.u8(0x11).unwrap(), 1);
        assert_eq!(r.tlvs.u32(0x13).unwrap(), 1);
        let r = io.reply(0x4d, reply()).await;
        assert_eq!(r.tlvs.u8(1).unwrap(), family);
        let r = io
            .reply(0x20, reply().put(1, (family as u32).to_le_bytes()))
            .await;
        assert_eq!(r.tlvs.u8(0x19).unwrap(), family);
        assert_eq!(r.tlvs.string(0x14).unwrap(), "cmnet");
        assert_eq!(r.tlvs.u8(0x31).unwrap(), 3);
        let mut v6 = Ipv6Addr::LOCALHOST.octets().to_vec();
        v6.push(64);
        io.reply(0x2d, reply().put(0x1e, [4, 3, 2, 1]).put(0x25, v6))
            .await;
        assert_eq!(
            io.reply(0x21, reply()).await.tlvs.u32(1).unwrap(),
            family as u32
        );
    }
    #[test]
    fn disconnect_indication_and_settings() {
        let packet = Frame::encode(
            4,
            0,
            0x22,
            TlvBuilder::new()
                .put(1, [1, 0])
                .put(0x12, [6])
                .put(0x10, [14, 0]),
        )
        .unwrap();
        let status = PacketStatus::parse(&Frame::decode(&packet).unwrap()).unwrap();
        assert_eq!(
            (status.status, status.family, status.reason),
            (1, Some(6), Some(14))
        );
        let data = TlvBuilder::new()
            .put(0x14, "cmnet")
            .put(0x20, [1, 0, 0, 10])
            .put(0x21, [0, 255, 255, 255])
            .put(0x15, [8, 8, 8, 8])
            .put(0x16, [4, 4, 8, 8])
            .put(0x27, Ipv6Addr::LOCALHOST.octets())
            .put(0x29, 1500u32.to_le_bytes())
            .build()
            .unwrap();
        let settings = Settings::parse(&TlvReader::new(&data).unwrap()).unwrap();
        assert_eq!(settings.mask.unwrap().octets(), [255, 255, 255, 0]);
        assert_eq!(settings.dns4[1].unwrap().octets(), [8, 8, 4, 4]);
        assert_eq!(settings.dns6[0], Some(Ipv6Addr::LOCALHOST));
        assert_eq!(settings.gateway4.unwrap().octets(), [10, 0, 0, 1]);
        assert_eq!(settings.mtu, Some(1500));
        assert_eq!(settings.apn.as_deref(), Some("cmnet"));
    }

    #[tokio::test]
    async fn independent_dual_stack() {
        let (a, x) = Mock::pair();
        let (b, y) = Mock::pair();
        assert!(WdsDialer::new(a.clone(), a.clone()).is_err());
        let mut dialer = WdsDialer::new(a, b).unwrap();
        tokio::join!(session(x, 4), session(y, 6), async {
            let [a, b] = dialer
                .dial(&DialOptions {
                    apn: Some("cmnet".into()),
                    profile: Some(3),
                    subscription: Some(SimSlot::Slot2),
                })
                .await
                .unwrap();
            assert_eq!(a.ipv4.unwrap().octets(), [1, 2, 3, 4]);
            assert_eq!(b.ipv6, Some((Ipv6Addr::LOCALHOST, 64)));
            dialer.stop().await.unwrap();
        });
    }
}
