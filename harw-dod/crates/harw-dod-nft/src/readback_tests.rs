use super::*;
use crate::batch::isolate_batch;
use crate::rule::CgroupRule;

fn rule_payload(batch: &[u8]) -> NftResult<&[u8]> {
    let mut messages = batch;
    while !messages.is_empty() {
        let (header, bytes, remaining) = message(messages)?;
        if header.kind == nft(NFT_MSG_NEWRULE) {
            return Ok(&bytes[NFGENMSG_LEN..]);
        }
        messages = remaining;
    }
    Err(malformed("fixture contains no rule"))
}

#[test]
fn rule_readback_binds_kernel_id_level_and_chain() -> NftResult<()> {
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let encoded = isolate_batch(&rule, 100)?;
    let payload = rule_payload(encoded.as_bytes())?;
    validate_rule(payload, "o_aa", 0x8080, 3)?;
    for (chain, kernel, level) in [
        ("i_aa", 0x8080, 3),
        ("o_aa", 0x8081, 3),
        ("o_aa", 0x8080, 4),
    ] {
        assert!(validate_rule(payload, chain, kernel, level).is_err());
    }
    assert!(validate_rule(&payload[..payload.len() - 1], "o_aa", 0x8080, 3).is_err());
    Ok(())
}

#[test]
fn interrupted_and_wrong_sequence_dumps_cannot_confirm_a_rule() -> NftResult<()> {
    let mut query = Query::new(
        20,
        "o_aa",
        Expected::Rule {
            kernel_id: 0x8080,
            level: 3,
        },
    )?;
    let mut writer = NlWriter::with_limit(128);
    let response = writer.begin_message(MessageHeader {
        msg_type: NLMSG_DONE,
        flags: NLM_F_DUMP_INTR,
        seq: 19,
        family: NFPROTO_INET,
        res_id: 0,
    })?;
    writer.end_message(response)?;
    assert_eq!(query.accept(&writer.into_bytes())?, None);

    let mut writer = NlWriter::with_limit(128);
    let response = writer.begin_message(MessageHeader {
        msg_type: NLMSG_DONE,
        flags: NLM_F_DUMP_INTR,
        seq: 20,
        family: NFPROTO_INET,
        res_id: 0,
    })?;
    writer.end_message(response)?;
    assert!(query.accept(&writer.into_bytes()).is_err());
    Ok(())
}

#[test]
fn a_dormant_table_cannot_confirm_isolation() -> NftResult<()> {
    for flags in [0_u32, 1, 2, 4] {
        let mut writer = NlWriter::with_limit(128);
        let table = writer.begin_message(MessageHeader {
            msg_type: nft(NFT_MSG_NEWTABLE),
            flags: 0,
            seq: 5,
            family: NFPROTO_INET,
            res_id: 57,
        })?;
        writer.attr_cstr(NFTA_TABLE_NAME, TABLE_NAME)?;
        writer.attr_be32(NFTA_TABLE_FLAGS, flags)?;
        writer.end_message(table)?;
        let mut check = Query::new(5, "", Expected::Table)?;
        let response = check.accept(&writer.into_bytes());
        if flags == 0 {
            assert_eq!(response?, None);
            assert_eq!(check.generation(), Some(57));
        } else {
            assert!(response.is_err());
        }
    }
    Ok(())
}

fn ack(seq: u32, kind: u16, errno: i32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&36_u32.to_ne_bytes());
    bytes.extend_from_slice(&NLMSG_ERROR.to_ne_bytes());
    bytes.extend_from_slice(&0_u16.to_ne_bytes());
    bytes.extend_from_slice(&seq.to_ne_bytes());
    bytes.extend_from_slice(&0_u32.to_ne_bytes());
    bytes.extend_from_slice(&(-errno).to_ne_bytes());
    bytes.extend_from_slice(&16_u32.to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(&0_u16.to_ne_bytes());
    bytes.extend_from_slice(&seq.to_ne_bytes());
    bytes.extend_from_slice(&0_u32.to_ne_bytes());
    bytes
}

struct Script {
    responses: std::collections::VecDeque<(u16, Vec<Vec<u8>>)>,
    pending: std::collections::VecDeque<Vec<u8>>,
    guards: std::collections::VecDeque<(u32, bool)>,
}

