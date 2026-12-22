//! QRTR 上直接使用 7 字节 QMI 头，不带 QMUX。
use anyhow::{bail, ensure, Context, Result};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("QMI 请求被拒绝 ({self:?})")]
pub enum QmiError {
    MalformedMessage,
    NoMemory,
    Internal,
    Aborted,
    InvalidClient,
    InvalidHandle,
    CallFailed,
    NoNetwork,
    MissingArgument,
    NoEffect,
    InvalidArgument,
    DeviceInUse,
    InvalidCommand,
    NotSupported,
    Other(u16),
}

impl From<u16> for QmiError {
    fn from(code: u16) -> Self {
        match code {
            1 => Self::MalformedMessage,
            2 => Self::NoMemory,
            3 => Self::Internal,
            4 => Self::Aborted,
            7 => Self::InvalidClient,
            9 => Self::InvalidHandle,
            14 => Self::CallFailed,
            13 => Self::NoNetwork,
            17 => Self::MissingArgument,
            26 => Self::NoEffect,
            48 => Self::InvalidArgument,
            23 => Self::DeviceInUse,
            71 => Self::InvalidCommand,
            94 => Self::NotSupported,
            x => Self::Other(x),
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct TlvBuilder(Vec<(u8, Vec<u8>)>);
impl TlvBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn put(mut self, tag: u8, data: impl AsRef<[u8]>) -> Self {
        self.0.push((tag, data.as_ref().to_vec()));
        self
    }
    pub fn build(self) -> Result<Vec<u8>> {
        let mut payload = Vec::new();
        for (tag, v) in self.0 {
            let len = u16::try_from(v.len())?;
            ensure!(payload.len() + 3 + v.len() <= 65535, "QMI TLV 总长度越界");
            payload.push(tag);
            payload.extend(len.to_le_bytes());
            payload.extend(v);
        }
        Ok(payload)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlvReader(Vec<(u8, Vec<u8>)>);
impl TlvReader {
    pub fn new(mut data: &[u8]) -> Result<Self> {
        let mut fields = Vec::new();
        let mut seen = [false; 256];
        while !data.is_empty() {
            let tag = byte(&mut data)?;
            ensure!(!seen[tag as usize], "重复 TLV {tag:#x}");
            seen[tag as usize] = true;
            fields.push((tag, sized(&mut data)?.to_vec()));
        }
        Ok(Self(fields))
    }
    pub fn iter(&self) -> impl Iterator<Item = (u8, &[u8])> {
        self.0.iter().map(|(t, v)| (*t, v.as_slice()))
    }
    pub fn get(&self, tag: u8) -> Option<&[u8]> {
        self.iter().find(|(t, _)| *t == tag).map(|(_, v)| v)
    }
    pub fn require(&self, tag: u8) -> Result<&[u8]> {
        self.get(tag)
            .with_context(|| format!("缺少 TLV {tag:#04x}"))
    }
    pub fn u8(&self, t: u8) -> Result<u8> {
        Ok(u8::from_le_bytes(self.require(t)?.try_into()?))
    }
    pub fn u16(&self, t: u8) -> Result<u16> {
        Ok(u16::from_le_bytes(self.require(t)?.try_into()?))
    }
    pub fn u32(&self, t: u8) -> Result<u32> {
        Ok(u32::from_le_bytes(self.require(t)?.try_into()?))
    }
    pub fn string(&self, t: u8) -> Result<String> {
        Ok(std::str::from_utf8(self.require(t)?)?
            .trim_end_matches('\0')
            .to_owned())
    }
    pub fn check_result(&self) -> Result<()> {
        let mut v = self.require(2)?;
        ensure!(v.len() == 4, "QMI Result 长度错误");
        match le16(&mut v)? {
            0 => Ok(()),
            1 => Err(QmiError::from(le16(&mut v)?).into()),
            _ => bail!("QMI Result 无效"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub flags: u8,
    pub txn_id: u16,
    pub msg_id: u16,
    pub tlvs: TlvReader,
}
impl Frame {
    pub fn encode(flags: u8, txn_id: u16, msg_id: u16, tlvs: TlvBuilder) -> Result<Vec<u8>> {
        let body = tlvs.build()?;
        let mut out = vec![flags];
        for field in [txn_id, msg_id, u16::try_from(body.len())?] {
            out.extend(field.to_le_bytes());
        }
        out.extend(body);
        Ok(out)
    }
    pub fn decode(mut data: &[u8]) -> Result<Self> {
        let flags = byte(&mut data)?;
        let txn_id = le16(&mut data)?;
        let msg_id = le16(&mut data)?;
        ensure!(le16(&mut data)? as usize == data.len(), "QMI 帧长错误");
        Ok(Self {
            flags,
            txn_id,
            msg_id,
            tlvs: TlvReader::new(data)?,
        })
    }
}

pub(crate) fn take<'a>(s: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    s.split_off(..n).context("数据截断")
}
pub(crate) fn byte(s: &mut &[u8]) -> Result<u8> {
    Ok(take(s, 1)?[0])
}
pub(crate) fn le16(s: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_le_bytes(take(s, 2)?.try_into()?))
}
pub(crate) fn le32(s: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(s, 4)?.try_into()?))
}
pub(crate) fn sized<'a>(s: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = le16(s)?;
    take(s, n.into())
}
pub(crate) fn counted<'a>(s: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = byte(s)?;
    take(s, n.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_and_result() {
        let packet =
            Frame::encode(2, 0x1234, 0x4f, TlvBuilder::new().put(2, [1, 0, 3, 0])).unwrap();
        assert_eq!(packet, [2, 52, 18, 79, 0, 7, 0, 2, 4, 0, 1, 0, 3, 0]);
        let frame = Frame::decode(&packet).unwrap();
        assert_eq!(
            frame.tlvs.check_result().unwrap_err().downcast_ref(),
            Some(&QmiError::Internal)
        );
        for i in 0..packet.len() {
            assert!(Frame::decode(&packet[..i]).is_err())
        }
        assert!(TlvReader::new(&[1, 0, 0, 1, 0, 0]).is_err());
        assert!(TlvReader::new(&[2, 3, 0, 0]).is_err());
        assert!(TlvReader::default().check_result().is_err());
        assert!(TlvBuilder::new().put(1, vec![0; 65533]).build().is_err());
    }
}
