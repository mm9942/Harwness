//! Strict readback of one named isolation chain or its one expected rule.

use std::collections::BTreeMap;

use crate::batch::{IsolationMarker, NFTA_RULE_USERDATA, OWNER_TAG, TABLE_NAME};
use crate::error::{NftError, NftResult};
use crate::reply::parse_datagram;
use crate::uapi::*;
use crate::wire::{MessageHeader, NlWriter};

const NFT_MSG_GETTABLE: u16 = 1;
const NFT_MSG_GETCHAIN: u16 = 4;
const NFT_MSG_GETRULE: u16 = 7;
const NFT_MSG_NEWGEN: u16 = 15;
const NFT_MSG_GETGEN: u16 = 16;
const NFTA_GEN_ID: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_DUMP_INTR: u16 = 0x10;
const NLMSG_DONE: u16 = 3;
const NFGENMSG_LEN: usize = 4;

#[derive(Clone, Copy)]
pub(crate) enum Expected {
    Generation,
    Table,
    Chain { hook: u32 },
    Rule { kernel_id: u64, level: u32 },
}

impl Expected {
    fn request(self) -> u16 {
        nft(match self {
            Self::Generation => NFT_MSG_GETGEN,
            Self::Table => NFT_MSG_GETTABLE,
            Self::Chain { .. } => NFT_MSG_GETCHAIN,
            Self::Rule { .. } => NFT_MSG_GETRULE,
        })
    }

    fn reply(self) -> u16 {
        nft(match self {
            Self::Generation => NFT_MSG_NEWGEN,
            Self::Table => NFT_MSG_NEWTABLE,
            Self::Chain { .. } => NFT_MSG_NEWCHAIN,
            Self::Rule { .. } => NFT_MSG_NEWRULE,
        })
    }
}

pub(crate) struct Query<'a> {
    seq: u32,
    chain: &'a str,
    expected: Expected,
    seen: bool,
    generation: Option<u32>,
    marker: Option<IsolationMarker>,
    table_use: Option<u32>,
    completed: Option<bool>,
}

impl<'a> Query<'a> {
    pub(crate) fn new(seq: u32, chain: &'a str, expected: Expected) -> NftResult<Self> {
        if matches!(expected, Expected::Chain { .. } | Expected::Rule { .. })
            && (chain.is_empty() || chain.len() >= NFT_CHAIN_MAXNAMELEN)
        {
            return Err(malformed("invalid chain readback name"));
        }
        Ok(Self {
            seq,
            chain,
            expected,
            seen: false,
            generation: None,
            marker: None,
            table_use: None,
            completed: None,
        })
    }

    pub(crate) fn generation(&self) -> Option<u32> {
        self.generation
    }

    pub(crate) fn marker(&self) -> Option<IsolationMarker> {
        self.marker
    }

    pub(crate) fn table_use(&self) -> Option<u32> {
        self.table_use
    }

    fn family(&self) -> u8 {
        if matches!(self.expected, Expected::Generation) {
            NFPROTO_UNSPEC
        } else {
            NFPROTO_INET
        }
    }

    pub(crate) fn request(&self) -> NftResult<Vec<u8>> {
        let flags = match self.expected {
            Expected::Generation | Expected::Table | Expected::Chain { .. } => NLM_F_ACK,
            Expected::Rule { .. } => NLM_F_DUMP,
        };
        let mut writer = NlWriter::with_limit(512);
        let message = writer.begin_message(MessageHeader {
            msg_type: self.expected.request(),
            flags: NLM_F_REQUEST | flags,
            seq: self.seq,
            family: self.family(),
            res_id: 0,
        })?;
        match self.expected {
            Expected::Generation => (),
            Expected::Table => writer.attr_cstr(NFTA_TABLE_NAME, TABLE_NAME)?,
            Expected::Chain { .. } => {
                writer.attr_cstr(NFTA_CHAIN_TABLE, TABLE_NAME)?;
                writer.attr_cstr(NFTA_CHAIN_NAME, self.chain)?;
            }
            Expected::Rule { .. } => {
                writer.attr_cstr(NFTA_RULE_TABLE, TABLE_NAME)?;
                writer.attr_cstr(NFTA_RULE_CHAIN, self.chain)?;
            }
        }
        writer.end_message(message)?;
        Ok(writer.into_bytes())
    }