impl crate::transport::Transport for Script {
    fn send(&mut self, data: &[u8]) -> NftResult<()> {
        let (expected, replies) = self
            .responses
            .pop_front()
            .ok_or_else(|| malformed("unexpected fixture send"))?;
        let (header, payload, _) = message(data)?;
        assert_eq!(header.kind, expected);
        if expected == NFNL_MSG_BATCH_BEGIN {
            let (generation, rejected_send) = self
                .guards
                .pop_front()
                .ok_or_else(|| malformed("unexpected mutation"))?;
            let mut attrs = Attrs::new(&payload[NFGENMSG_LEN..])?;
            attrs.be32(crate::batch::NFNL_BATCH_GENID, generation)?;
            attrs.exact()?;
            if rejected_send {
                return Err(NftError::PartialSend);
            }
        }
        self.pending.extend(replies);
        Ok(())
    }

    fn recv(
        &mut self,
        buffer: &mut [u8],
        _: crate::transport::RecvMode,
    ) -> NftResult<crate::transport::Received> {
        use crate::transport::Received;
        let Some(data) = self.pending.pop_front() else {
            return Ok(Received::Nothing);
        };
        buffer[..data.len()].copy_from_slice(&data);
        Ok(Received::Datagram {
            sender: Some(0),
            len: data.len(),
            full_len: data.len(),
        })
    }
}

fn object_response(bytes: &[u8], seq: u32, generation: u16) -> Vec<u8> {
    let mut reply = bytes.to_vec();
    reply[6..8].copy_from_slice(&0_u16.to_ne_bytes());
    reply[8..12].copy_from_slice(&seq.to_ne_bytes());
    reply[18..20].copy_from_slice(&generation.to_be_bytes());
    reply
}

fn generation_response(sequence: u32, generation: u32) -> NftResult<(u16, Vec<Vec<u8>>)> {
    let request = nft(16); // NFT_MSG_GETGEN
    let mut writer = NlWriter::with_limit(128);
    let response = writer.begin_message(MessageHeader {
        msg_type: nft(15), // NFT_MSG_NEWGEN
        flags: 0,
        seq: sequence,
        family: NFPROTO_UNSPEC,
        res_id: generation as u16,
    })?;
    writer.attr_be32(1, generation)?; // NFTA_GEN_ID
    writer.end_message(response)?;
    Ok((
        request,
        vec![writer.into_bytes(), ack(sequence, request, 0)],
    ))
}

#[test]
fn full_generation_change_with_unchanged_low_bits_prevents_mutation() -> NftResult<()> {
    use crate::transport::Session;
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let script = Script {
        responses: [
            generation_response(1, 21)?,
            (
                nft(NFT_MSG_GETTABLE),
                vec![ack(2, nft(NFT_MSG_GETTABLE), ENOENT)],
            ),
            generation_response(3, 21 + (1 << 16))?,
        ]
        .into(),
        pending: Default::default(),
        guards: Default::default(),
    };
    let mut session = Session::new(script, 1);
    assert_eq!(
        session.isolate_verified(&rule, &[1; 16]),
        Err(malformed("ruleset changed during nftables readback"))
    );
    assert!(session.transport().responses.is_empty());
    Ok(())
}

#[test]
fn partial_pair_stops_before_any_isolation_mutation() -> NftResult<()> {
    use crate::transport::Session;

    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let encoded = isolate_batch(&rule, 100)?;
    let mut batch = encoded.as_bytes();
    let mut objects = BTreeMap::new();
    while !batch.is_empty() {
        let (header, bytes, remaining) = message(batch)?;
        objects
            .entry(header.kind)
            .or_insert(&batch[..NLMSG_HDRLEN + bytes.len()]);
        batch = remaining;
    }
    let table = objects[&nft(NFT_MSG_NEWTABLE)];
    let chain = objects[&nft(NFT_MSG_NEWCHAIN)];
    let read = |sequence, kind, object| {
        (
            kind,
            vec![
                object_response(object, sequence, 21),
                ack(sequence, kind, 0),
            ],
        )
    };
    let script = Script {
        responses: [
            generation_response(1, 21)?,
            read(2, nft(NFT_MSG_GETTABLE), table),
            read(3, nft(NFT_MSG_GETCHAIN), chain),
            (
                nft(NFT_MSG_GETCHAIN),
                vec![ack(4, nft(NFT_MSG_GETCHAIN), ENOENT)],
            ),
        ]
        .into(),
        pending: Default::default(),
        guards: Default::default(),
    };
    let mut session = Session::new(script, 1);
    let error = session
        .isolate_verified(&rule, &[1; 16])
        .expect_err("partial chain pair must stop");
    assert_eq!(error, malformed("partial or changed isolation chain pair"));
    assert!(session.transport().responses.is_empty());
    Ok(())
}

