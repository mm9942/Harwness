//! Strict validation of a single owned nftables rule observation.

use crate::uapi::*;
use crate::{CgroupRule, NftError, NftResult, TABLE_NAME};

const MAX_RULE_ROW_LEN: usize = 1024;
/// Linux netlink.h: marks a row in a multipart reply.
pub(crate) const NLM_F_MULTI: u16 = 0x02;
/// Linux nf_tables.h, enum nft_rule_attributes.
pub(crate) const NFTA_RULE_HANDLE: u16 = 3;
const NFTA_RULE_POSITION: u16 = 6;
const NFTA_RULE_PAD: u16 = 8;
/// Linux nf_tables.h, enum nft_counter_attributes.
pub(crate) const NFTA_COUNTER_BYTES: u16 = 1;
pub(crate) const NFTA_COUNTER_PACKETS: u16 = 2;
pub(crate) const NFTA_COUNTER_PAD: u16 = 3;

const fn invalid() -> NftError {
    NftError::MalformedReply {
        reason: "rule row differs from the owned cgroup drop rule",
    }
}

/// Identifies which of the target's two owned chain names to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedRuleDirection {
    /// Match the exact `i_` chain name.
    Input,
    /// Match the exact `o_` chain name.
    Output,
}

/// Checks one complete `NFT_MSG_NEWRULE` row against an expected drop rule.
///
/// The caller must receive the row untruncated on a dedicated Netlink socket
/// and authenticate its sender using the kernel sender address. The header's
/// recipient port ID is correlation data and does not authenticate the sender.
///
/// Success identifies this row only. Table ownership flags, chain hooks and
/// a consistent whole dump require additional evidence. This function does
/// not reconcile or authorize any mutation.
///
/// # Errors
/// Returns [`NftError::MalformedReply`] when the row cannot be matched exactly.
pub fn verify_observed_drop_rule(
    row: &[u8],
    sequence: u32,
    port_id: u32,
    target: &CgroupRule,
    direction: ObservedRuleDirection,
) -> NftResult<()> {
    if row.len() > MAX_RULE_ROW_LEN {
        return Err(invalid());
    }
    let (length, rest) = word::<4>(row)?;
    let (kind, rest) = word::<2>(rest)?;
    let (flags, rest) = word::<2>(rest)?;
    let (seq, rest) = word::<4>(rest)?;
    let (port, rest) = word::<4>(rest)?;
    let (nfgenmsg, payload) = word::<4>(rest)?;
    if usize::try_from(u32::from_ne_bytes(length)) != Ok(row.len())
        || u16::from_ne_bytes(kind) != ((NFNL_SUBSYS_NFTABLES << 8) | NFT_MSG_NEWRULE)
        || u16::from_ne_bytes(flags) & !NLM_F_MULTI != 0
        || u32::from_ne_bytes(seq) != sequence
        || u32::from_ne_bytes(port) != port_id
        || !nfgenmsg.starts_with(&[NFPROTO_INET, NFNETLINK_V0])
    {
        return Err(invalid());
    }

    let [table, chain, handle, expressions, position] = fields(
        payload,
        [
            leaf(NFTA_RULE_TABLE),
            leaf(NFTA_RULE_CHAIN),
            leaf(NFTA_RULE_HANDLE),
            nest(NFTA_RULE_EXPRESSIONS),
            leaf(NFTA_RULE_POSITION),
        ],
        Some(NFTA_RULE_PAD),
    )?;
    let expected_chain = match direction {
        ObservedRuleDirection::Input => target.input_chain(),
        ObservedRuleDirection::Output => target.output_chain(),
    };
    check_name(required(table)?, TABLE_NAME)?;
    check_name(required(chain)?, &expected_chain)?;
    if u64::from_be_bytes(exact(required(handle)?)?) == 0 {
        return Err(invalid());
    }
    if let Some(position) = position {
        let _: [u8; 8] = exact(position)?;
    }

    let mut list = required(expressions)?;
    let socket = expression(&mut list, "socket")?;
    let cmp = expression(&mut list, "cmp")?;
    let counter = expression(&mut list, "counter")?;
    let immediate = expression(&mut list, "immediate")?;
    if !list.is_empty() {
        return Err(invalid());
    }

    let [key, dreg, level] = fields(
        socket,
        [
            leaf(NFTA_SOCKET_KEY),
            leaf(NFTA_SOCKET_DREG),
            leaf(NFTA_SOCKET_LEVEL),
        ],
        None,
    )?;
    check_u32(key, NFT_SOCKET_CGROUPV2)?;
    check_u32(dreg, NFT_REG_1)?;
    check_u32(level, target.level())?;

    let [sreg, op, data] = fields(
        cmp,
        [
            leaf(NFTA_CMP_SREG),
            leaf(NFTA_CMP_OP),
            nest(NFTA_CMP_DATA),
        ],
        None,
    )?;
    check_u32(sreg, NFT_REG_1)?;
    check_u32(op, NFT_CMP_EQ)?;
    let [value] = fields(required(data)?, [leaf(NFTA_DATA_VALUE)], None)?;
    if required(value)? != target.kernel_id().to_ne_bytes() {
        return Err(invalid());
    }

    let [bytes, packets] = fields(
        counter,
        [leaf(NFTA_COUNTER_BYTES), leaf(NFTA_COUNTER_PACKETS)],
        Some(NFTA_COUNTER_PAD),
    )?;
    let _: [u8; 8] = exact(required(bytes)?)?;
    let _: [u8; 8] = exact(required(packets)?)?;

    let [dreg, data] = fields(
        immediate,
        [leaf(NFTA_IMMEDIATE_DREG), nest(NFTA_IMMEDIATE_DATA)],
        None,
    )?;
    check_u32(dreg, NFT_REG_VERDICT)?;
    let [verdict] = fields(required(data)?, [nest(NFTA_DATA_VERDICT)], None)?;
    let [code] = fields(required(verdict)?, [leaf(NFTA_VERDICT_CODE)], None)?;
    check_u32(code, NF_DROP)
}

