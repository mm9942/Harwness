use crate::rule_readback::{
    NFTA_COUNTER_BYTES, NFTA_COUNTER_PACKETS, NFTA_COUNTER_PAD, NFTA_RULE_HANDLE, NLM_F_MULTI,
    ObservedRuleDirection, verify_observed_drop_rule,
};
use crate::uapi::*;
use crate::wire::{MessageHeader, NlWriter};
use crate::{CgroupRule, NftResult, TABLE_NAME};

const ID: u64 = 0x0102_0304_0506_0708;
const LEVEL: u32 = 2;
const SEQ: u32 = 51;

fn expression(
    writer: &mut NlWriter,
    name: &str,
    build: impl FnOnce(&mut NlWriter) -> NftResult<()>,
) -> NftResult<()> {
    let element = writer.begin_nested(NFTA_LIST_ELEM)?;
    writer.attr_cstr(NFTA_EXPR_NAME, name)?;
    let data = writer.begin_nested(NFTA_EXPR_DATA)?;
    build(writer)?;
    writer.end_nested(data)?;
    writer.end_nested(element)
}

fn row(verdict_code: u32, duplicate_counter: bool, unknown_rule_field: bool) -> NftResult<Vec<u8>> {
    let mut writer = NlWriter::with_limit(1024);
    let msg = writer.begin_message(MessageHeader {
        msg_type: (NFNL_SUBSYS_NFTABLES << 8) | NFT_MSG_NEWRULE,
        flags: NLM_F_MULTI,
        seq: SEQ,
        family: NFPROTO_INET,
        res_id: 57,
    })?;
    writer.attr_cstr(NFTA_RULE_CHAIN, "o_6a6f62")?;
    writer.attr_cstr(NFTA_RULE_TABLE, TABLE_NAME)?;
    writer.attr_bytes(NFTA_RULE_HANDLE, &3u64.to_be_bytes())?;
    if unknown_rule_field {
        writer.attr_bytes(7, b"userdata")?;
    }
    let expressions = writer.begin_nested(NFTA_RULE_EXPRESSIONS)?;
    expression(&mut writer, "socket", |writer| {
        writer.attr_be32(NFTA_SOCKET_KEY, NFT_SOCKET_CGROUPV2)?;
        writer.attr_be32(NFTA_SOCKET_DREG, NFT_REG_1)?;
        writer.attr_be32(NFTA_SOCKET_LEVEL, LEVEL)
    })?;
    expression(&mut writer, "cmp", |writer| {
        writer.attr_be32(NFTA_CMP_SREG, NFT_REG_1)?;
        writer.attr_be32(NFTA_CMP_OP, NFT_CMP_EQ)?;
        let data = writer.begin_nested(NFTA_CMP_DATA)?;
        writer.attr_bytes(NFTA_DATA_VALUE, &ID.to_ne_bytes())?;
        writer.end_nested(data)
    })?;
    expression(&mut writer, "counter", |writer| {
        writer.attr_bytes(NFTA_COUNTER_PAD, &[])?;
        writer.attr_bytes(NFTA_COUNTER_BYTES, &1024u64.to_be_bytes())?;
        writer.attr_bytes(NFTA_COUNTER_PAD, &[])?;
        writer.attr_bytes(NFTA_COUNTER_PACKETS, &10u64.to_be_bytes())?;
        if duplicate_counter {
            writer.attr_bytes(NFTA_COUNTER_PACKETS, &10u64.to_be_bytes())?;
        }
        Ok(())
    })?;
    expression(&mut writer, "immediate", |writer| {
        writer.attr_be32(NFTA_IMMEDIATE_DREG, NFT_REG_VERDICT)?;
        let data = writer.begin_nested(NFTA_IMMEDIATE_DATA)?;
        let verdict = writer.begin_nested(NFTA_DATA_VERDICT)?;
        writer.attr_be32(NFTA_VERDICT_CODE, verdict_code)?;
        writer.end_nested(verdict)?;
        writer.end_nested(data)
    })?;
    writer.end_nested(expressions)?;
    writer.end_message(msg)?;
    Ok(writer.into_bytes())
}

#[test]
fn observed_drop_row_requires_exact_expectation() -> NftResult<()> {
    let row = row(NF_DROP, false, false)?;
    let target = CgroupRule::new(ID, LEVEL, "6a6f62")?;
    verify_observed_drop_rule(&row, SEQ, 0, &target, ObservedRuleDirection::Output)?;
    assert!(
        verify_observed_drop_rule(&row, SEQ + 1, 0, &target, ObservedRuleDirection::Output)
            .is_err()
    );
    assert!(
        verify_observed_drop_rule(&row, SEQ, 1, &target, ObservedRuleDirection::Output).is_err()
    );
    assert!(
        verify_observed_drop_rule(&row, SEQ, 0, &target, ObservedRuleDirection::Input).is_err()
    );
    for wrong in [
        CgroupRule::new(ID + 1, LEVEL, "6a6f62")?,
        CgroupRule::new(ID, LEVEL + 1, "6a6f62")?,
        CgroupRule::new(ID, LEVEL, "6a6f63")?,
    ] {
        assert!(
            verify_observed_drop_rule(&row, SEQ, 0, &wrong, ObservedRuleDirection::Output).is_err()
        );
    }
    Ok(())
}

#[test]
fn observed_drop_row_rejects_interrupted_ambiguous_and_unknown_rows() -> NftResult<()> {
    let target = CgroupRule::new(ID, LEVEL, "6a6f62")?;
    let verify =
        |row: &[u8]| verify_observed_drop_rule(row, SEQ, 0, &target, ObservedRuleDirection::Output);
    let valid = row(NF_DROP, false, false)?;
    for invalid in [
        row(NF_ACCEPT, false, false)?,
        row(NF_DROP, true, false)?,
        row(NF_DROP, false, true)?,
        [valid.as_slice(), valid.as_slice()].concat(),
        valid[..valid.len() - 1].to_vec(),
    ] {
        assert!(verify(&invalid).is_err());
    }
    let mut interrupted = valid;
    interrupted[6..8].copy_from_slice(&(NLM_F_MULTI | 0x10).to_ne_bytes());
    assert!(verify(&interrupted).is_err());
    Ok(())
}
