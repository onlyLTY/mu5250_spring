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
use std::time::Duration;

mod qos;
pub use qos::{enable_qos_log, parse_lte_eps_bearer_accept, parse_nr5g_pdu_accept, QosInfo};

pub type Nas = Client<3>;
pub type Zte = Client<256>;
pub const DEFAULT_LTE: &[u16] = &[
    1, 2, 3, 4, 5, 7, 8, 18, 19, 20, 26, 28, 29, 32, 34, 38, 39, 40, 41, 42, 43, 48, 66, 71,
];
pub const DEFAULT_NR: &[u16] = &[
    1, 2, 3, 5, 7, 8, 18, 20, 26, 28, 29, 38, 40, 41, 48, 66, 71, 75, 77, 78, 79,
];
const LTE: u8 = 8;
const NR: u8 = 12;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HstInfo {
    pub lte: bool,
    pub nr5g: bool,
}

impl HstInfo {
    pub fn active(self) -> bool {
        self.lte || self.nr5g
    }
}

pub fn parse_hst_info(r: &TlvReader) -> HstInfo {
    let detected = |tag| r.get(tag).and_then(|v| v.first()).is_some_and(|&v| v != 0);
    HstInfo {
        lte: detected(0x10),
        nr5g: detected(0x11),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CellLocation {
    pub rat: Option<Rat>,
    pub pci: Option<u16>,
    pub cell_id: Option<u64>,
    pub tac: Option<u32>,
    pub plmn: Option<String>,
}

fn plmn_bcd([a, b, c]: [u8; 3]) -> Option<String> {
    let digits = [a & 15, a >> 4, b & 15, c & 15, c >> 4, b >> 4];
    let count = if digits[5] == 15 { 5 } else { 6 };
    let mut code = String::new();
    for &digit in &digits[..count] {
        code.push(char::from_digit(u32::from(digit), 10)?);
    }
    code.insert(3, '-');
    Some(code)
}

pub fn parse_cell_location(r: &TlvReader) -> CellLocation {
    // libqmi Get Cell Location Info 的 NR5G Cell Information 为 0x2f。
    // TAC 为网络序的三个独立字节，NCI 与 PCI 为小端整数。
    if let Some(v) = r.get(0x2f).filter(|v| v.len() >= 22) {
        let nci = u64::from_le_bytes(v[6..14].try_into().unwrap());
        let pci = u16::from_le_bytes([v[14], v[15]]);
        return CellLocation {
            rat: Some(if r.get(0x13).is_some() {
                Rat::NrNsa
            } else {
                Rat::NrSa
            }),
            plmn: plmn_bcd([v[0], v[1], v[2]]),
            tac: Some(u32::from_be_bytes([0, v[3], v[4], v[5]])),
            cell_id: (nci < (1 << 36)).then_some(nci),
            pci: (pci <= 1007).then_some(pci),
        };
    }
    // Intrafrequency LTE Info v2 中先是空闲标记、PLMN、TAC、ECI、EARFCN。
    if let Some(v) = r.get(0x13).filter(|v| v.len() >= 14) {
        let eci = u32::from_le_bytes(v[6..10].try_into().unwrap());
        let pci = u16::from_le_bytes([v[12], v[13]]);
        return CellLocation {
            rat: Some(Rat::Lte),
            plmn: plmn_bcd([v[1], v[2], v[3]]),
            tac: Some(u16::from_le_bytes([v[4], v[5]]).into()),
            cell_id: (eci < (1 << 28)).then_some(eci.into()),
            pci: (pci <= 503).then_some(pci),
        };
    }
    CellLocation::default()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct NrCa {
    pub pcc: CellTelemetry,
    pub scells: Vec<CellTelemetry>,
}

fn rssi(value: i16) -> Option<i16> {
    (-1200..=-200).contains(&value).then_some(value)
}

/// B31 的 0x24 子命令按字段分组存放五个 SCell，带宽枚举与 NAS RF 不同。
pub fn parse_nr_ca(payload: &[u8]) -> Option<NrCa> {
    const BW_MHZ: [u32; 17] = [
        5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 60, 70, 80, 90, 100, 200, 400,
    ];
    let v = payload.get(..0x8b)?;
    let word = |i: usize| u32::from_le_bytes(v[i..i + 4].try_into().unwrap());
    let half = |i: usize| i16::from_le_bytes([v[i], v[i + 1]]);
    let band = |i| {
        let n = word(i);
        (1..512).contains(&n).then_some(n as u16)
    };
    let arfcn = |i| {
        let n = word(i);
        (1..=3_279_165).contains(&n).then_some(n)
    };
    let pcc = CellTelemetry {
        rat: Some(Rat::NrSa),
        band: band(0),
        arfcn: arfcn(4),
        rsrp_dbm_x10: metric(half(8), 1).filter(|n| *n < 0),
        rsrq_db_x10: metric(half(0x0a), 1),
        sinr_db_x10: metric(half(0x0c), 1),
        rssi_dbm_x10: rssi(half(0x0e)),
        ..Default::default()
    };
    let mut scells = Vec::new();
    for i in 0..usize::from(v[0x8a].min(5)) {
        let Some(band) = band(0x10 + i * 4) else {
            continue;
        };
        if v[0x79 + i] == 0 {
            continue;
        }
        let pci = half(0x60 + i * 2) as u16;
        scells.push(CellTelemetry {
            rat: Some(Rat::NrSa),
            band: Some(band),
            arfcn: arfcn(0x24 + i * 4),
            bandwidth_khz: BW_MHZ.get(v[0x7e + i] as usize).map(|mhz| mhz * 1000),
            pci: (pci <= 1007).then_some(pci),
            rsrp_dbm_x10: metric(half(0x38 + i * 2), 1).filter(|n| *n < 0),
            rsrq_db_x10: metric(half(0x42 + i * 2), 1),
            sinr_db_x10: metric(half(0x4c + i * 2), 1),
            rssi_dbm_x10: rssi(half(0x56 + i * 2)),
        });
    }
    (pcc.band.is_some() || pcc.rssi_dbm_x10.is_some() || !scells.is_empty())
        .then_some(NrCa { pcc, scells })
}

impl Zte {
    pub async fn nr_ca(&self) -> Result<Option<NrCa>> {
        let req = TlvBuilder::new()
            .put(1, 0x24u32.to_le_bytes())
            .put(2, 0u32.to_le_bytes())
            .put(3, [0; 1024]);
        let reply = self
            .request_raw_timeout(0x000b, req, Duration::from_millis(600))
            .await;
        match reply {
            Ok(r) => Ok(r.get(3).and_then(parse_nr_ca)),
            Err(e) if e.is::<tokio::time::error::Elapsed>() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// 部分基带不提供厂商扩展，限制服务发现时间以免阻塞 NAS 采样。
pub async fn nr_ca() -> Result<Option<NrCa>> {
    let Ok(Ok(zte)) = tokio::time::timeout(Duration::from_millis(300), Zte::connect()).await else {
        return Ok(None);
    };
    zte.nr_ca().await
}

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
    pub async fn hst_info(&self) -> Result<HstInfo> {
        let r = self
            .request_raw_timeout(0x013a, TlvBuilder::new(), Duration::from_millis(500))
            .await?;
        r.check_result().context("QMI service 3 message 0x013a")?;
        Ok(parse_hst_info(&r))
    }
    pub async fn cell_location(&self) -> Result<CellLocation> {
        let reply = self
            .request_timeout(0x0043, TlvBuilder::new(), Duration::from_millis(900))
            .await?;
        Ok(parse_cell_location(&reply))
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
        let strength = byte(&mut v)? as i8;
        let rsrq = byte(&mut v)? as i8;
        cells.push(CellTelemetry {
            rat: Some(Rat::Lte),
            rssi_dbm_x10: rssi(i16::from(strength) * 10),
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
    use crate::mock::Mock;

    #[test]
    fn hst_flags_are_independent_and_use_the_first_byte() {
        for (tlvs, lte, nr5g) in [
            (TlvBuilder::new(), false, false),
            (TlvBuilder::new().put(0x10, []).put(0x11, []), false, false),
            (
                TlvBuilder::new().put(0x10, [0]).put(0x11, [0]),
                false,
                false,
            ),
            (TlvBuilder::new().put(0x10, [2]), true, false),
            (TlvBuilder::new().put(0x11, [255]), false, true),
            (TlvBuilder::new().put(0x10, [1]).put(0x11, [1]), true, true),
            (
                TlvBuilder::new().put(0x10, [0, 1]).put(0x11, [1, 0]),
                false,
                true,
            ),
        ] {
            let r = TlvReader::new(&tlvs.build().unwrap()).unwrap();
            let info = parse_hst_info(&r);
            assert_eq!(info, HstInfo { lte, nr5g });
            assert_eq!(info.active(), lte || nr5g);
        }
    }

    #[tokio::test]
    async fn hst_uses_an_empty_request_and_requires_a_success_result() {
        let (nas, mut io) = Mock::pair::<3>();
        let (result, request) = tokio::join!(
            nas.hst_info(),
            io.reply(0x013a, TlvBuilder::new().put(0x11, [1]))
        );
        assert_eq!(request.tlvs, TlvReader::default());
        assert!(result.unwrap().nr5g);
        for reply in [TlvBuilder::new(), TlvBuilder::new().put(2, [1, 0, 94, 0])] {
            let (result, ()) = tokio::join!(nas.hst_info(), async {
                let request = io.next().await;
                io.emit(2, request.txn_id, request.msg_id, reply.put(0x10, [1]));
            });
            assert!(result.is_err());
        }
    }

    async fn zlog_reply(io: &mut Mock, cmd: u32, prefix: &[u8], response: TlvBuilder) {
        let req = io.next().await;
        assert_eq!(req.msg_id, 0x000d);
        let mut payload = [0; 1024];
        payload[..prefix.len()].copy_from_slice(prefix);
        let expected = TlvBuilder::new()
            .put(1, cmd.to_le_bytes())
            .put(2, 1024u32.to_le_bytes())
            .put(3, payload)
            .build()
            .unwrap();
        assert_eq!(expected.len(), 1041);
        assert_eq!(req.tlvs, TlvReader::new(&expected).unwrap());
        io.emit(
            2,
            req.txn_id,
            req.msg_id,
            response.put(1, cmd.to_le_bytes()),
        );
    }

    async fn zlog_data(io: &mut Mock, prefix: &[u8], data: &[u8]) {
        let mut payload = [0; 1024];
        payload[..data.len()].copy_from_slice(data);
        zlog_reply(
            io,
            0x13,
            prefix,
            TlvBuilder::new()
                .put(2, (data.len() as u32).to_le_bytes())
                .put(3, payload)
                .put(4, [0; 4]),
        )
        .await;
    }

    #[tokio::test]
    async fn zlog_enable_uses_vendor_result_and_exact_codes() {
        let (zte, mut io) = Mock::pair::<256>();
        let prefix = &[2, 0, 0xb8, 0xe2, 0xb0];
        let (result, ()) = tokio::join!(
            zte.enable_qos_log(),
            zlog_reply(
                &mut io,
                0x12,
                prefix,
                TlvBuilder::new().put(2, 1024u32.to_le_bytes())
            )
        );
        result.unwrap();
        let (result, ()) = tokio::join!(
            zte.enable_qos_log(),
            zlog_reply(
                &mut io,
                0x12,
                prefix,
                TlvBuilder::new().put(4, [1, 0, 94, 0])
            )
        );
        assert_eq!(
            result.unwrap_err().downcast_ref(),
            Some(&QmiError::NotSupported)
        );
        let (result, _) = tokio::join!(zte.enable_qos_log(), io.next());
        assert!(result.unwrap_err().is::<tokio::time::error::Elapsed>());
    }

    #[tokio::test]
    async fn zlog_read_respects_length_status_timeout_and_missing_data() {
        let (zte, mut io) = Mock::pair::<256>();
        let prefix = &[0, 0xb8, 2];
        let (result, ()) = tokio::join!(
            zte.read_zlog(0xb800, 2),
            zlog_data(&mut io, prefix, &[1, 2, 3])
        );
        assert_eq!(result.unwrap(), Some(vec![1, 2, 3]));
        let short = TlvBuilder::new()
            .put(2, u32::MAX.to_le_bytes())
            .put(3, [6, 7]);
        let (result, ()) = tokio::join!(
            zte.read_zlog(0xb800, 2),
            zlog_reply(&mut io, 0x13, prefix, short.clone())
        );
        assert_eq!(result.unwrap(), Some(vec![6, 7]));
        for reply in [
            short.put(4, [1, 0, 3, 0]),
            TlvBuilder::new().put(2, 4u32.to_le_bytes()),
            TlvBuilder::new().put(2, [0; 4]).put(3, [1]),
        ] {
            let (result, ()) = tokio::join!(
                zte.read_zlog(0xb800, 2),
                zlog_reply(&mut io, 0x13, prefix, reply)
            );
            assert_eq!(result.unwrap(), None);
        }
        let (result, _) = tokio::join!(zte.read_zlog(0xb800, 2), io.next());
        assert_eq!(result.unwrap(), None);
    }

    fn nr_accept(rates: [u8; 6]) -> Vec<u8> {
        let mut packet = vec![0; 0x13];
        packet.extend([0x2e, 1, 1, 0xc2, 0x11]);
        packet.extend([0, 9, 1, 0, 6, 0x31, 0x31, 1, 1, 255, 1]); // QoS rule
        packet.push(6);
        packet.extend(rates);
        packet
    }

    fn nr_session(qi: u8, dnn: &[u8]) -> Vec<u8> {
        let mut packet = nr_accept([6, 1, 244, 6, 0, 100]);
        packet.extend([0x29, 5, 1, 10, 0, 0, 1, 0x22, 1, 1, 0x81]);
        packet.extend([0x59, 1, 0x56, 2, 0x16, 0, 1, 0x7b, 0, 1, 0x80]);
        packet.extend([0x79, 0, 6, 1, 0x20, 0x41, 1, 1, qi]);
        packet.extend([0x25, dnn.len() as u8]);
        packet.extend(dnn);
        packet
    }

    #[test]
    fn nr_unicom_b800_session_accept() {
        // MU5250 联通 5G 实机，log_type=2，截取至 QoS flow descriptions。
        let prefix = hex::decode(concat!(
            "a90000b855b4a8bcb6211401010000000f04002e020ac213",
            "000901000631200101ff01060601f4060064290d0318f553",
            "9a23db96000a27087c22040100000075000f60000c520406",
            "fefef49e0100010108790009012042070160010108",
        ))
        .unwrap();
        let info = parse_nr5g_pdu_accept(&prefix).unwrap();
        assert_eq!(info.ambr_dl_kbps, Some(500_000));
        assert_eq!(info.ambr_ul_kbps, Some(100_000));
        assert_eq!(info.qos_5qi, Some(8));
    }

    #[test]
    fn nr_ambr_units_and_optional_elements() {
        let packet = nr_session(8, b"\x05CMNET");
        assert_eq!(
            parse_nr5g_pdu_accept(&packet),
            Some(QosInfo {
                qos_5qi: Some(8),
                ambr_dl_kbps: Some(500_000),
                ambr_ul_kbps: Some(100_000),
                dnn: Some("cmnet".into()),
            })
        );
        for (rates, dl, ul) in [
            ([7, 0, 250, 11, 0, 2], 1_000_000, 2_000_000),
            ([1, 1, 1, 5, 0, 1], 257, 256),
            (
                [16, 0, 1, 20, 255, 255],
                1_000_000_000,
                65_535 * 256_000_000_000,
            ),
        ] {
            let info = parse_nr5g_pdu_accept(&nr_accept(rates)).unwrap();
            assert_eq!((info.ambr_dl_kbps, info.ambr_ul_kbps), (Some(dl), Some(ul)));
        }
        assert_eq!(parse_nr5g_pdu_accept(&nr_accept([0, 0, 1, 21, 0, 5])), None);
        assert_eq!(parse_nr5g_pdu_accept(&nr_accept([1, 0, 0, 6, 0, 0])), None);
    }

    #[test]
    fn nr_flow_skips_other_parameters_and_prefers_non_ims_5qi() {
        let mut packet = nr_accept([0; 6]);
        packet.extend([
            0x79, 0, 18, 1, 0x20, 0x41, 1, 1, 5, 2, 0x40, 0, 3, 0x20, 0x42, 2, 1, 7, 1, 1, 9,
        ]);
        packet.extend([0x25, 9, 5, b'C', b'M', b'N', b'E', b'T', 2, b'C', b'N']);
        let info = parse_nr5g_pdu_accept(&packet).unwrap();
        assert_eq!(info.qos_5qi, Some(9));
        assert_eq!(info.dnn.as_deref(), Some("cmnet.cn"));
    }

    #[test]
    fn nr_truncation_preserves_mandatory_ambr_and_rejects_invalid_headers() {
        let mut packet = nr_session(8, b"\x06short");
        assert_eq!(parse_nr5g_pdu_accept(&packet).unwrap().dnn, None);
        let mandatory = nr_accept([0; 6]).len();
        for i in 0..=packet.len() {
            let info = parse_nr5g_pdu_accept(&packet[..i]);
            if i < mandatory {
                assert_eq!(info, None);
            } else {
                assert_eq!(info.unwrap().ambr_dl_kbps, Some(500_000));
            }
        }
        packet.truncate(mandatory);
        packet.extend([0x79, 0, 5, 1, 0x20, 0x41, 1, 255]);
        assert_eq!(parse_nr5g_pdu_accept(&packet).unwrap().qos_5qi, None);
        packet[0x16] = 0xc1;
        assert_eq!(parse_nr5g_pdu_accept(&packet), None);
        packet[0x16] = 0xc2;
        packet[0x18..0x1a].fill(255);
        assert_eq!(parse_nr5g_pdu_accept(&packet), None);
    }

    fn lte_session(qci: u8, apn: &[u8], rates: &[u8]) -> Vec<u8> {
        let mut packet = vec![0; 0x10];
        packet.extend([0x52, 1, 0xc1, 1, qci, apn.len() as u8]);
        packet.extend(apn);
        packet.extend([5, 1, 10, 0, 0, 1]); // PDN address
        packet.extend([
            0x81, 0xc1, 0xf0, 0x32, 1, 0x58, 2, 0x7b, 0, 1, 0x80, 0x27, 1, 0x80,
        ]);
        packet.extend([0x5e, rates.len() as u8]);
        packet.extend(rates);
        packet
    }

    #[test]
    fn lte_qci_apn_and_combined_ambr() {
        for (rates, dl, ul) in [
            (&[63, 65][..], Some(63), Some(72)),
            (&[128, 254], Some(576), Some(8640)),
            (&[254, 254, 74, 158], Some(16_000), Some(100_000)),
            (&[254, 254, 244, 158, 1, 0], Some(500_000), Some(100_000)),
            (&[1, 0, 255, 254, 2, 255], Some(512_000), Some(256_000)),
            (&[1, 255, 255, 0], None, None),
        ] {
            let packet = lte_session(9, b"\x05CMNET", rates);
            assert_eq!(
                parse_lte_eps_bearer_accept(&packet),
                Some(QosInfo {
                    qos_5qi: Some(9),
                    ambr_dl_kbps: dl,
                    ambr_ul_kbps: ul,
                    dnn: Some("cmnet".into()),
                })
            );
        }
        assert_eq!(
            parse_lte_eps_bearer_accept(&lte_session(0, b"\x03ims", &[0, 0])),
            None
        );
    }

    #[test]
    fn lte_truncation_and_wrong_message_type() {
        let mut packet = lte_session(9, b"\x05cmnet", &[1, 2]);
        for i in 0..packet.len() {
            if let Some(info) = parse_lte_eps_bearer_accept(&packet[..i]) {
                assert_eq!(info.qos_5qi, Some(9));
                assert_eq!(info.ambr_dl_kbps, None);
            }
        }
        packet[0x12] = 0xc2;
        assert_eq!(parse_lte_eps_bearer_accept(&packet), None);
        packet[0x12] = 0xc1;
        packet[0x13] = 255;
        assert_eq!(parse_lte_eps_bearer_accept(&packet), None);
    }

    #[tokio::test]
    async fn qos_filters_voice_and_uses_second_nr_session() {
        let (zte, mut io) = Mock::pair::<256>();
        let (result, ()) = tokio::join!(zte.qos_info(Some(Rat::NrSa)), async {
            zlog_data(&mut io, &[0, 0xb8, 1], &nr_session(5, b"\x03IMS\x02cn")).await;
            zlog_data(&mut io, &[0, 0xb8, 2], &nr_session(8, b"\x05cmnet")).await;
        });
        let info = result.unwrap().unwrap();
        assert_eq!(info.qos_5qi, Some(8));
        assert_eq!(info.dnn.as_deref(), Some("cmnet"));
        let (result, ()) = tokio::join!(zte.qos_info(Some(Rat::NrSa)), async {
            zlog_data(&mut io, &[0, 0xb8, 1], &nr_session(5, &[])).await;
            zlog_data(&mut io, &[0, 0xb8, 2], &nr_session(9, b"\x03sos")).await;
        });
        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test]
    async fn qos_prefers_larger_nr_downlink_and_falls_back_to_lte_on_nsa() {
        let (zte, mut io) = Mock::pair::<256>();
        let (result, ()) = tokio::join!(zte.qos_info(None), async {
            zlog_data(&mut io, &[0, 0xb8, 1], &nr_session(8, b"\x05cmnet")).await;
            zlog_data(&mut io, &[0, 0xb8, 2], &nr_accept([11, 0, 1, 6, 0, 100])).await;
        });
        assert_eq!(result.unwrap().unwrap().ambr_dl_kbps, Some(1_000_000));
        for rat in [Some(Rat::NrNsa), None] {
            let (result, ()) = tokio::join!(zte.qos_info(rat), async {
                zlog_data(&mut io, &[0, 0xb8, 1], &[]).await;
                zlog_data(&mut io, &[0, 0xb8, 2], &[]).await;
                zlog_data(
                    &mut io,
                    &[0xe2, 0xb0, 5],
                    &lte_session(9, b"\x05cmnet", &[254, 254, 244, 158, 1, 0]),
                )
                .await;
            });
            let info = result.unwrap().unwrap();
            assert_eq!(info.qos_5qi, Some(9));
            assert_eq!(info.ambr_dl_kbps, Some(500_000));
        }
        let (result, ()) = tokio::join!(zte.qos_info(Some(Rat::Lte)), async {
            zlog_data(
                &mut io,
                &[0xe2, 0xb0, 5],
                &lte_session(5, b"\x03ims", &[1, 2]),
            )
            .await;
        });
        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test]
    async fn optional_nr_service_handles_vendor_length_missing_payload_and_timeout() {
        let (zte, mut io) = crate::mock::Mock::pair::<256>();
        let mut payload = [0; 0x8b];
        payload[0] = 78;
        let (reply, ()) = tokio::join!(zte.nr_ca(), async {
            let req = io.next().await;
            io.emit(
                2,
                req.txn_id,
                req.msg_id,
                TlvBuilder::new()
                    .put(2, 139u32.to_le_bytes())
                    .put(3, payload),
            );
        });
        assert_eq!(reply.unwrap().unwrap().pcc.band, Some(78));
        let (reply, _) = tokio::join!(zte.nr_ca(), io.reply(0x000b, TlvBuilder::new()));
        assert_eq!(reply.unwrap(), None);
        let (reply, _) = tokio::join!(zte.nr_ca(), io.next());
        assert_eq!(reply.unwrap(), None);
    }

    #[tokio::test]
    async fn zte_0x000b_request_and_two_carriers() {
        let (zte, mut io) = crate::mock::Mock::pair::<256>();
        let mut v = [0u8; 1024];
        v[0..4].copy_from_slice(&41u32.to_le_bytes());
        v[4..8].copy_from_slice(&504990u32.to_le_bytes());
        v[8..16].copy_from_slice(&[0x66, 0xfc, 0x9c, 0xff, 0x87, 0x00, 0x44, 0xfd]);
        v[0x10..0x14].copy_from_slice(&78u32.to_le_bytes());
        v[0x24..0x28].copy_from_slice(&635334u32.to_le_bytes());
        for (offset, value) in [
            (0x38, -945i16),
            (0x42, -123),
            (0x4c, 205),
            (0x56, -512),
            (0x60, 998),
        ] {
            v[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
        v[0x79] = 2;
        v[0x7e] = 14;
        v[0x8a] = 1;
        let (result, req) =
            tokio::join!(zte.nr_ca(), io.reply(0x000b, TlvBuilder::new().put(3, v)));
        let mut expected = hex::decode("0104002400000002040000000000030004").unwrap();
        expected.extend([0; 1024]);
        assert_eq!(req.tlvs, TlvReader::new(&expected).unwrap());
        let ca = result.unwrap().unwrap();
        assert_eq!(ca.pcc.band, Some(41));
        assert_eq!(ca.pcc.arfcn, Some(504990));
        assert_eq!(ca.pcc.rssi_dbm_x10, Some(-700));
        assert_eq!(
            ca.scells,
            [CellTelemetry {
                rat: Some(Rat::NrSa),
                band: Some(78),
                arfcn: Some(635334),
                pci: Some(998),
                bandwidth_khz: Some(100000),
                rsrp_dbm_x10: Some(-945),
                rsrq_db_x10: Some(-123),
                sinr_db_x10: Some(205),
                rssi_dbm_x10: Some(-512),
            }]
        );
    }

    #[test]
    fn nr_ca_rejects_short_frames_and_filters_invalid_slots() {
        let mut v = [0u8; 0x8b];
        v[0x8a] = 255;
        v[0x79..0x7e].copy_from_slice(&[0, 2, 1, 2, 2]);
        v[0x7e..0x83].copy_from_slice(&[2, 0, 16, 18, 255]);
        for (i, band) in [41u32, 0, 257, 512, 78].into_iter().enumerate() {
            v[0x10 + i * 4..0x14 + i * 4].copy_from_slice(&band.to_le_bytes());
        }
        for i in 0..v.len() {
            assert!(parse_nr_ca(&v[..i]).is_none());
        }
        let ca = parse_nr_ca(&v).unwrap();
        assert_eq!(ca.pcc.rssi_dbm_x10, None);
        assert_eq!(ca.scells.len(), 2);
        assert_eq!(ca.scells[0].band, Some(257));
        assert_eq!(ca.scells[0].bandwidth_khz, Some(400000));
        assert_eq!(ca.scells[1].bandwidth_khz, None);
        for value in [-1201i16, -1200, -200, -199] {
            v[14..16].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                parse_nr_ca(&v).unwrap().pcc.rssi_dbm_x10,
                matches!(value, -1200 | -200).then_some(value)
            );
        }
    }

    #[tokio::test]
    async fn cell_location_nr_and_lte_and_missing_tlvs() {
        let (nas, mut io) = crate::mock::Mock::pair::<3>();
        let mut nr = [0u8; 22];
        nr[..6].copy_from_slice(&[0x64, 0xf0, 0x10, 0xab, 0xcd, 0xef]);
        nr[6..14].copy_from_slice(&0xa12345678u64.to_le_bytes());
        nr[14..16].copy_from_slice(&1007u16.to_le_bytes());
        let mut lte = [0u8; 19];
        lte[..14].copy_from_slice(&[
            0, 0x13, 0x00, 0x62, 0x34, 0x12, 0x78, 0x56, 0x34, 0x02, 2, 1, 0xf7, 1,
        ]);
        let (result, req) = tokio::join!(
            nas.cell_location(),
            io.reply(0x43, TlvBuilder::new().put(0x13, lte).put(0x2f, nr))
        );
        assert_eq!(req.tlvs, TlvReader::default());
        assert_eq!(
            result.unwrap(),
            CellLocation {
                rat: Some(Rat::NrNsa),
                plmn: Some("460-01".into()),
                pci: Some(1007),
                cell_id: Some(0xa12345678),
                tac: Some(0xabcdef)
            }
        );
        let (result, _) = tokio::join!(
            nas.cell_location(),
            io.reply(0x43, TlvBuilder::new().put(0x13, lte).put(0x2f, &nr[..14]))
        );
        assert_eq!(
            result.unwrap(),
            CellLocation {
                rat: Some(Rat::Lte),
                plmn: Some("310-260".into()),
                pci: Some(503),
                cell_id: Some(0x2345678),
                tac: Some(0x1234)
            }
        );
        let (result, _) = tokio::join!(
            nas.cell_location(),
            io.reply(0x43, TlvBuilder::new().put(0x13, &lte[..13]))
        );
        assert_eq!(result.unwrap(), CellLocation::default());
        assert_eq!(
            parse_cell_location(&TlvReader::default()),
            CellLocation::default()
        );
    }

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
            .put(0x14, [184, 246, 156, 255, 55, 0])
            .put(0x17, [166, 255, 0, 128])
            .put(0x18, [244, 255])
            .put(0x11, [2, 8, 122, 0, 1, 0, 0, 0, 12, 13, 1, 0, 0, 9, 0])
            .put(0x12, [2, 8, 5, 0, 0, 0, 12, 17, 0, 0, 0])
            .build()
            .unwrap();
        let t = TlvReader::new(&data).unwrap();
        let c = parse_signal(&t).unwrap();
        assert_eq!(c[0].rssi_dbm_x10, Some(-720));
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
