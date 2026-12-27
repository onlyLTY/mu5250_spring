//! 从 B31 zlog 缓存的 NAS 会话建立消息中读取运营商下发的 QoS。
use super::Zte;
use crate::codec::{counted, le16, QmiError, TlvBuilder, TlvReader};
use anyhow::{ensure, Result};
use mu5250_proto::telemetry::Rat;
use std::time::Duration;

const NR_5GSM: u16 = 0xb800;
const LTE_ESM: u16 = 0xb0e2;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QosInfo {
    pub qos_5qi: Option<u8>,
    pub ambr_dl_kbps: Option<u64>,
    pub ambr_ul_kbps: Option<u64>,
    pub dnn: Option<String>,
}

impl QosInfo {
    fn measured(self) -> Option<Self> {
        (self.qos_5qi.is_some() || self.ambr_dl_kbps.is_some() || self.ambr_ul_kbps.is_some())
            .then_some(self)
    }

    fn is_ims_or_sos(&self) -> bool {
        match self.dnn.as_deref() {
            Some(dnn) => {
                let first = dnn.split('.').next().unwrap_or_default();
                first.eq_ignore_ascii_case("ims") || first.eq_ignore_ascii_case("sos")
            }
            None => self.qos_5qi == Some(5),
        }
    }
}

impl Zte {
    async fn zlog(&self, subcmd: u32, payload: [u8; 1024]) -> Result<TlvReader> {
        let req = TlvBuilder::new()
            .put(1, subcmd.to_le_bytes())
            .put(2, 1024u32.to_le_bytes())
            .put(3, payload);
        // TLV 2 是有效数据长度，厂商把可选的 QMI Result 放在 TLV 4。
        let reply = self
            .request_raw_timeout(0x000d, req, Duration::from_millis(600))
            .await?;
        if let Some(mut status) = reply.get(4) {
            ensure!(status.len() == 4, "zlog 响应状态长度错误");
            if le16(&mut status)? != 0 {
                return Err(QmiError::from(le16(&mut status)?).into());
            }
        }
        Ok(reply)
    }

    pub async fn enable_qos_log(&self) -> Result<()> {
        let mut payload = [0; 1024];
        payload[0] = 2;
        payload[1..3].copy_from_slice(&NR_5GSM.to_le_bytes());
        payload[3..5].copy_from_slice(&LTE_ESM.to_le_bytes());
        self.zlog(0x12, payload).await?;
        Ok(())
    }

