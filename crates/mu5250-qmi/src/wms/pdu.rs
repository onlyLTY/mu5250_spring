//! 3GPP TS 23.040 SMS-DELIVER / SMS-SUBMIT 及 TS 23.038 默认字母表。
use crate::{
    codec::{byte, counted, take},
    uim::{bcd, decode_bcd},
};
use anyhow::{bail, ensure, Context, Result};
use chrono::NaiveDate;
use mu5250_proto::sms::SmsDirection;

const GSM: &str = concat!(
    "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞ\x1bÆæßÉ",
    " !\"#¤%&'()*+,-./0123456789:;<=>?",
    "¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§",
    "¿abcdefghijklmnopqrstuvwxyzäöñüà"
);
const EXT: &[(char, u8)] = &[
    ('\x0c', 10),
    ('^', 20),
    ('{', 40),
    ('}', 41),
    ('\\', 47),
    ('[', 60),
    ('~', 61),
    (']', 62),
    ('|', 64),
    ('€', 101),
];

fn encode_char(c: char) -> Option<Vec<u8>> {
    if let Some((_, code)) = EXT.iter().find(|(ch, _)| *ch == c) {
        return Some(vec![27, *code]);
    }
    GSM.chars()
        .position(|ch| ch == c && ch != '\x1b')
        .map(|code| vec![code as u8])
}

pub(crate) fn gsm_text(septets: &[u8]) -> Result<String> {
    let mut out = String::new();
    let mut iter = septets.iter().copied();
    while let Some(code) = iter.next() {
        if code == 27 {
            let next = iter.next().context("GSM7 转义被截断")?;
            out.push(
                EXT.iter()
                    .find(|(_, v)| *v == next)
                    .map_or(' ', |(ch, _)| *ch),
            );
        } else {
            out.push(GSM.chars().nth(code as usize).context("GSM7 字符无效")?)
        }
    }
    Ok(out)
}
pub(crate) fn unpack(raw: &[u8], offset: usize, count: usize) -> Result<String> {
    ensure!(offset + count * 7 <= raw.len() * 8, "GSM7 数据不完整");
    let mut codes = Vec::with_capacity(count);
    for i in 0..count {
        let bit = offset + 7 * i;
        let word = raw[bit / 8] as u16 | ((raw.get(bit / 8 + 1).copied().unwrap_or(0) as u16) << 8);
        codes.push(((word >> (bit % 8)) & 127) as u8);
    }
    gsm_text(&codes)
}
pub(crate) fn utf16(raw: &[u8], be: bool) -> Result<String> {
    ensure!(raw.len().is_multiple_of(2), "UCS-2 数据不完整");
    let decode = if be {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    };
    let words = raw
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(decode)
        .collect::<Vec<_>>();
    Ok(String::from_utf16(&words)?)
}
fn packed(header: &[u8], septets: &[u8]) -> (u8, Vec<u8>) {
    // UDH 按整 septet 对齐，余下的填充位放在正文之前。
    let skip = (header.len() * 8).div_ceil(7);
    let len = skip + septets.len();
    let mut out = header.to_vec();
    out.resize((7 * len).div_ceil(8), 0);
    for (i, &code) in septets.iter().enumerate() {
        let bit = (skip + i) * 7;
        out[bit / 8] |= code << (bit % 8);
        if bit % 8 > 1 {
            out[bit / 8 + 1] |= code >> (8 - bit % 8);
        }
    }
    (len as u8, out)
}