fn readback_snapshot(
    rule: &CgroupRule,
    marker: &[u8; 16],
    start: u32,
    generation: u32,
) -> NftResult<Vec<(u16, Vec<Vec<u8>>)>> {
    let encoded = crate::batch::isolate_at(rule, 100, Some((generation, marker)))?;
    let mut batch = encoded.as_bytes();
    let mut objects = Vec::new();
    while !batch.is_empty() {
        let (header, bytes, remaining) = message(batch)?;
        let request = match header.kind {
            kind if kind == nft(NFT_MSG_NEWTABLE) => Some(NFT_MSG_GETTABLE),
            kind if kind == nft(NFT_MSG_NEWCHAIN) => Some(NFT_MSG_GETCHAIN),
            kind if kind == nft(NFT_MSG_NEWRULE) => Some(NFT_MSG_GETRULE),
            _ => None,
        };
        if let Some(request) = request {
            objects.push((request, &batch[..NLMSG_HDRLEN + bytes.len()]));
        }
        batch = remaining;
    }
    objects.sort_by_key(|(kind, _)| *kind);
    let mut responses = vec![generation_response(start, generation)?];
    for (sequence, (kind, raw)) in (start + 1..).zip(objects) {
        let low = generation as u16;
        let reply = object_response(raw, sequence, low);
        let complete = if kind == NFT_MSG_GETRULE {
            let mut done = object_response(raw, sequence, low);
            done.truncate(NLMSG_HDRLEN + 4);
            done[..4].copy_from_slice(&20_u32.to_ne_bytes());
            done[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
            done[16..20].fill(0);
            done
        } else {
            ack(sequence, nft(kind), 0)
        };
        responses.push((nft(kind), vec![reply, complete]));
    }
    responses.push(generation_response(start + 6, generation)?);
    Ok(responses)
}

fn absent_snapshot(start: u32, generation: u32) -> NftResult<[(u16, Vec<Vec<u8>>); 3]> {
    let kind = nft(NFT_MSG_GETTABLE);
    Ok([
        generation_response(start, generation)?,
        (kind, vec![ack(start + 1, kind, ENOENT)]),
        generation_response(start + 2, generation)?,
    ])
}

#[test]
fn lost_ack_rolls_back_only_the_exact_new_pair_with_a_generation_guard() -> NftResult<()> {
    use crate::transport::Session;
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let marker = [4; 16];
    let before = 0x1234_5678;
    let after = before + 1;
    let mut responses: std::collections::VecDeque<_> = absent_snapshot(1, before)?.into();
    responses.push_back((NFNL_MSG_BATCH_BEGIN, vec![]));
    responses.extend(readback_snapshot(&rule, &marker, 13, after)?);
    let release = [
        NFNL_MSG_BATCH_BEGIN,
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_DELCHAIN),
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_DELCHAIN),
        NFNL_MSG_BATCH_END,
    ]
    .into_iter()
    .zip(20..)
    .map(|(kind, seq)| ack(seq, kind, 0))
    .collect();
    responses.push_back((NFNL_MSG_BATCH_BEGIN, release));
    responses.extend(absent_snapshot(26, after + 1)?);
    let script = Script {
        responses,
        guards: [(before, false), (after, false)].into(),
        pending: Default::default(),
    };
    let mut session = Session::new(script, 1);
    assert_eq!(
        session.isolate_verified(&rule, &marker),
        Err(NftError::NoReply)
    );
    assert!(session.transport().responses.is_empty());
    assert!(session.transport().guards.is_empty());
    Ok(())
}

#[test]
fn failed_send_and_same_name_foreign_pair_never_trigger_rollback() -> NftResult<()> {
    use crate::transport::Session;
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let marker = [4; 16];
    let before = 0x1234_5678;
    for rejected_send in [true, false] {
        let mut responses: std::collections::VecDeque<_> = absent_snapshot(1, before)?.into();
        responses.push_back((NFNL_MSG_BATCH_BEGIN, vec![]));
        if !rejected_send {
            responses.extend(readback_snapshot(&rule, &[9; 16], 13, before + 1)?);
        }
        let script = Script {
            responses,
            guards: [(before, rejected_send)].into(),
            pending: Default::default(),
        };
        let mut session = Session::new(script, 1);
        let expected = if rejected_send {
            NftError::PartialSend
        } else {
            malformed("isolation transaction ownership inconclusive")
        };
        assert_eq!(session.isolate_verified(&rule, &marker), Err(expected));
        assert!(session.transport().responses.is_empty());
        assert!(session.transport().guards.is_empty());
    }
    Ok(())
}

