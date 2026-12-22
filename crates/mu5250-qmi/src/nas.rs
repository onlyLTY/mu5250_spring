//! SDX75 网络选择、服务小区和运营商名称。
use crate::{
    codec::{byte, counted, le16, le32, take, QmiError, TlvBuilder, TlvReader},
    wms::pdu::{unpack, utf16},
    Client,
};
use anyhow::{ensure, Context, Result};
use mu5250_proto::{
    config::{BandSelection, NetworkMode},
    telemetry::{CellTelemetry, Rat},
};
use serde::Serialize;
pub type Nas = Client<3>;
pub const DEFAULT_LTE: &[u16] = &[
    1, 2, 3, 4, 5, 7, 8, 18, 19, 20, 26, 28, 29, 32, 34, 38, 39, 40, 41, 42, 43, 48, 66, 71,
];
pub const DEFAULT_NR: &[u16] = &[
    1, 2, 3, 5, 7, 8, 18, 20, 26, 28, 29, 38, 40, 41, 48, 66, 71, 75, 77, 78, 79,
];
const LTE: u8 = 8;
const NR: u8 = 12;

#[derive(Debug, Serialize)]
pub struct Preference {
    pub mode: Option<NetworkMode>,
    pub mode_mask: u16,
    pub lte: Vec<u16>,
    pub nr_sa: Vec<u16>,
    pub nr_nsa: Vec<u16>,
    pub order: Vec<u8>,
}
fn mask(bands: &[u16], len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    for &b in bands {
        ensure!(b > 0 && b as usize <= len * 8, "频段编号 {b} 越界");
        let i = (b - 1) as usize;
        out[i / 8] |= 1 << (i % 8);
    }
    Ok(out)
}
fn bands(v: Option<&[u8]>) -> Vec<u16> {
    let v = v.unwrap_or_default();
    (0..v.len() * 8)
        .filter(|i| v[i / 8] & (1 << (i % 8)) != 0)
        .map(|i| i as u16 + 1)
        .collect()
}
fn mode_tlvs(mode: NetworkMode) -> TlvBuilder {
    let preference: u16 = match mode {
        NetworkMode::Auto => 0x58,
        NetworkMode::Prefer5g => 0x50,
        NetworkMode::NrOnly => 0x40,
        NetworkMode::LteOnly => 0x10,
    };
    TlvBuilder::new()
        .put(0x11, preference.to_le_bytes())
        .put(0x1e, [3, NR, LTE, 5])
        .put(0x17, [1])
}
fn band_tlvs(mut req: TlvBuilder, lte: &[u16], sa: &[u16], nsa: &[u16]) -> Result<TlvBuilder> {
    // SDX75 同时报送 0x15 和 0x24 会返回 INVALID_ARG。
    for (tag, values, len) in [(0x24, lte, 32), (0x2f, sa, 64), (0x30, nsa, 64)] {
        if !values.is_empty() {
            req = req.put(tag, mask(values, len)?)
        }
    }
    Ok(req)
}
impl Nas {
    pub async fn preference(&self) -> Result<Preference> {
        let r = self.query(0x34).await?;
        let mode_mask = r.u16(0x11)?;
        let mode = match mode_mask {
            0x58 => Some(NetworkMode::Auto),
            0x50 => Some(NetworkMode::Prefer5g),
            0x40 => Some(NetworkMode::NrOnly),
            0x10 => Some(NetworkMode::LteOnly),
            _ => None,
        };
        let read_mask = |candidates: &[(u8, usize)]| {
            let mask = candidates
                .iter()
                .find_map(|&(tag, len)| r.get(tag).filter(|v| v.len() == len));
            bands(mask)
        };
        Ok(Preference {
            mode,
            mode_mask,
            lte: read_mask(&[(0x23, 32), (0x24, 32), (0x15, 8)]),
            nr_sa: read_mask(&[(0x2c, 64)]),
            nr_nsa: read_mask(&[(0x2d, 64)]),
            order: r
                .get(0x1c)
                .map(|mut v| counted(&mut v).map(Vec::from))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    pub async fn set_mode(&self, mode: NetworkMode) -> Result<()> {
        self.request(0x33, mode_tlvs(mode)).await?;
        Ok(())
    }
    /// 留空的制式维持原值。
    pub async fn set_bands(&self, lte: &[u16], sa: &[u16], nsa: &[u16]) -> Result<()> {
        ensure!(
            !lte.is_empty() || !sa.is_empty() || !nsa.is_empty(),
            "未指定频段"
        );
        self.request(0x33, band_tlvs(TlvBuilder::new(), lte, sa, nsa)?)
            .await?;
        Ok(())
    }
    /// 与共享配置一致，空列表恢复该制式的 B31 出厂频段。
    pub async fn lock_bands(&self, b: &BandSelection) -> Result<()> {
        let lte = if b.lte.is_empty() {
            DEFAULT_LTE
        } else {
            &b.lte
        };
        let nr = if b.nr.is_empty() { DEFAULT_NR } else { &b.nr };
        self.set_bands(lte, nr, nr).await
    }
    pub async fn unlock_bands(&self) -> Result<()> {
        self.set_bands(DEFAULT_LTE, DEFAULT_NR, DEFAULT_NR).await
    }
    pub async fn reset_all(&self) -> Result<()> {
        self.request(
            0x33,
            band_tlvs(
                mode_tlvs(NetworkMode::Prefer5g),
                DEFAULT_LTE,
                DEFAULT_NR,
                DEFAULT_NR,
            )?,
        )
        .await?;
        Ok(())
    }
    pub async fn signal_info(&self) -> Result<Vec<CellTelemetry>> {
        parse_signal(&self.query(0x4f).await?)
    }
    pub async fn rf_band_info(&self) -> Result<Vec<CellTelemetry>> {
        let r = match self.query(0x0031).await {
            Err(e)
                if matches!(
                    e.downcast_ref::<QmiError>(),
                    Some(QmiError::InvalidCommand | QmiError::NotSupported)
                ) =>
            {
                self.query(0x0066).await?
            }
            result => result?,
        };
        parse_bands(&r)
    }
    /// RF 列表按主载波在前返回。部分固件单独用 LTE CPHY 上报辅载波。
    pub async fn carriers(&self) -> Result<Vec<CellTelemetry>> {
        let mut cells = self.rf_band_info().await?;
        if cells.iter().any(|c| c.rat == Some(Rat::Lte)) {
            if let Ok(phy) = self.query(0xac).await {
                for cell in parse_lte_ca(&phy)? {
                    if let Some(existing) = cells
                        .iter_mut()
                        .find(|c| c.rat == cell.rat && c.arfcn == cell.arfcn)
                    {
                        existing.pci = cell.pci;
                        existing.bandwidth_khz = cell.bandwidth_khz.or(existing.bandwidth_khz);
                        existing.band = cell.band.or(existing.band);
                    } else {
                        cells.push(cell)
                    }
                }
            }
        }
        Ok(cells)
    }
    pub async fn is_roaming(&self) -> Result<Option<bool>> {
        Ok(roaming_indicator(&self.query(0x0024).await?))
    }
    pub async fn serving_system(&self) -> Result<Registration> {
        let r = self.query(0x24).await?;
        let mut state = r.require(1)?;
        let status = byte(&mut state)?;
        take(&mut state, 3)?;
        let rats = counted(&mut state)?;
        let mut info = Registration {
            registration: Some(status),
            roaming: roaming_indicator(&r),
            timezone_minutes: timezone_minutes(&r),
            rat: rat(rats.contains(&LTE), rats.contains(&NR)),
            ..Default::default()
        };
        if let Some(mut v) = r.get(0x12) {
            info.mcc = Some(format!("{:03}", le16(&mut v)?));
            let digits = if r.get(0x27).and_then(|v| v.get(4)) == Some(&1) {
                3
            } else {
                2
            };
            info.mnc = Some(format!("{:0digits$}", le16(&mut v)?));
            if !v.is_empty() {
                info.name = Some(String::from_utf8_lossy(counted(&mut v)?).into_owned())
            }
        }
        info.cell_id = r.get(0x1d).map(|_| r.u32(0x1d)).transpose()?;
        info.tac = r
            .get(0x24)
            .map(|_| r.u16(0x24).map(u32::from))
            .transpose()?;
        Ok(info)
    }
    pub async fn system_info(&self) -> Result<Registration> {
        parse_system(&self.query(0x4d).await?)
    }
    pub async fn operator_name_data(&self) -> Result<Option<String>> {
        let r = self.query(0x39).await?;
        for tag in [0x14, 0x17, 0x12, 0x10, 0x13] {
            if let Some(v) = r.get(tag) {
                if let Ok(s) = operator_field(tag, v) {
                    if !s.is_empty() {
                        return Ok(Some(s));
                    }
                }
            }
        }
        Ok(None)
    }
    pub async fn plmn_name(&self, mcc: u16, mnc: u16, pcs: bool) -> Result<Option<String>> {
        let req = TlvBuilder::new()
            .put(1, [mcc.to_le_bytes(), mnc.to_le_bytes()].concat())
            .put(0x10, [1])
            .put(0x11, [pcs as u8])
            .put(0x12, [1])
            .put(0x13, [1]);
        let r = self.request(0x44, req).await?;
        if let Some(mut v) = r.get(0x13) {
            let mut traditional = None;
            for _ in 0..byte(&mut v)? {
                let long = unicode_name(&mut v)?;
                let short = unicode_name(&mut v)?;
                let name = if long.is_empty() { short } else { long };
                let lang = le32(&mut v)?;
                if !name.is_empty() {
                    match lang {
                        2 => return Ok(Some(name)),
                        1 => traditional = Some(name),
                        _ => {}
                    }
                }
            }
            if traditional.is_some() {
                return Ok(traditional);
            }
        }
        if let Some(mut v) = r.get(0x10) {
            let mut name = decode_name(byte(&mut v)?, counted(&mut v)?, 0, false)?;
            for _ in 0..2 {
                let header = take(&mut v, 3)?;
                let s = decode_name(header[0], counted(&mut v)?, header[2], false)?;
                if !s.is_empty() {
                    name = s
                }
            }
            if !name.is_empty() {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }
    pub async fn registration(&self) -> Result<Registration> {
        let mut info = self.serving_system().await?;
        if let Ok(system) = self.system_info().await {
            info.rat = system.rat.or(info.rat);
            info.cell_id = system.cell_id.or(info.cell_id);
            info.mcc = system.mcc.or(info.mcc);
            info.mnc = system.mnc.or(info.mnc);
            info.tac = system.tac.or(info.tac);
        }
        let mut name = self.operator_name_data().await.ok().flatten();
        if let (Some(mcc), Some(mnc)) = (&info.mcc, &info.mnc) {
            let (a, b) = (mcc.parse()?, mnc.parse()?);
            name = self
                .plmn_name(a, b, mnc.len() == 3)
                .await
                .ok()
                .flatten()
                .or(name)
                .or_else(|| china_operator(a, b).map(String::from))
        }
        info.name = name.or(info.name);
        Ok(info)
    }
}

fn roaming_indicator(r: &TlvReader) -> Option<bool> {
    match r.get(0x10)? {
        [0] => Some(true),
        [1] => Some(false),
        _ => None,
    }
}

fn timezone_minutes(r: &TlvReader) -> Option<i16> {
    let quarters = match r.get(0x1a) {
        Some([value]) => *value as i8,
        // 部分固件使用 0x1f，排除标准 3GPP2 PRL 指示位的 0 和 1。
        None => match r.get(0x1f)? {
            [value] if *value > 1 => *value as i8,
            _ => return None,
        },
        _ => return None,
    };
    let dst = match r.get(0x1b) {
        Some([hours]) if *hours <= 2 => i16::from(*hours),
        None => 0,
        _ => return None,
    };
    let minutes = i16::from(quarters) * 15 + dst * 60;
    (-720..=840).contains(&minutes).then_some(minutes)
}

fn rat(lte: bool, nr: bool) -> Option<Rat> {
    match (lte, nr) {
        (true, true) => Some(Rat::NrNsa),
        (true, false) => Some(Rat::Lte),
        (false, true) => Some(Rat::NrSa),
        _ => None,
    }
}
fn metric(v: i16, scale: i16) -> Option<i16> {
    if matches!(v, i16::MIN | i16::MAX) {
        None
    } else {
        v.checked_mul(scale)
    }
}
pub fn parse_signal(r: &TlvReader) -> Result<Vec<CellTelemetry>> {
    let mut cells = vec![];
    if let Some(mut v) = r.get(0x14) {
        byte(&mut v)?;
        let rsrq = byte(&mut v)? as i8;
        cells.push(CellTelemetry {
            rat: Some(Rat::Lte),
            rsrq_db_x10: (!matches!(rsrq, i8::MIN | i8::MAX)).then_some(rsrq as i16 * 10),
            rsrp_dbm_x10: metric(le16(&mut v)? as i16, 10),
            sinr_db_x10: metric(le16(&mut v)? as i16, 1),
            ..Default::default()
        });
    }
    if let Some(mut v) = r.get(0x17) {
        let quality = r
            .get(0x18)
            .map(|_| r.u16(0x18))
            .transpose()?
            .and_then(|n| metric(n as i16, 10));
        cells.push(CellTelemetry {
            rat: rat(!cells.is_empty(), true),
            rsrp_dbm_x10: metric(le16(&mut v)? as i16, 10),
            sinr_db_x10: metric(le16(&mut v)? as i16, 1),
            rsrq_db_x10: quality,
            ..Default::default()
        })
    }
    Ok(cells)
}
fn active_band(id: u16) -> Option<u16> {
    const EUTRAN: &[u16] = &[
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 17, 33, 34, 35, 36, 37, 38, 39, 40, 18, 19,
        20, 21, 24, 25, 41, 42, 43, 23, 26, 32, 125, 126, 127, 28, 29, 30, 66, 250, 46, 27, 31, 47,
        48, 71,
    ];
    const NGRAN: &[u16] = &[
        1, 2, 3, 5, 7, 8, 20, 28, 38, 41, 50, 51, 66, 70, 71, 74, 75, 76, 77, 78, 79, 80, 81, 82,
        83, 84, 85, 257, 258, 259, 260, 261, 12, 25, 34, 39, 40, 65, 86, 48, 14, 13, 18, 26, 30,
        29, 53, 46, 91, 92, 93, 94,
    ];
    match id {
        120..=168 => EUTRAN.get((id - 120) as usize).copied(),
        250..=301 => NGRAN.get((id - 250) as usize).copied(),
        315 | 316 => Some(id - 215),
        _ => None,
    }
}
const WIDTH: &[u32] = &[
    1400, 3000, 5000, 10000, 15000, 20000, 5000, 10000, 15000, 20000, 25000, 30000, 40000, 50000,
    60000, 80000, 90000, 100000, 200000, 400000, 200, 1600, 5000, 10000, 70000,
];

pub fn parse_lte_ca(r: &TlvReader) -> Result<Vec<CellTelemetry>> {
    fn cell(v: &mut &[u8]) -> Result<CellTelemetry> {
        Ok(CellTelemetry {
            rat: Some(Rat::Lte),
            pci: Some(le16(v)?),
            arfcn: Some(u32::from(le16(v)?)),
            bandwidth_khz: WIDTH.get(le32(v)? as usize).copied(),
            band: active_band(le16(v)?),
            ..Default::default()
        })
    }
    let mut cells = Vec::new();
    if let Some(mut v) = r.get(0x13) {
        cells.push(cell(&mut v)?);
    }
    if let Some(mut v) = r.get(0x15) {
        for _ in 0..byte(&mut v)? {
            let scell = cell(&mut v)?;
            if le32(&mut v)? == 2 {
                cells.push(scell);
            }
            byte(&mut v)?;
        }
    } else if let Some(mut v) = r.get(0x12) {
        let scell = cell(&mut v)?;
        if le32(&mut v)? == 2 {
            cells.push(scell);
        }
    }
    Ok(cells)
}

pub fn parse_bands(r: &TlvReader) -> Result<Vec<CellTelemetry>> {
    let mut bw = vec![];
    if let Some(mut v) = r.get(0x12) {
        for _ in 0..byte(&mut v)? {
            bw.push((byte(&mut v)?, WIDTH.get(le32(&mut v)? as usize).copied()))
        }
    }
    let extended = r.get(0x11);
    let mut v = extended.or_else(|| r.get(1)).context("缺少 RF 频段列表")?;
    let mut cells = vec![];
    for _ in 0..byte(&mut v)? {
        let radio = byte(&mut v)?;
        let band = active_band(le16(&mut v)?);
        let arfcn = Some(if extended.is_some() {
            le32(&mut v)?
        } else {
            le16(&mut v)? as u32
        });
        if !matches!(radio, LTE | NR) {
            continue;
        }
        let bandwidth_khz = bw
            .iter()
            .position(|(k, _)| *k == radio)
            .and_then(|i| bw.remove(i).1);
        cells.push(CellTelemetry {
            rat: rat(radio == LTE, radio == NR),
            band,
            arfcn,
            bandwidth_khz,
            ..Default::default()
        });
    }
    if cells.iter().any(|c| c.rat == Some(Rat::Lte)) {
        for c in &mut cells {
            if c.rat == Some(Rat::NrSa) {
                c.rat = Some(Rat::NrNsa)
            }
        }
    }
    Ok(cells)
}

#[derive(Default, Debug, Serialize)]
pub struct Registration {
    pub registration: Option<u8>,
    pub roaming: Option<bool>,
    /// 当地时间相对 UTC 的分钟偏移，含夏令时。
    pub timezone_minutes: Option<i16>,
    pub rat: Option<Rat>,
    pub mcc: Option<String>,
    pub mnc: Option<String>,
    pub cell_id: Option<u32>,
    pub tac: Option<u32>,
    pub name: Option<String>,
}
pub fn parse_system(r: &TlvReader) -> Result<Registration> {
    let active = |tag| r.get(tag).is_some_and(|v| v.first() == Some(&2));
    let (lte, nr) = (active(0x14), active(0x4a));
    let mut info = Registration {
        rat: rat(lte, nr),
        registration: Some(u8::from(lte || nr)),
        ..Default::default()
    };
    let system = if nr && !lte {
        r.get(0x4b)
    } else {
        r.get(0x19).or_else(|| r.get(0x4b))
    };
    if let Some(v) = system {
        ensure!(v.len() >= 29, "系统信息被截断");
        if v[11] != 0 {
            info.cell_id = Some(le32(&mut &v[12..])?)
        }
        if v[19] != 0 {
            let code = |v: &[u8]| {
                String::from_utf8_lossy(v)
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            };
            info.mcc = Some(code(&v[20..23]));
            info.mnc = Some(code(&v[23..26]));
        }
        if v[26] != 0 {
            info.tac = Some(le16(&mut &v[27..])? as u32)
        }
    }
    if let Some([a, b, c]) = r.get(0x50) {
        info.tac = Some(u32::from_be_bytes([0, *a, *b, *c]))
    }
    Ok(info)
}
fn decode_name(enc: u8, data: &[u8], spare: u8, be: bool) -> Result<String> {
    let s = match (enc, data) {
        (_, []) => String::new(),
        (1, [0xfe, 0xff, v @ ..]) | (0, [0x80, v @ ..]) => utf16(v, true)?,
        (1, [0xff, 0xfe, v @ ..]) => utf16(v, false)?,
        (1, _) => utf16(data, be)?,
        (2, _) => unpack(data, 0, (data.len() * 8).saturating_sub(spare as usize) / 7)?,
        _ => String::from_utf8_lossy(data).into_owned(),
    };
    Ok(s.trim_matches(['\0', '\r', '\n', ' ', '\u{ffff}']).into())
}
fn unicode_name(v: &mut &[u8]) -> Result<String> {
    let n = byte(v)? as usize * 2;
    decode_name(1, take(v, n)?, 0, false)
}
fn operator_field(tag: u8, mut v: &[u8]) -> Result<String> {
    match tag {
        0x17 => {
            byte(&mut v)?;
            unicode_name(&mut v)
        }
        0x10 => {
            byte(&mut v)?;
            decode_name(0, counted(&mut v)?, 0, false)
        }
        0x13 => decode_name(0, v, 0, false),
        _ => {
            if tag == 0x12 {
                byte(&mut v)?;
            }
            let header = take(&mut v, 4)?;
            let enc = if header[0] == 0 { 2 } else { header[0] };
            let long = decode_name(enc, counted(&mut v)?, header[2], true)?;
            if !long.is_empty() {
                return Ok(long);
            }
            decode_name(enc, counted(&mut v)?, header[3], true)
        }
    }
}
pub fn china_operator(mcc: u16, mnc: u16) -> Option<&'static str> {
    if mcc != 460 {
        return None;
    }
    match mnc {
        0 | 2 | 4 | 7 | 8 | 13 | 20 => Some("中国移动"),
        1 | 6 | 9 | 10 => Some("中国联通"),
        3 | 5 | 11 | 12 => Some("中国电信"),
        15 => Some("中国广电"),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn localized_plmn_prefers_long_name() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let names = [1, 2, 0x2d, 0x4e, 0xfd, 0x56, 1, 0x2d, 0x4e, 2, 0, 0, 0];
        let (result, _) = tokio::join!(
            nas.plmn_name(460, 0, false),
            io.reply(0x44, TlvBuilder::new().put(0x13, names))
        );
        assert_eq!(result.unwrap().as_deref(), Some("中国"));
    }
    use super::*;
    #[tokio::test]
    async fn serving_system_roaming_indicator() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        for (indicator, expected) in [
            (Some(0), Some(true)),
            (Some(1), Some(false)),
            (Some(2), None),
            (None, None),
        ] {
            let response = || match indicator {
                Some(value) => TlvBuilder::new().put(0x10, [value]),
                None => TlvBuilder::new(),
            };
            let (result, _) = tokio::join!(nas.is_roaming(), io.reply(0x24, response()));
            assert_eq!(result.unwrap(), expected);
            let (result, _) = tokio::join!(
                nas.serving_system(),
                io.reply(0x24, response().put(1, [1, 0, 0, 0, 1, LTE]))
            );
            assert_eq!(result.unwrap().roaming, expected);
        }
    }

    #[tokio::test]
    async fn serving_system_decodes_nitz_and_ignores_invalid_offsets() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let base = || TlvBuilder::new().put(1, [1, 0, 0, 0, 1, LTE]);
        for (response, expected) in [
            (base(), None),
            (base().put(0x1a, [32]), Some(480)),
            (base().put(0x1a, [36]).put(0x1f, [32]), Some(540)),
            (base().put(0x1a, [22]), Some(330)),
            (base().put(0x1a, [0]), Some(0)),
            (base().put(0x1a, [224]), Some(-480)),
            (base().put(0x1a, [224]).put(0x1b, [1]), Some(-420)),
            (base().put(0x1a, [48]).put(0x1b, [2]), Some(840)),
            (base().put(0x1a, [56]).put(0x1b, [1]), None),
            (base().put(0x1a, [207]), None),
            (base().put(0x1a, [32]).put(0x1b, [3]), None),
            (base().put(0x1a, [32, 0]), None),
            (base().put(0x1f, [1]), None),
            (base().put(0x1f, [32]), Some(480)),
        ] {
            let (result, _) = tokio::join!(nas.serving_system(), io.reply(0x24, response));
            assert_eq!(result.unwrap().timezone_minutes, expected);
        }
    }

    #[tokio::test]
    async fn extended_only() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let (r, f) = tokio::join!(
            nas.set_bands(&[1, 3, 66], &[], &[]),
            io.reply(0x33, TlvBuilder::new())
        );
        r.unwrap();
        assert_eq!(f.tlvs.iter().count(), 1);
        assert!(f.tlvs.get(0x15).is_none());
        let bytes = f.tlvs.require(0x24).unwrap();
        assert_eq!((bytes.len(), bytes[0], bytes[8]), (32, 5, 2));
        let (r, f) = tokio::join!(
            nas.set_bands(&[], &[78], &[41]),
            io.reply(0x33, TlvBuilder::new())
        );
        r.unwrap();
        assert_eq!(f.tlvs.iter().count(), 2);
        assert_eq!(f.tlvs.require(0x2f).unwrap().len(), 64);
        assert_eq!(f.tlvs.require(0x30).unwrap().len(), 64);
        assert_eq!(bands(f.tlvs.get(0x2f)), [78]);
        assert_eq!(bands(f.tlvs.get(0x30)), [41]);
        assert!(nas.set_bands(&[257], &[], &[]).await.is_err());
    }
    #[tokio::test]
    async fn preference_reads_distinct_nr_masks() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let response = TlvBuilder::new()
            .put(0x11, 0x50u16.to_le_bytes())
            .put(0x2c, mask(&[78], 64).unwrap())
            .put(0x2d, mask(&[41], 64).unwrap());
        let (pref, _) = tokio::join!(nas.preference(), io.reply(0x34, response));
        let pref = pref.unwrap();
        assert_eq!(pref.nr_sa, [78]);
        assert_eq!(pref.nr_nsa, [41]);
    }
    #[tokio::test]
    async fn standard_rf_query_propagates_internal_errors() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let response = TlvBuilder::new().put(1, [1, 8, 122, 0, 42, 0]);
        let (cells, _) = tokio::join!(nas.rf_band_info(), io.reply(0x0031, response));
        assert_eq!(cells.unwrap()[0].band, Some(3));

