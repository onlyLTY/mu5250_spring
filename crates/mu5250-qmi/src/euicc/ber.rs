//! SGP.22 使用的 BER-TLV 定长编码。保留完整原文，转交签名数据时不重新编码。
#![forbid(unsafe_code)]
use crate::codec::{byte, take};
use anyhow::{ensure, Context, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node<'a> {
    pub tag: u32,
    pub value: &'a [u8],
    pub raw: &'a [u8],
}
fn tag(input: &mut &[u8]) -> Result<u32> {
    let first = byte(input)?;
    ensure!(first != 0, "BER tag 不能为零");
    let mut result = first as u32;
    if first & 31 == 31 {
        loop {
            let next = byte(input)?;
            ensure!(
                result <= 0xff_ffff && !(result == first as u32 && next == 0x80),
                "BER tag 越界"
            );
            result = (result << 8) | next as u32;
            if next & 128 == 0 {
                break;
            }
        }
    }
    Ok(result)
}
pub fn unsigned(value: &[u8]) -> Result<u64> {
    ensure!((1..=8).contains(&value.len()), "整数长度无效");
    Ok(value.iter().fold(0, |n, &b| n << 8 | b as u64))
}
pub fn integer(value: u32) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = (value.leading_zeros() / 8).min(3) as usize;
    let mut v = bytes[skip..].to_vec();
    if v[0] & 128 != 0 {
        v.insert(0, 0)
    }
    v
}
pub fn read<'a>(input: &mut &'a [u8]) -> Result<Node<'a>> {
    let start = *input;
    let tag = tag(input)?;
    let first = byte(input)?;
    let n = if first < 128 {
        first as usize
    } else {
        ensure!((0x81..=0x83).contains(&first), "不支持该 BER 长度形式");
        unsigned(take(input, (first & 127) as usize)?)? as usize
    };
    let value = take(input, n)?;
    Ok(Node {
        tag,
        value,
        raw: &start[..start.len() - input.len()],
    })
}
pub fn parse(mut data: &[u8]) -> Result<Node<'_>> {
    let node = read(&mut data)?;
    ensure!(data.is_empty(), "BER 节点尾部有多余数据");
    Ok(node)
}
pub fn nodes(mut data: &[u8]) -> Result<Vec<Node<'_>>> {
    let mut result = vec![];
    while !data.is_empty() {
        result.push(read(&mut data)?)
    }
    Ok(result)
}
impl<'a> Node<'a> {
    pub fn expect(self, tag: u32) -> Result<Self> {
        ensure!(self.tag == tag, "需要 BER {tag:X}，收到 {:X}", self.tag);
        Ok(self)
    }
    pub fn header(self) -> &'a [u8] {
        &self.raw[..self.raw.len() - self.value.len()]
    }
    pub fn children(self) -> Result<Vec<Self>> {
        nodes(self.value)
    }
    pub fn find(self, tag: u32) -> Result<Option<Self>> {
        let mut input = self.value;
        while !input.is_empty() {
            let node = read(&mut input)?;
            if node.tag == tag {
                return Ok(Some(node));
            }
        }
        Ok(None)
    }
    pub fn child(self, tag: u32) -> Result<Self> {
        self.find(tag)?.with_context(|| format!("缺少 BER {tag:X}"))
    }
    pub fn number(self) -> Result<u32> {
        Ok(u32::try_from(unsigned(self.value)?)?)
    }
    pub fn text(self) -> Result<String> {
        Ok(std::str::from_utf8(self.value)?.to_owned())
    }
}
pub fn tlv(id: u32, v: impl AsRef<[u8]>) -> Result<Vec<u8>> {
    let data = v.as_ref();
    ensure!(data.len() <= 0xffffff, "BER 数据过长");
    let code = id.to_be_bytes();
    let mut bytes = &code[(id.leading_zeros() / 8) as usize..];
    let mut out = bytes.to_vec();
    ensure!(tag(&mut bytes)? == id && bytes.is_empty(), "无效 BER tag");
    let len = (data.len() as u32).to_be_bytes();
    match data.len() {
        0..=127 => out.push(len[3]),
        128..=255 => out.extend([0x81, len[3]]),
        256..=65535 => out.extend([0x82, len[2], len[3]]),
        _ => out.extend([0x83, len[1], len[2], len[3]]),
    }
    out.extend(data);
    Ok(out)
}
pub fn constructed(id: u32, children: &[Vec<u8>]) -> Result<Vec<u8>> {
    tlv(id, children.concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_long_lengths() {
        for len in [0, 1, 127, 128, 255, 256, 65535, 65536] {
            let bytes = constructed(0xbf2d, &[tlv(0x9f70, vec![0xaa; len]).unwrap()]).unwrap();
            let n = parse(&bytes).unwrap();
            assert_eq!(n.tag, 0xbf2d);
            assert_eq!(n.child(0x9f70).unwrap().value.len(), len);
            assert!(parse(&bytes[..bytes.len() - 1]).is_err())
        }
        assert_eq!(integer(128), [0, 128]);
        for input in [
            &[0x9f][..],
            &[0x80, 0x80],
            &[0x80, 0x84, 0, 0, 0, 0],
            &[0xbf, 0xff, 0xff, 0xff, 1, 0],
        ] {
            assert!(parse(input).is_err())
        }
    }
}