    pub(crate) fn accept(&mut self, datagram: &[u8]) -> NftResult<Option<bool>> {
        let mut bytes = datagram;
        while !bytes.is_empty() {
            let (header, payload, rest) = message(bytes)?;
            if header.seq == self.seq {
                self.accept_message(header, payload, &bytes[..NLMSG_HDRLEN + payload.len()])?;
            }
            bytes = rest;
        }
        Ok(self.completed)
    }

    fn accept_message(&mut self, header: Header, payload: &[u8], raw: &[u8]) -> NftResult<()> {
        if self.completed.is_some() || header.flags & NLM_F_DUMP_INTR != 0 {
            return Err(malformed("interrupted or repeated chain readback"));
        }
        match header.kind {
            NLMSG_ERROR => {
                let ack = parse_datagram(raw)?
                    .pop()
                    .ok_or_else(|| malformed("missing readback ACK"))?;
                if ack.echoed_type != self.expected.request() {
                    return Err(malformed("unrelated readback ACK"));
                }
                match (self.expected, ack.errno, self.seen) {
                    (Expected::Generation | Expected::Table | Expected::Chain { .. }, 0, true) => {
                        self.completed = Some(true);
                    }
                    (Expected::Table | Expected::Chain { .. }, ENOENT, false) => {
                        self.completed = Some(false);
                    }
                    (_, EPERM, _) => return Err(NftError::PermissionDenied),
                    (_, ENOBUFS, _) => return Err(NftError::NoBufferSpace),
                    (_, code, _) if code != 0 => return Err(NftError::Rejected { errno: code }),
                    _ => return Err(malformed("unexpected readback ACK")),
                }
            }
            NLMSG_DONE if matches!(self.expected, Expected::Rule { .. }) => {
                if !payload.is_empty() && payload != [0, 0, 0, 0] {
                    return Err(malformed("unsuccessful rule dump"));
                }
                self.completed = Some(self.seen);
            }
            kind if kind == self.expected.reply() && !self.seen => {
                let (nfgen, data) = payload
                    .split_first_chunk::<NFGENMSG_LEN>()
                    .ok_or_else(|| malformed("short nftables readback family"))?;
                let [family, version, g0, g1] = *nfgen;
                if family != self.family() || version != NFNETLINK_V0 {
                    return Err(malformed("foreign nftables family"));
                }
                let low = u32::from(u16::from_be_bytes([g0, g1]));
                self.generation = Some(low);
                match self.expected {
                    Expected::Generation => {
                        let mut attrs = Attrs::new(data)?;
                        let full = attrs
                            .take(NFTA_GEN_ID)?
                            .try_into()
                            .map(u32::from_be_bytes)
                            .map_err(|_| malformed("invalid nftables generation size"))?;
                        if full == 0 || full & 0xffff != low {
                            return Err(malformed("inconsistent nftables generation"));
                        }
                        attrs.optional(2, 4)?; // kernel's diagnostic process ID
                        if attrs
                            .0
                            .remove(&3)
                            .is_some_and(|name| name.len() > 16 || name.last() != Some(&0))
                        {
                            return Err(malformed("invalid generation process name"));
                        }
                        attrs.exact()?;
                        self.generation = Some(full);
                    }
                    Expected::Table => self.table_use = validate_table(data)?,
                    Expected::Chain { hook } => validate_chain(data, self.chain, hook)?,
                    Expected::Rule { kernel_id, level } => {
                        self.marker = validate_rule(data, self.chain, kernel_id, level)?;
                    }
                }
                self.seen = true;
            }
            _ => return Err(malformed("unexpected or extra nftables readback object")),
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Header {
    kind: u16,
    flags: u16,
    seq: u32,
}

fn message(bytes: &[u8]) -> NftResult<(Header, &[u8], &[u8])> {
    let (header, _) = bytes
        .split_first_chunk::<NLMSG_HDRLEN>()
        .ok_or_else(|| malformed("short readback message header"))?;
    let [l0, l1, l2, l3, t0, t1, f0, f1, s0, s1, s2, s3, ..] = *header;
    let length = usize::try_from(u32::from_ne_bytes([l0, l1, l2, l3]))
        .map_err(|_| malformed("invalid readback message length"))?;
    let payload = bytes
        .get(NLMSG_HDRLEN..length)
        .ok_or_else(|| malformed("short readback message payload"))?;
    let aligned = length
        .checked_next_multiple_of(NLMSG_ALIGNTO)
        .ok_or_else(|| malformed("invalid aligned readback length"))?;
    if aligned > bytes.len() && length != bytes.len() {
        return Err(malformed("short readback message padding"));
    }
    let rest = bytes.get(aligned..).unwrap_or_default();
    Ok((
        Header {
            kind: u16::from_ne_bytes([t0, t1]),
            flags: u16::from_ne_bytes([f0, f1]),
            seq: u32::from_ne_bytes([s0, s1, s2, s3]),
        },
        payload,
        rest,
    ))
}

const fn nft(kind: u16) -> u16 {
    (NFNL_SUBSYS_NFTABLES << 8) | kind
}

const fn malformed(reason: &'static str) -> NftError {
    NftError::MalformedReply { reason }
}

fn attributes(mut bytes: &[u8]) -> NftResult<Vec<(u16, &[u8])>> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let [l0, l1, t0, t1] = *bytes
            .first_chunk::<4>()
            .ok_or_else(|| malformed("short readback attribute header"))?;
        let length = usize::from(u16::from_ne_bytes([l0, l1]));
        let kind = u16::from_ne_bytes([t0, t1]) & 0x3fff;
        let payload = bytes
            .get(4..length)
            .ok_or_else(|| malformed("short readback attribute"))?;
        let aligned = length.next_multiple_of(NLA_ALIGNTO);
        bytes = bytes
            .get(aligned..)
            .ok_or_else(|| malformed("short readback attribute padding"))?;
        result.push((kind, payload));
    }
    Ok(result)
}

struct Attrs<'a>(BTreeMap<u16, &'a [u8]>);