#[test]
fn release_generation_conflict_never_retries_a_same_name_replacement() -> NftResult<()> {
    use crate::transport::Session;
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let before = 0x1234_5678;
    let mut responses: std::collections::VecDeque<_> =
        readback_snapshot(&rule, &[4; 16], 1, before)?.into();
    responses.push_back((NFNL_MSG_BATCH_BEGIN, vec![ack(8, NFNL_MSG_BATCH_BEGIN, 85)]));
    responses.extend(readback_snapshot(&rule, &[9; 16], 14, before + 1)?);
    let script = Script {
        responses,
        guards: [(before, false)].into(),
        pending: Default::default(),
    };
    let mut session = Session::new(script, 1);
    assert_eq!(
        session.release_verified(&rule),
        Err(malformed("isolation release readback inconclusive"))
    );
    assert!(session.transport().responses.is_empty());
    assert!(session.transport().guards.is_empty());
    Ok(())
}

#[test]
fn target_change_after_ack_cannot_roll_back_a_concurrent_replacement() -> NftResult<()> {
    use crate::transport::Session;
    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let marker = [4; 16];
    let before = 0x1234_5678;
    let after = before + 1;
    let mut responses: std::collections::VecDeque<_> = absent_snapshot(1, before)?.into();
    let apply = [
        NFNL_MSG_BATCH_BEGIN,
        nft(NFT_MSG_NEWTABLE),
        nft(NFT_MSG_NEWCHAIN),
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_NEWRULE),
        nft(NFT_MSG_NEWCHAIN),
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_NEWRULE),
        NFNL_MSG_BATCH_END,
    ]
    .into_iter()
    .zip(4..)
    .map(|(kind, seq)| ack(seq, kind, 0))
    .collect();
    responses.push_back((NFNL_MSG_BATCH_BEGIN, apply));
    responses.extend(readback_snapshot(&rule, &marker, 13, after)?);
    responses.push_back((
        NFNL_MSG_BATCH_BEGIN,
        vec![ack(20, NFNL_MSG_BATCH_BEGIN, 85)],
    ));
    responses.extend(readback_snapshot(&rule, &[9; 16], 26, after + 1)?);
    let script = Script {
        responses,
        guards: [(before, false), (after, false)].into(),
        pending: Default::default(),
    };
    let mut session = Session::new(script, 1);
    assert_eq!(
        session.isolate_checked(&rule, &marker, || false),
        Err(malformed("isolation release readback inconclusive"))
    );
    assert!(session.transport().responses.is_empty());
    assert!(session.transport().guards.is_empty());
    Ok(())
}

#[test]
fn legacy_upgrade_guard_accepts_only_an_empty_named_table() -> NftResult<()> {
    use crate::transport::Session;
    let generation = 1234;
    for (objects, allowed) in [(0, true), (2, false)] {
        let query = nft(NFT_MSG_GETTABLE);
        let mut writer = NlWriter::with_limit(128);
        let table = writer.begin_message(MessageHeader {
            msg_type: nft(NFT_MSG_NEWTABLE),
            flags: 0,
            seq: 2,
            family: NFPROTO_INET,
            res_id: generation as u16,
        })?;
        writer.attr_cstr(NFTA_TABLE_NAME, TABLE_NAME)?;
        writer.attr_be32(NFTA_TABLE_FLAGS, 0)?;
        writer.attr_be32(3, objects)?; // NFTA_TABLE_USE
        writer.end_message(table)?;
        let script = Script {
            responses: [
                generation_response(1, generation)?,
                (query, vec![writer.into_bytes(), ack(2, query, 0)]),
                generation_response(3, generation)?,
            ]
            .into(),
            guards: Default::default(),
            pending: Default::default(),
        };
        let mut session = Session::new(script, 1);
        assert_eq!(session.legacy_table_empty()?, allowed);
        assert!(session.transport().responses.is_empty());
        assert!(session.transport().guards.is_empty());
    }
    Ok(())
}
