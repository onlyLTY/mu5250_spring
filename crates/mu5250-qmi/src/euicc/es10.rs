//! SGP.22 ES10。原样中继服务器和 eUICC 的 DER 签名对象。
use super::{
    ber::{constructed, integer, parse, read, tlv, unsigned, Node},
    EuiccManager,
};
use crate::uim::{bcd, decode_bcd};
use anyhow::{bail, ensure, Context, Result};
use mu5250_proto::esim::{
    EsimNotification, EsimProfile, EuiccInfo, NotificationOperation, ProfileClass, ProfileState,
    SimSlot,
};
use sha2::{Digest, Sha256};

pub struct ServerAuth {
    pub signed: Vec<u8>,
    pub signature: Vec<u8>,
    pub ci_key: Vec<u8>,
    pub certificate: Vec<u8>,
}
pub struct DownloadAuth {
    pub signed: Vec<u8>,
    pub signature: Vec<u8>,
    pub certificate: Vec<u8>,
    pub metadata: Vec<u8>,
}
pub struct PendingNotification {
    pub metadata: EsimNotification,
    pub signed: Vec<u8>,
}
pub struct Installation {
    pub transaction_id: Vec<u8>,
    pub notification: PendingNotification,
}

pub fn parse_eid(data: &[u8]) -> Result<String> {
    let v = parse(data)?.expect(0xbf3e)?.child(0x5a)?.value;
    ensure!(
        v.len() == 16 && v.iter().all(|b| b & 15 < 10 && b >> 4 < 10),
        "EID 应为 32 位十进制数"
    );
    Ok(hex::encode(v))
}
pub fn parse_info2(data: &[u8], slot: SimSlot, eid: String) -> Result<EuiccInfo> {
    let root = parse(data)?.expect(0xbf22)?;
    let sgp22_version = match root.find(0x82)?.map(|n| n.value) {
        None => None,
        Some([major, minor, revision]) => Some(format!("{major}.{minor}.{revision}")),
        Some(_) => bail!("SGP.22 版本长度无效"),
    };
    let mut free_nvm_bytes = None;
    if let Some(resource) = root.find(0x84)? {
        let fields = resource.find(0xff21)?.unwrap_or(resource);
        free_nvm_bytes = fields.find(0x82)?.map(|n| unsigned(n.value)).transpose()?;
    }
    Ok(EuiccInfo {
        slot,
        eid,
        sgp22_version,
        free_nvm_bytes,
    })
}
fn iccid_field(iccid: &str) -> Result<Vec<u8>> {
    ensure!((18..=20).contains(&iccid.len()), "ICCID 长度无效");
    let mut bytes = bcd(iccid)?;
    bytes.resize(10, 0xff);
    tlv(0x5a, bytes)
}
fn iccid(node: Node<'_>) -> Result<String> {
    let s = decode_bcd(node.value)?;
    ensure!((18..=20).contains(&s.len()), "卡返回无效 ICCID");
    Ok(s)
}
fn choice(node: Node<'_>) -> Result<Node<'_>> {
    if let Some(ok) = node.find(0xa0)? {
        return Ok(ok);
    }
    if let Some(error) = node.find(0x81)? {
        bail!("ES10 {:X} 错误码 {}", node.tag, error.number()?)
    }
    bail!("ES10 {:X} 返回失败", node.tag)
}
pub fn parse_profiles(data: &[u8]) -> Result<Vec<EsimProfile>> {
    let list = choice(parse(data)?.expect(0xbf2d)?)?;
    list.children()?
        .into_iter()
        .map(|node| {
            node.expect(0xe3)?;
            let text = |tag| node.find(tag)?.map(Node::text).transpose();
            Ok(EsimProfile {
                iccid: iccid(node.child(0x5a)?)?,
                isd_p_aid: hex::encode_upper(node.child(0x4f)?.value),
                state: match node.child(0x9f70)?.number()? {
                    0 => ProfileState::Disabled,
                    1 => ProfileState::Enabled,
                    v => bail!("未知 Profile 状态 {v}"),
                },
                provider: text(0x91)?.unwrap_or_default(),
                name: text(0x92)?.unwrap_or_default(),
                nickname: text(0x90)?.filter(|s| !s.is_empty()),
                class: match node.find(0x95)?.map(Node::number).transpose()?.unwrap_or(2) {
                    0 => ProfileClass::Test,
                    1 => ProfileClass::Provisioning,
                    2 => ProfileClass::Operational,
                    v => bail!("未知 Profile 类别 {v}"),
                },
            })
        })
        .collect()
}
fn notification(node: Node<'_>) -> Result<EsimNotification> {
    node.expect(0xbf2f)?;
    let operation = match node.child(0x81)?.value {
        [_, 0x80] => NotificationOperation::Install,
        [_, 0x40] => NotificationOperation::Enable,
        [_, 0x20] => NotificationOperation::Disable,
        [_, 0x10] => NotificationOperation::Delete,
        _ => bail!("未知 eSIM 通知类型"),
    };
    Ok(EsimNotification {
        operation,
        sequence: node.child(0x80)?.number()?,
        address: node.child(0x0c)?.text()?,
        iccid: node.find(0x5a)?.map(iccid).transpose()?,
    })
}
fn pending(node: Node<'_>) -> Result<PendingNotification> {
    let container = match node.tag {
        0xbf37 => node.child(0xbf27)?,
        0x30 => node,
        _ => bail!("未知待上报通知结构"),
    };
    Ok(PendingNotification {
        metadata: notification(container.child(0xbf2f)?)?,
        signed: node.raw.to_vec(),
    })
}
pub fn confirmation_hash(code: &str, transaction: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(Sha256::digest(code.as_bytes()))
        .chain_update(transaction)
        .finalize()
        .into()
}
fn device_info(imei: &str) -> Result<Vec<u8>> {
    ensure!(
        imei.len() == 15 && imei.bytes().all(|b| b.is_ascii_digit()),
        "DMS IMEI 格式错误"
    );
    let mut encoded = bcd(imei)?;
    encoded[7] = encoded[7].rotate_left(4);
    let capabilities = constructed(
        0xa1,
        &[
            tlv(0x85, [15, 0, 0])?,
            tlv(0x88, [15, 0, 0])?,
            tlv(0x89, [15, 0, 0])?,
        ],
    )?;
    constructed(
        0xa1,
        &[tlv(0x80, &encoded[..4])?, capabilities, tlv(0x82, encoded)?],
    )
}

/// SGP.22 §2.5.5。先验证整个 BPP 结构，再向卡写入任何一段。
pub fn bpp_segments(data: &[u8]) -> Result<Vec<&[u8]>> {
    let outer = parse(data)?.expect(0xbf36)?;
    let mut input = outer.value;
    let secure = read(&mut input)?.expect(0xbf23)?;
    let mut out = vec![&data[..outer.header().len() + secure.raw.len()]];
    for (seq, tag) in [(0xa0, 0x87), (0xa1, 0x88), (0xa2, 0x87), (0xa3, 0x86)] {
        if seq == 0xa2 && input.first() != Some(&0xa2) {
            continue;
        }
        let container = read(&mut input)?.expect(seq)?;
        let mut children = container.value;
        ensure!(!children.is_empty(), "BPP 序列为空");
        if tag == 0x87 {
            let first = read(&mut children)?.expect(tag)?;
            out.push(&container.raw[..container.header().len() + first.raw.len()]);
        } else {
            out.push(container.header())
        }
        while !children.is_empty() {
            out.push(read(&mut children)?.expect(tag)?.raw);
        }
    }
    ensure!(
        input.is_empty() && out.iter().all(|s| s.len() <= 255 * 256),
        "BPP 分段无效"
    );
    Ok(out)
}
fn parse_installation(data: &[u8]) -> Result<Installation> {
    let pir = parse(data)?.expect(0xbf37)?;
    let body = pir.child(0xbf27)?;
    let result = body.child(0xa2)?;
    if let Some(error) = result.find(0xa1)? {
        bail!(
            "安装失败，命令 {}，原因 {}",
            error.child(0x80)?.number()?,
            error.child(0x81)?.number()?
        )
    }
    result.child(0xa0)?;
    Ok(Installation {
        transaction_id: body.child(0x80)?.value.to_vec(),
        notification: pending(pir)?,
    })
}

impl EuiccManager {
    async fn command(&mut self, tag: u32, body: &[u8]) -> Result<Vec<u8>> {
        let data = self.channel.store_data(&tlv(tag, body)?).await?;
        parse(&data)?.expect(tag)?;
        Ok(data)
    }
    async fn operation(&mut self, tag: u32, body: &[u8]) -> Result<()> {
        let data = self.command(tag, body).await?;
        let code = parse(&data)?.child(0x80)?.number()?;
        ensure!(
            code == 0 || tag == 0xbf30 && code == 1,
            "ES10 {tag:X} 错误码 {code}"
        );
        Ok(())
    }
    pub async fn configured_addresses(&mut self) -> Result<(Option<String>, String)> {
        let r = self.command(0xbf3c, &[]).await?;
        let node = parse(&r)?;
        Ok((
            node.find(0x80)?.map(Node::text).transpose()?,
            node.child(0x81)?.text()?,
        ))
    }
    pub async fn set_default_dp_address(&mut self, domain: &str) -> Result<()> {
        if !domain.is_empty() {
            super::es9::validate_host(domain)?
        }
        self.operation(0xbf3f, &tlv(0x80, domain)?).await
    }
    pub async fn get_eid(&mut self) -> Result<String> {
        parse_eid(&self.command(0xbf3e, &[0x5c, 1, 0x5a]).await?)
    }
    pub async fn get_euicc_info1(&mut self) -> Result<Vec<u8>> {
        self.command(0xbf20, &[]).await
    }
    pub async fn get_euicc_info2(&mut self) -> Result<Vec<u8>> {
        self.command(0xbf22, &[]).await
    }
    pub async fn info(&mut self) -> Result<EuiccInfo> {
        let eid = self.get_eid().await?;
        parse_info2(&self.get_euicc_info2().await?, self.slot(), eid)
    }
    pub async fn get_profiles_info(&mut self) -> Result<Vec<EsimProfile>> {
        parse_profiles(&self.command(0xbf2d, &[]).await?)
    }
    async fn set_enabled(&mut self, iccid: &str, enabled: bool) -> Result<()> {
        let body = [tlv(0xa0, iccid_field(iccid)?)?, tlv(0x81, [255])?].concat();
        self.operation(if enabled { 0xbf31 } else { 0xbf32 }, &body)
            .await
    }
    pub async fn enable_profile(&mut self, iccid: &str) -> Result<()> {
        self.set_enabled(iccid, true).await
    }
    pub async fn disable_profile(&mut self, iccid: &str) -> Result<()> {
        self.set_enabled(iccid, false).await
    }
    pub async fn delete_profile(&mut self, iccid: &str) -> Result<()> {
        self.operation(0xbf33, &iccid_field(iccid)?).await
    }
    pub async fn set_nickname(&mut self, iccid: &str, nickname: &str) -> Result<()> {
        ensure!(nickname.chars().count() <= 64, "昵称超过 64 个字符");
        self.operation(
            0xbf29,
            &[iccid_field(iccid)?, tlv(0x90, nickname)?].concat(),
        )
        .await
    }
    pub async fn list_notifications(&mut self) -> Result<Vec<EsimNotification>> {
        let r = self.command(0xbf28, &[]).await?;
        choice(parse(&r)?)?
            .children()?
            .into_iter()
            .map(notification)
            .collect()
    }
    pub async fn retrieve_notifications_list(
        &mut self,
        sequence: Option<u32>,
    ) -> Result<Vec<PendingNotification>> {
        let body = sequence
            .map(|n| tlv(0xa0, tlv(0x80, integer(n))?))
            .transpose()?
            .unwrap_or_default();
        let r = self.command(0xbf2b, &body).await?;
        choice(parse(&r)?)?
            .children()?
            .into_iter()
            .map(pending)
            .collect()
    }
    pub async fn remove_notification(&mut self, sequence: u32) -> Result<()> {
        self.operation(0xbf30, &tlv(0x80, integer(sequence))?).await
    }
    pub async fn get_euicc_challenge(&mut self) -> Result<[u8; 16]> {
        let r = self.command(0xbf2e, &[]).await?;
        Ok(parse(&r)?.child(0x80)?.value.try_into()?)
    }
    pub async fn authenticate_server(
        &mut self,
        auth: &ServerAuth,
        matching_id: &str,
        imei: &str,
    ) -> Result<Vec<u8>> {
        let ctx = constructed(0xa0, &[tlv(0x80, matching_id)?, device_info(imei)?])?;
        let body = [
            auth.signed.as_slice(),
            &auth.signature,
            &auth.ci_key,
            &auth.certificate,
            &ctx,
        ]
        .concat();
        let response = self.command(0xbf38, &body).await?;
        choice(parse(&response)?)?;
        Ok(response)
    }
    pub async fn prepare_download(
        &mut self,
        auth: &DownloadAuth,
        transaction: &[u8],
        code: Option<&str>,
    ) -> Result<Vec<u8>> {
        let signed = parse(&auth.signed)?.expect(0x30)?;
        ensure!(
            signed.child(0x80)?.value == transaction,
            "PrepareDownload 事务号不一致"
        );
        let mut body = [auth.signed.as_slice(), &auth.signature].concat();
        if signed.child(1)?.number()? != 0 {
            let code = code
                .filter(|s| !s.is_empty())
                .context("SM-DP+ 要求确认码")?;
            body.extend(tlv(4, confirmation_hash(code, transaction))?);
        }
        body.extend(&auth.certificate);
        let response = self.command(0xbf21, &body).await?;
        choice(parse(&response)?)?;
        Ok(response)
    }
    pub async fn load_bound_profile_package(&mut self, package: &[u8]) -> Result<Installation> {
        let segments = bpp_segments(package)?;
        for (i, segment) in segments.iter().enumerate() {
            let response = self.channel.store_data(segment).await?;
            if !response.is_empty() {
                let installed = parse_installation(&response)?;
                ensure!(i + 1 == segments.len(), "BPP 尚未传完就收到成功响应");
                return Ok(installed);
            }
        }
        bail!("eUICC 未返回安装结果")
    }
    pub async fn cancel_session(&mut self, transaction: &[u8], reason: u8) -> Result<Vec<u8>> {
        let body = [tlv(0x80, transaction)?, tlv(0x81, [reason])?].concat();
        let response = self.command(0xbf41, &body).await?;
        choice(parse(&response)?)?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eid_and_ext_card_resource() {
        let id = "89049032000000000000000000000001";
        let eid = hex::decode(format!("BF3E125A10{id}")).unwrap();
        let info2 = hex::decode("BF221082030206018409810100820400010002").unwrap();
        let info = parse_info2(&info2, SimSlot::Slot2, parse_eid(&eid).unwrap()).unwrap();
        assert_eq!(info.eid, id);
        assert_eq!(info.sgp22_version.as_deref(), Some("2.6.1"));
        assert_eq!(info.free_nvm_bytes, Some(65538));
    }
    #[test]
    fn profile_fields() {
        let iccid = "8986001234567890123";
        let p = constructed(
            0xe3,
            &[
                iccid_field(iccid).unwrap(),
                tlv(0x4f, [0xa0, 0, 0, 0, 1]).unwrap(),
                tlv(0x9f70, [1]).unwrap(),
                tlv(0x90, "工作").unwrap(),
                tlv(0x91, "联通").unwrap(),
                tlv(0x92, "主卡").unwrap(),
                tlv(0x95, [2]).unwrap(),
            ],
        )
        .unwrap();
        let data = tlv(0xbf2d, tlv(0xa0, p).unwrap()).unwrap();
        let list = parse_profiles(&data).unwrap();
        assert_eq!(
            list[0],
            EsimProfile {
                iccid: iccid.to_string(),
                isd_p_aid: "A000000001".into(),
                state: ProfileState::Enabled,
                provider: "联通".into(),
                name: "主卡".into(),
                nickname: Some("工作".into()),
                class: ProfileClass::Operational
            }
        );
        assert!(parse_profiles(&[0xbf, 0x2d, 3, 0x81, 1, 1]).is_err());
    }
    #[test]
    fn sbpp_preserves_input_and_resets_each_sequence() {
        let v = hex::decode("BF361ABF2300A003870101A106880102880103A203870104A303860105").unwrap();
        let parts = bpp_segments(&v).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [6, 5, 2, 3, 3, 5, 2, 3]
        );
        assert_eq!(parts.concat(), v);
        assert!(bpp_segments(&v[..v.len() - 1]).is_err())
    }
}