impl<'a> Attrs<'a> {
    fn new(raw: &'a [u8]) -> NftResult<Self> {
        let mut attrs = BTreeMap::new();
        for (kind, value) in attributes(raw)? {
            if attrs.insert(kind, value).is_some() && !(kind == 3 && value.is_empty()) {
                return Err(malformed("duplicate readback attribute"));
            }
        }
        Ok(Self(attrs))
    }

    fn take(&mut self, kind: u16) -> NftResult<&'a [u8]> {
        self.0
            .remove(&kind)
            .ok_or_else(|| malformed("missing expected nftables attribute"))
    }

    fn text(&mut self, kind: u16, expected: &str) -> NftResult<()> {
        if self.take(kind)?.strip_suffix(&[0]) != Some(expected.as_bytes()) {
            return Err(malformed("wrong readback object name"));
        }
        Ok(())
    }

    fn be32(&mut self, kind: u16, expected: u32) -> NftResult<()> {
        if self.take(kind)? != expected.to_be_bytes() {
            return Err(malformed("wrong readback rule constant"));
        }
        Ok(())
    }

    fn nested(&mut self, kind: u16) -> NftResult<Attrs<'a>> {
        Attrs::new(self.take(kind)?)
    }

    fn optional(&mut self, kind: u16, length: usize) -> NftResult<()> {
        if self
            .0
            .remove(&kind)
            .is_some_and(|attr| attr.len() != length)
        {
            return Err(malformed("invalid readback metadata"));
        }
        Ok(())
    }

    fn exact(self) -> NftResult<()> {
        if !self.0.is_empty() {
            return Err(malformed("unexpected nftables readback attribute"));
        }
        Ok(())
    }
}

fn validate_table(raw: &[u8]) -> NftResult<Option<u32>> {
    let mut table = Attrs::new(raw)?;
    table.text(NFTA_TABLE_NAME, TABLE_NAME)?;
    table.be32(NFTA_TABLE_FLAGS, 0)?;
    let usage = table
        .0
        .remove(&3)
        .map(|count| {
            count
                .try_into()
                .map(u32::from_be_bytes)
                .map_err(|_| malformed("invalid table use count"))
        })
        .transpose()?;
    table.optional(4, 8)?; // handle
    table.optional(5, 0)?; // alignment pad
    table.exact()?;
    Ok(usage)
}