fn expression<'a>(list: &mut &'a [u8], name: &str) -> NftResult<&'a [u8]> {
    let (tag, payload) = attribute(list)?;
    if !nest(NFTA_LIST_ELEM).matches(tag) {
        return Err(invalid());
    }
    let [reported_name, data] = fields(
        payload,
        [leaf(NFTA_EXPR_NAME), nest(NFTA_EXPR_DATA)],
        None,
    )?;
    check_name(required(reported_name)?, name)?;
    required(data)
}

fn check_name(payload: &[u8], name: &str) -> NftResult<()> {
    if payload.strip_suffix(&[0]) != Some(name.as_bytes()) {
        return Err(invalid());
    }
    Ok(())
}

fn check_u32(payload: Option<&[u8]>, expected: u32) -> NftResult<()> {
    if required(payload)? != expected.to_be_bytes() {
        return Err(invalid());
    }
    Ok(())
}

fn required(payload: Option<&[u8]>) -> NftResult<&[u8]> {
    payload.ok_or_else(invalid)
}

fn exact<const N: usize>(payload: &[u8]) -> NftResult<[u8; N]> {
    payload.try_into().map_err(|_| invalid())
}

fn word<const N: usize>(bytes: &[u8]) -> NftResult<([u8; N], &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<N>().ok_or_else(invalid)?;
    Ok((*head, rest))
}

struct Field {
    kind: u16,
    nested: bool,
}

impl Field {
    fn matches(&self, tag: u16) -> bool {
        // Kernel dump producers may omit the nested flag. The child schema
        // is always checked, and other flags are never accepted.
        tag == self.kind || self.nested && tag == (self.kind | NLA_F_NESTED)
    }
}

fn leaf(kind: u16) -> Field {
    Field { kind, nested: false }
}

fn nest(kind: u16) -> Field {
    Field { kind, nested: true }
}

fn fields<const N: usize>(
    mut bytes: &[u8],
    schema: [Field; N],
    pad: Option<u16>,
) -> NftResult<[Option<&[u8]>; N]> {
    let mut values = [None; N];
    let mut padding = 0;
    while !bytes.is_empty() {
        let (tag, value) = attribute(&mut bytes)?;
        if Some(tag) == pad {
            if !value.is_empty() || padding == 2 {
                return Err(invalid());
            }
            padding += 1;
            continue;
        }
        let (_, slot) = schema
            .iter()
            .zip(values.iter_mut())
            .find(|(field, _)| field.matches(tag))
            .ok_or_else(invalid)?;
        if slot.replace(value).is_some() {
            return Err(invalid());
        }
    }
    Ok(values)
}

fn attribute<'a>(bytes: &mut &'a [u8]) -> NftResult<(u16, &'a [u8])> {
    let (length, rest) = word::<2>(bytes)?;
    let (tag, rest) = word::<2>(rest)?;
    let length = usize::from(u16::from_ne_bytes(length));
    let payload_len = length.checked_sub(4).ok_or_else(invalid)?;
    let aligned = length.checked_next_multiple_of(NLA_ALIGNTO).ok_or_else(invalid)?;
    let (payload, following) = rest.split_at_checked(payload_len).ok_or_else(invalid)?;
    let (padding, tail) = following.split_at_checked(aligned - length).ok_or_else(invalid)?;
    if padding.iter().any(|byte| *byte != 0) {
        return Err(invalid());
    }
    *bytes = tail;
    Ok((u16::from_ne_bytes(tag), payload))
}