pub fn encode_submit(to: &str, text: &str, reference: u8) -> Result<Vec<Vec<u8>>> {
    let digits = to.strip_prefix('+').unwrap_or(to);
    ensure!(
        (1..=20).contains(&digits.len()) && !text.is_empty(),
        "号码或短信正文为空或过长"
    );
    let recipient = bcd(digits)?;
    let gsm = text.chars().all(|c| encode_char(c).is_some());
    let units = |ch: char| {
        if gsm {
            encode_char(ch).unwrap()
        } else {
            ch.encode_utf16(&mut [0; 2])
                .iter()
                .flat_map(|u| u.to_be_bytes())
                .collect()
        }
    };
    let len: usize = text.chars().map(|c| units(c).len()).sum();
    let multipart = len > if gsm { 160 } else { 140 };
    let limit = match (gsm, multipart) {
        (true, true) => 153,
        (true, false) => 160,
        (false, true) => 134,
        (false, false) => 140,
    };
    let mut parts = vec![Vec::new()];
    for ch in text.chars() {
        let bytes = units(ch);
        if parts.last().unwrap().len() + bytes.len() > limit {
            ensure!(parts.len() < 255, "短信超过 255 片");
            parts.push(Vec::new())
        }
        parts.last_mut().unwrap().extend(bytes);
    }
    let total = parts.len() as u8;
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(i, data)| {
            let mut pdu = vec![
                0,
                if multipart { 0x41 } else { 1 },
                0,
                digits.len() as u8,
                if to.starts_with('+') { 0x91 } else { 0x81 },
            ];
            pdu.extend(&recipient);
            pdu.extend([0, if gsm { 0 } else { 8 }]);
            let mut ud = if multipart {
                vec![5, 0, 3, reference, total, i as u8 + 1]
            } else {
                vec![]
            };
            let (len, ud) = if gsm {
                packed(&ud, &data)
            } else {
                ud.extend(data);
                (ud.len() as u8, ud)
            };
            pdu.push(len);
            pdu.extend(ud);
            pdu
        })
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Concat {
    pub reference: u16,
    pub total: u8,
    pub part: u8,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Decoded {
    pub direction: SmsDirection,
    pub number: String,
    pub timestamp_ms: Option<u64>,
    pub text: String,
    pub concat: Option<Concat>,
}
fn timestamp(s: &[u8]) -> Option<u64> {
    fn decimal(b: u8) -> Option<u32> {
        ((b & 15) <= 9 && b >> 4 <= 9).then(|| u32::from((b & 15) * 10 + (b >> 4)))
    }
    let y = decimal(s[0])? as i32;
    let date = NaiveDate::from_ymd_opt(
        if y < 90 { 2000 + y } else { 1900 + y },
        decimal(s[1])?,
        decimal(s[2])?,
    )?;
    let time = date
        .and_hms_opt(decimal(s[3])?, decimal(s[4])?, decimal(s[5])?)?
        .and_utc();
    let zone = decimal(s[6] & !8)? as i64 * 900000;
    (time.timestamp_millis() + if s[6] & 8 != 0 { zone } else { -zone })
        .try_into()
        .ok()
}
fn udh(mut data: &[u8]) -> Result<Option<Concat>> {
    let mut concat = None;
    while !data.is_empty() {
        let kind = byte(&mut data)?;
        let (reference, total, part) = match (kind, counted(&mut data)?) {
            (0, [r, t, p]) => (*r as u16, *t, *p),
            (8, [a, b, t, p]) => (u16::from_be_bytes([*a, *b]), *t, *p),
            (0 | 8, _) => bail!("长短信 UDH 错误"),
            _ => continue,
        };
        ensure!(
            concat.is_none() && part > 0 && part <= total,
            "无效长短信分片"
        );
        concat = Some(Concat {
            reference,
            total,
            part,
        });
    }
    Ok(concat)
}
pub fn decode(mut pdu: &[u8]) -> Result<Decoded> {
    counted(&mut pdu)?;
    let first = byte(&mut pdu)?;
    let direction = match first & 3 {
        0 => SmsDirection::Incoming,
        1 => {
            byte(&mut pdu)?;
            SmsDirection::Outgoing
        }
        _ => bail!("不支持此 SMS PDU 类型"),
    };
    let len = byte(&mut pdu)? as usize;
    let toa = byte(&mut pdu)?;
    let addr = take(&mut pdu, len.div_ceil(2))?;
    let number = if toa & 0x70 == 0x50 {
        unpack(addr, 0, len * 4 / 7)?
    } else {
        let mut digits = decode_bcd(addr)?;
        ensure!(digits.len() >= len, "短信号码被截断");
        digits.truncate(len);
        if toa & 0x70 == 0x10 {
            digits.insert(0, '+')
        }
        digits
    };
    byte(&mut pdu)?;
    let dcs = byte(&mut pdu)?;
    let timestamp_ms = if direction == SmsDirection::Incoming {
        timestamp(take(&mut pdu, 7)?)
    } else {
        take(
            &mut pdu,
            match (first >> 3) & 3 {
                0 => 0,
                2 => 1,
                _ => 7,
            },
        )?;
        None
    };
    let len = byte(&mut pdu)? as usize;
    let gsm = match dcs >> 4 {
        0..=1 | 4..=5 => match dcs & 12 {
            0 => true,
            8 => false,
            _ => bail!("不支持二进制短信"),
        },
        12 | 13 => true,
        14 => false,
        15 if dcs & 4 == 0 => true,
        _ => bail!("不支持的 DCS {dcs:#x}"),
    };
    let data = take(&mut pdu, if gsm { (len * 7).div_ceil(8) } else { len })?;
    ensure!(data.len() <= 140, "TP-UD 长度越界");
    let mut text = data;
    let concat = if first & 0x40 != 0 {
        udh(counted(&mut text)?)?
    } else {
        None
    };
    let text = if gsm {
        let skip = ((data.len() - text.len()) * 8).div_ceil(7);
        unpack(
            data,
            skip * 7,
            len.checked_sub(skip).context("UDH 超过 TP-UDL")?,
        )?
    } else {
        utf16(text, true)?
    };
    Ok(Decoded {
        direction,
        number,
        timestamp_ms,
        text,
        concat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_gsm_deliver() {
        let p = hex::decode("00000B912143658709F100004210100000002305E8329BFD06").unwrap();
        let d = decode(&p).unwrap();
        assert_eq!(d.number, "+12345678901");
        assert_eq!(d.text, "hello");
        assert_eq!(d.timestamp_ms, Some(1704038400000));
        for n in 0..p.len() {
            assert!(decode(&p[..n]).is_err())
        }
    }
    #[test]
    fn roundtrip_and_segment() {
        for (s, n) in [
            ("@£€{}[~]\\^Δ".to_string(), 1),
            ("中文短信".into(), 1),
            ("a".repeat(160), 1),
            ("a".repeat(152) + "€€€€€", 2),
            ("短信🙂".repeat(70), 5),
        ] {
            let pdus = encode_submit("+8613800123456", &s, 57).unwrap();
            assert_eq!(pdus.len(), n);
            let mut result = String::new();
            for (i, p) in pdus.iter().enumerate() {
                let d = decode(p).unwrap();
                assert_eq!(d.number, "+8613800123456");
                if n > 1 {
                    assert_eq!(
                        d.concat,
                        Some(Concat {
                            reference: 57,
                            total: n as u8,
                            part: i as u8 + 1
                        })
                    )
                }
                result += &d.text;
            }
            assert_eq!(s, result)
        }
    }
}
