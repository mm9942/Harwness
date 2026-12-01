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
}

impl crate::transport::Transport for Script {
    fn send(&mut self, data: &[u8]) -> NftResult<()> {
        let (expected, replies) = self
            .responses
            .pop_front()
            .ok_or_else(|| malformed("unexpected fixture send"))?;
        assert_eq!(message(data)?.0.kind, expected);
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
            read(1, nft(NFT_MSG_GETTABLE), table),
            read(2, nft(NFT_MSG_GETCHAIN), chain),
            (
                nft(NFT_MSG_GETCHAIN),
                vec![ack(3, nft(NFT_MSG_GETCHAIN), ENOENT)],
            ),
        ]
        .into(),
        pending: Default::default(),
    };
    let mut session = Session::new(script, 1);
    let error = session
        .isolate_verified(&rule)
        .expect_err("partial chain pair must stop");
    assert_eq!(error, malformed("partial or changed isolation chain pair"));
    assert!(session.transport().responses.is_empty());
    Ok(())
}

#[test]
fn lost_ack_rolls_back_only_the_exact_new_pair() -> NftResult<()> {
    use crate::transport::Session;

    let rule = CgroupRule::new(0x8080, 3, "aa")?;
    let encoded = isolate_batch(&rule, 100)?;
    let mut batch = encoded.as_bytes();
    let mut table = None;
    let mut chains = Vec::new();
    let mut rules = Vec::new();
    while !batch.is_empty() {
        let (header, bytes, remaining) = message(batch)?;
        let raw = &batch[..NLMSG_HDRLEN + bytes.len()];
        match header.kind {
            kind if kind == nft(NFT_MSG_NEWTABLE) => table = Some(raw),
            kind if kind == nft(NFT_MSG_NEWCHAIN) => chains.push(raw),
            kind if kind == nft(NFT_MSG_NEWRULE) => rules.push(raw),
            _ => {}
        }
        batch = remaining;
    }
    let table = table.ok_or_else(|| malformed("fixture table missing"))?;
    let object = |seq, request, raw| {
        (
            request,
            vec![object_response(raw, seq, 2), ack(seq, request, 0)],
        )
    };
    let rule_reply = |seq, raw| {
        let mut done = object_response(raw, seq, 2);
        done.truncate(NLMSG_HDRLEN + 4);
        done[..4].copy_from_slice(&20_u32.to_ne_bytes());
        done[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
        done[16..20].fill(0);
        (
            nft(NFT_MSG_GETRULE),
            vec![object_response(raw, seq, 2), done],
        )
    };
    let snapshot = |base| {
        [
            object(base, nft(NFT_MSG_GETTABLE), table),
            object(base + 1, nft(NFT_MSG_GETCHAIN), chains[0]),
            object(base + 2, nft(NFT_MSG_GETCHAIN), chains[1]),
            rule_reply(base + 3, rules[0]),
            rule_reply(base + 4, rules[1]),
        ]
    };
    let absent = |seq| {
        (
            nft(NFT_MSG_GETTABLE),
            vec![ack(seq, nft(NFT_MSG_GETTABLE), ENOENT)],
        )
    };
    let script = Script {
        responses: std::iter::once(absent(1))
            .chain(std::iter::once((NFNL_MSG_BATCH_BEGIN, Vec::new())))
            .chain(snapshot(11))
            .chain(snapshot(16))
            .chain(std::iter::once((NFNL_MSG_BATCH_BEGIN, release_acks(21))))
            .chain(std::iter::once(absent(30)))
            .collect(),
        pending: Default::default(),
    };
    let mut session = Session::new(script, 1);
    assert_eq!(session.isolate_verified(&rule), Err(NftError::NoReply));
    assert!(session.transport().responses.is_empty());
    Ok(())
}

fn release_acks(first: u32) -> Vec<Vec<u8>> {
    [
        NFNL_MSG_BATCH_BEGIN,
        nft(NFT_MSG_NEWTABLE),
        nft(NFT_MSG_NEWCHAIN),
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_DELCHAIN),
        nft(NFT_MSG_NEWCHAIN),
        nft(NFT_MSG_DELRULE),
        nft(NFT_MSG_DELCHAIN),
        NFNL_MSG_BATCH_END,
    ]
    .into_iter()
    .zip(first..)
    .map(|(kind, seq)| ack(seq, kind, 0))
    .collect()
}