        let (result, _) = tokio::join!(nas.rf_band_info(), async {
            let request = io.next().await;
            assert_eq!(request.msg_id, 0x0031);
            io.emit(
                2,
                request.txn_id,
                0x0031,
                TlvBuilder::new().put(2, [1, 0, 3, 0]),
            );
        });
        assert_eq!(
            result.unwrap_err().downcast_ref(),
            Some(&QmiError::Internal)
        );
    }
    #[tokio::test]
    async fn fallback_and_active_secondary_cells() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let (cells, _) = tokio::join!(nas.carriers(), async {
            let request = io.next().await;
            assert_eq!(request.msg_id, 0x0031);
            io.emit(
                2,
                request.txn_id,
                0x0031,
                TlvBuilder::new().put(2, [1, 0, 71, 0]),
            );
            io.reply(0x0066, TlvBuilder::new().put(1, [1, 8, 122, 0, 42, 0]))
                .await;
            io.reply(
                0xac,
                TlvBuilder::new()
                    .put(0x13, [1, 0, 42, 0, 5, 0, 0, 0, 122, 0])
                    .put(
                        0x15,
                        [
                            2, 2, 0, 43, 0, 4, 0, 0, 0, 120, 0, 2, 0, 0, 0, 1, 3, 0, 44, 0, 3, 0,
                            0, 0, 121, 0, 1, 0, 0, 0, 2,
                        ],
                    ),
            )
            .await;
        });
        let cells = cells.unwrap();
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].pci, Some(1));
        assert_eq!(cells[1].band, Some(1));
        assert_eq!(cells[1].bandwidth_khz, Some(15000));
    }

    #[test]
    fn system_info_tracks_24bit_tac_and_plmn() {
        let mut v = [0u8; 29];
        v[11] = 1;
        v[12..16].copy_from_slice(&123456u32.to_le_bytes());
        v[19] = 1;
        v[20..26].copy_from_slice(b"46001\xff");
        let data = TlvBuilder::new()
            .put(0x4a, [2, 2, 1])
            .put(0x4b, v)
            .put(0x50, [1, 2, 3])
            .build()
            .unwrap();
        let info = parse_system(&TlvReader::new(&data).unwrap()).unwrap();
        assert_eq!(info.rat, Some(Rat::NrSa));
        assert_eq!(info.cell_id, Some(123456));
        assert_eq!(info.tac, Some(0x010203));
        assert_eq!(info.mcc.as_deref(), Some("460"));
        assert_eq!(info.mnc.as_deref(), Some("01"));
    }

    #[test]
    fn fixed_point_and_ca() {
        let data = TlvBuilder::new()
            .put(0x14, [0, 246, 156, 255, 55, 0])
            .put(0x17, [166, 255, 0, 128])
            .put(0x18, [244, 255])
            .put(0x11, [2, 8, 122, 0, 1, 0, 0, 0, 12, 13, 1, 0, 0, 9, 0])
            .put(0x12, [2, 8, 5, 0, 0, 0, 12, 17, 0, 0, 0])
            .build()
            .unwrap();
        let t = TlvReader::new(&data).unwrap();
        let c = parse_signal(&t).unwrap();
        assert_eq!(
            (c[0].rsrp_dbm_x10, c[0].sinr_db_x10),
            (Some(-1000), Some(55))
        );
        assert_eq!((c[1].rsrq_db_x10, c[1].sinr_db_x10), (Some(-120), None));
        let b = parse_bands(&t).unwrap();
        assert_eq!(
            (b[1].band, b[1].bandwidth_khz, b[1].rat),
            (Some(78), Some(100000), Some(Rat::NrNsa))
        );
        assert_eq!(
            operator_field(0x17, &[1, 2, 0x2d, 0x4e, 0xfd, 0x56]).unwrap(),
            "中国"
        );
        assert_eq!(
            operator_field(0x14, &[0, 0, 5, 0, 5, 0xe8, 0x32, 0x9b, 0xfd, 6]).unwrap(),
            "hello"
        );
    }
}