fn validate_chain(raw: &[u8], chain: &str, hook: u32) -> NftResult<()> {
    let mut chain_attrs = Attrs::new(raw)?;
    chain_attrs.text(NFTA_CHAIN_TABLE, TABLE_NAME)?;
    chain_attrs.text(NFTA_CHAIN_NAME, chain)?;
    chain_attrs.text(NFTA_CHAIN_TYPE, "filter")?;
    chain_attrs.be32(NFTA_CHAIN_POLICY, NF_ACCEPT)?;
    let mut hook_attrs = chain_attrs.nested(NFTA_CHAIN_HOOK)?;
    hook_attrs.be32(NFTA_HOOK_HOOKNUM, hook)?;
    hook_attrs.be32(NFTA_HOOK_PRIORITY, CHAIN_PRIORITY_FILTER)?;
    hook_attrs.exact()?;
    chain_attrs.optional(2, 8)?; // handle
    chain_attrs.optional(6, 4)?; // use count
    chain_attrs.optional(9, 0)?; // alignment pad
    if chain_attrs.0.contains_key(&10) {
        chain_attrs.be32(10, 1)?; // NFT_CHAIN_BASE, no offload
    }
    if let Some(counters) = chain_attrs.0.remove(&8) {
        validate_counter(Attrs::new(counters)?)?;
    }
    chain_attrs.exact()
}

fn validate_rule(
    raw: &[u8],
    chain: &str,
    kernel_id: u64,
    level: u32,
) -> NftResult<Option<IsolationMarker>> {
    let mut rule = Attrs::new(raw)?;
    rule.text(NFTA_RULE_TABLE, TABLE_NAME)?;
    rule.text(NFTA_RULE_CHAIN, chain)?;
    rule.optional(3, 8)?; // handle
    rule.optional(8, 0)?; // alignment pad
    let marker = rule
        .0
        .remove(&NFTA_RULE_USERDATA)
        .map(|data| {
            data.strip_prefix(OWNER_TAG)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| malformed("rule owned by a different writer"))
        })
        .transpose()?;
    let list = attributes(rule.take(NFTA_RULE_EXPRESSIONS)?)?;
    rule.exact()?;
    let [
        (NFTA_LIST_ELEM, socket),
        (NFTA_LIST_ELEM, compare),
        (NFTA_LIST_ELEM, counter),
        (NFTA_LIST_ELEM, immediate),
    ] = list.as_slice()
    else {
        return Err(malformed("wrong isolation expression list"));
    };

    let mut socket = expression(socket, "socket")?;
    socket.be32(NFTA_SOCKET_KEY, NFT_SOCKET_CGROUPV2)?;
    socket.be32(NFTA_SOCKET_DREG, NFT_REG_1)?;
    socket.be32(NFTA_SOCKET_LEVEL, level)?;
    socket.exact()?;

    let mut compare = expression(compare, "cmp")?;
    compare.be32(NFTA_CMP_SREG, NFT_REG_1)?;
    compare.be32(NFTA_CMP_OP, NFT_CMP_EQ)?;
    let mut data = compare.nested(NFTA_CMP_DATA)?;
    if data.take(NFTA_DATA_VALUE)? != kernel_id.to_ne_bytes() {
        return Err(malformed("isolation rule's kernel ID differs"));
    }
    data.exact()?;
    compare.exact()?;

    validate_counter(expression(counter, "counter")?)?;
    let mut immediate = expression(immediate, "immediate")?;
    immediate.be32(NFTA_IMMEDIATE_DREG, NFT_REG_VERDICT)?;
    let mut data = immediate.nested(NFTA_IMMEDIATE_DATA)?;
    let mut verdict = data.nested(NFTA_DATA_VERDICT)?;
    verdict.be32(NFTA_VERDICT_CODE, NF_DROP)?;
    verdict.exact()?;
    data.exact()?;
    immediate.exact()?;
    Ok(marker)
}

fn expression<'a>(raw: &'a [u8], name: &str) -> NftResult<Attrs<'a>> {
    let mut expression = Attrs::new(raw)?;
    expression.text(NFTA_EXPR_NAME, name)?;
    let data = expression.nested(NFTA_EXPR_DATA)?;
    expression.exact()?;
    Ok(data)
}

fn validate_counter(mut counter: Attrs<'_>) -> NftResult<()> {
    counter.optional(1, 8)?;
    counter.optional(2, 8)?;
    counter.optional(3, 0)?;
    counter.exact()
}

#[cfg(test)]
#[path = "readback_tests.rs"]
mod tests;