    pub async fn read_zlog(&self, log_code: u16, log_type: u8) -> Result<Option<Vec<u8>>> {
        let mut payload = [0; 1024];
        payload[..2].copy_from_slice(&log_code.to_le_bytes());
        payload[2] = log_type;
        let reply = match self.zlog(0x13, payload).await {
            Ok(r) => r,
            Err(e) if e.is::<tokio::time::error::Elapsed>() || e.is::<QmiError>() => {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        let data = reply.get(3).unwrap_or_default();
        let len = (reply.u32(2).unwrap_or_default() as usize).min(data.len());
        Ok((len > 0).then(|| data[..len].to_vec()))
    }

    pub async fn qos_info(&self, rat: Option<Rat>) -> Result<Option<QosInfo>> {
        if rat != Some(Rat::Lte) {
            let mut best = None;
            for log_type in [1, 2] {
                let Some(info) = self
                    .read_zlog(NR_5GSM, log_type)
                    .await?
                    .as_deref()
                    .and_then(parse_nr5g_pdu_accept)
                    .filter(|q| !q.is_ims_or_sos())
                else {
                    continue;
                };
                let rank = |q: &QosInfo| (q.ambr_dl_kbps, q.ambr_ul_kbps.is_some());
                if best.as_ref().is_none_or(|q| rank(&info) > rank(q)) {
                    best = Some(info);
                }
            }
            if best.is_some() || rat == Some(Rat::NrSa) {
                return Ok(best);
            }
        }
        // NSA 的数据承载可由 EPC 建立。
        Ok(self
            .read_zlog(LTE_ESM, 5)
            .await?
            .as_deref()
            .and_then(parse_lte_eps_bearer_accept)
            .filter(|q| !q.is_ims_or_sos()))
    }
}

pub async fn enable_qos_log() -> Result<()> {
    let zte = tokio::time::timeout(Duration::from_millis(300), Zte::connect()).await??;
    zte.enable_qos_log().await
}

fn decode_dnn(mut data: &[u8]) -> Option<String> {
    let mut name = String::new();
    while !data.is_empty() {
        let label = counted(&mut data).ok()?;
        if label.is_empty() || !label.is_ascii() {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(std::str::from_utf8(label).ok()?);
    }
    name.make_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

fn lv_extended<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = u16::from_be_bytes(data.split_off(..2)?.try_into().ok()?);
    data.split_off(..usize::from(len))
}

// Type 1 的值与标签共用一字节，Type 3 的值长由各消息定义，Type 6 使用大端长度。
fn next_ie<'a>(data: &mut &'a [u8], fixed: &[(u8, usize)]) -> Option<(u8, &'a [u8])> {
    let tag = *data.split_off_first()?;
    let body = match tag {
        0x80.. => &[][..],
        0x70..=0x7f => lv_extended(data)?,
        _ => match fixed.iter().find(|(id, _)| *id == tag) {
            Some((_, len)) => data.split_off(..*len)?,
            None => counted(data).ok()?,
        },
    };
    Some((tag, body))
}

fn session_rate(unit: u8, value: [u8; 2]) -> Option<u64> {
    let value = u64::from(u16::from_be_bytes(value));
    if !(1..=20).contains(&unit) || value == 0 {
        return None;
    }
    // 每五档切换一次 kbps、Mbps、Gbps、Tbps，档内倍率依次为 1、4、16、64、256。
    let index = u32::from(unit - 1);
    value
        .checked_mul(4u64.pow(index % 5))?
        .checked_mul(1000u64.pow(index / 5))
}

fn parse_flows(mut flows: &[u8], five_qi: &mut Option<u8>) {
    while let Some(([_qfi, _op, flags], rest)) = flows.split_first_chunk::<3>() {
        flows = rest;
        if flags & 0x40 == 0 {
            continue;
        }
        for _ in 0..(flags & 0x3f) {
            let Some(&id) = flows.split_off_first() else {
                return;
            };
            let Ok(val) = counted(&mut flows) else { return };
            if id == 1 {
                if let Some(&qi) = val.first().filter(|&&qi| qi > 0) {
                    *five_qi = Some(qi);
                    if qi != 5 {
                        return;
                    }
                }
            }
        }
    }
}

/// TS 24.501 §8.3.2，B800 DIAG 头与子头之后的 PDU SESSION ESTABLISHMENT ACCEPT。
pub fn parse_nr5g_pdu_accept(buf: &[u8]) -> Option<QosInfo> {
    if *buf.get(0x16)? != 0xc2 {
        return None;
    }
    let mut data = buf.get(0x18..)?;
    lv_extended(&mut data)?; // Authorized QoS rules
    let [du, dh, dl, uu, uh, ul, ..] = *counted(&mut data).ok()? else {
        return None;
    };
    let mut info = QosInfo {
        ambr_dl_kbps: session_rate(du, [dh, dl]),
        ambr_ul_kbps: session_rate(uu, [uh, ul]),
        ..Default::default()
    };
    while let Some((tag, body)) = next_ie(&mut data, &[(0x59, 1), (0x56, 1), (0x16, 2)]) {
        match tag {
            0x79 if matches!(info.qos_5qi, None | Some(5)) => parse_flows(body, &mut info.qos_5qi),
            0x25 => info.dnn = decode_dnn(body),
            _ => {}
        }
    }
    info.measured()
}

// TS 24.301 §9.9.4.2，ext 替代 base，ext2 在其基础上累加 256 Mbps 的整数倍。
fn apn_rate(body: &[u8], dir: usize) -> Option<u64> {
    let base = u64::from(body[dir]);
    let ext = u64::from(body.get(dir + 2).copied().unwrap_or_default());
    let ext2 = u64::from(body.get(dir + 4).copied().unwrap_or_default());
    let low = match ext {
        0 => match base {
            1..=63 => base,
            64..=127 => 64 + (base - 64) * 8,
            128..=254 => 576 + (base - 128) * 64,
            _ => 0,
        },
        1..=74 => 8600 + ext * 100,
        75..=186 => (16 + ext - 74) * 1000,
        187..=250 => (128 + (ext - 186) * 2) * 1000,
        251..=254 => 256_000,
        _ => 0,
    };
    let total = low
        + if (1..=254).contains(&ext2) {
            ext2 * 256_000
        } else {
            0
        };
    (total > 0).then_some(total)
}

/// TS 24.301 §8.3.6，B0E2 中的 ACTIVATE DEFAULT EPS BEARER CONTEXT REQUEST。
pub fn parse_lte_eps_bearer_accept(buf: &[u8]) -> Option<QosInfo> {
    if *buf.get(0x12)? != 0xc1 {
        return None;
    }
    let mut data = buf.get(0x13..)?;
    let mut info = QosInfo {
        qos_5qi: counted(&mut data)
            .ok()?
            .first()
            .copied()
            .filter(|&q| q != 0),
        dnn: decode_dnn(counted(&mut data).ok()?),
        ..Default::default()
    };
    counted(&mut data).ok()?; // PDN address
    while let Some((tag, body)) = next_ie(&mut data, &[(0x32, 1), (0x58, 1)]) {
        if tag == 0x5e && (2..=6).contains(&body.len()) {
            info.ambr_dl_kbps = apn_rate(body, 0);
            info.ambr_ul_kbps = apn_rate(body, 1);
        }
    }
    info.measured()
}
