//! Two isolated sealed stores. Only the authenticated channel proof is
//! substituted. The grants, replay checks and source releases are production.

mod mixed;

use std::{cell::Cell, error::Error};

use clap::Parser;
use harw_protocol::internal_probe::memory::{MemoryRead, Operation};
use harw_types::NodeId;
use jiff::SignedDuration;

use super::super::tests::{Fixture, scope, selector, write};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn fixture() -> TestResult<(Fixture, Fixture, Offer, String)> {
    let source = Fixture::new(Mode::Hosted)?;
    let reader = Fixture::new(Mode::Local)?;
    source.create("shared")?;
    source.create("personal")?;
    source.select(&["shared", "personal"], "shared", 0)?;
    source.allow("writer", Right::Write, "shared")?;
    source.change("write", write("shared", 0, None), Some("indigo on linen\n"))?;
    source.allow("reader", Right::Read, "shared")?;
    let local = reader.context(false);
    let offer = Offer {
        reader: InternalEndpoint {
            node: NodeId::try_from_str("reader-internal")?,
            key_fingerprint: ContentDigest::of(b"reader key"),
        },
        source: InternalDestination {
            identity: InternalEndpoint {
                node: NodeId::try_from_str("source-internal")?,
                key_fingerprint: ContentDigest::of(b"source key"),
            },
            service: "source-service".into(),
            locator_generation: NonZeroU64::MIN,
            locator_digest: ContentDigest::of(b"pinned locator and port"),
        },
        device: local.holder().device.clone(),
        reader_instance: local.record().instance.instance_id.clone(),
        owner: owner(&local, &reader.namespace()?)?,
        processor: None,
    };
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(240))?
        .to_string();
    Ok((source, reader, offer, expiry))
}

fn issue(source: &Fixture, offer: &Offer, expiry: &str, id: &str) -> TestResult<Ticket> {
    let text = serde_json::to_string(offer)?;
    let reply = source.change(
        id,
        Action::Remote(Command::Share {
            selector: selector("shared"),
            expires_at: expiry.to_owned(),
        }),
        Some(&text),
    )?;
    assert!(!reply.to_string().contains("indigo"));
    let ticket: Ticket = serde_json::from_value(reply["details"]["ticket"].clone())?;
    assert_eq!(reply["details"]["ticket_id"], ticket.id()?.to_string());
    Ok(ticket)
}

fn read(ticket: &Ticket) -> TestResult<MemoryRead> {
    Ok(MemoryRead {
        instance: ticket.instance.clone(),
        share: ticket.id()?,
        consumer: ticket.offer.consumer()?,
        operation: Operation::Read,
        nonce: [7; 16],
    })
}

fn attach(reader: &Fixture, ticket: &Ticket, alias: &str, id: &str) -> TestResult {
    reader.change(
        id,
        Action::Remote(Command::Attach {
            alias: alias.to_owned(),
            expires_at: ticket.expires_at.to_string(),
        }),
        Some(&serde_json::to_string(ticket)?),
    )?;
    Ok(())
}

#[test]
fn separate_authorities_bind_epochs_devices_grants_and_no_cached_fallback() -> TestResult {
    let (source, reader, offer, expiry) = fixture()?;
    let ticket = issue(&source, &offer, &expiry, "allow")?;
    let request = read(&ticket)?;
    let context = source.context(false);
    let local = reader.context(false);
    let names = ["palette".to_owned()];
    assert!(reader.state()?.selected(&local, &names, None).is_err());
    let mut other = ticket.clone();
    other.offer.device = DeviceId::try_from_str("other-device")?;
    assert!(attach(&reader, &other, "palette", "bad-device").is_err());
    other = ticket.clone();
    other.offer.owner = ContentDigest::of(b"unrelated enrollment");
    assert!(attach(&reader, &other, "palette", "bad-owner").is_err());
    attach(&reader, &ticket, "palette", "accept")?;
    assert!(reader.state()?.selected(&local, &names, None).is_ok());
    assert!(
        reader
            .state()?
            .selected(&local, &["palette".into(), "palette".into()], None)
            .is_err()
    );
    assert!(!serde_json::to_string(&reader.state()?)?.contains("indigo"));
    let state = source.state()?;
    let valid = |current: &Offer| current == &offer;
    let page = state.release(&context, &request, valid)?;
    assert_eq!(page.text.as_deref(), Some("indigo on linen\n"));
    let mut recheck = request.clone();
    recheck.operation = Operation::Recheck;
    assert!(state.release(&context, &recheck, valid)?.text.is_none());
    let mut wrong = request.clone();
    wrong.consumer = ContentDigest::of(b"other reader");
    assert!(state.release(&context, &wrong, valid).is_err());
    wrong = request.clone();
    wrong.share = ContentDigest::of(b"guessed source");
    assert!(state.release(&context, &wrong, valid).is_err());
    let mut changed = source.context(false);
    changed.source_epoch = NonZeroU64::new(2);
    assert!(state.release(&changed, &request, valid).is_err());
    let mut expired = source.context(false);
    expired.now = ticket.expires_at;
    assert!(state.release(&expired, &request, valid).is_err());
    let first = Cell::new(true);
    assert!(
        state
            .release(&context, &request, |_| first.replace(false))
            .is_err()
    );

    reader.change(
        "remove",
        Action::Remote(Command::Detach {
            alias: "palette".into(),
        }),
        None,
    )?;
    assert!(reader.state()?.selected(&local, &names, None).is_err());
    assert!(source.state()?.release(&context, &recheck, valid).is_ok());
    attach(&reader, &ticket, "palette", "reattach")?;
    source.change(
        "withdraw",
        Action::Remote(Command::Unshare {
            ticket_id: ticket.id()?.to_string(),
        }),
        None,
    )?;
    assert!(source.state()?.release(&context, &recheck, valid).is_err());
    assert!(source.state()?.release(&context, &request, valid).is_err());
    assert!(reader.state()?.selected(&local, &names, None).is_ok());
    assert!(!serde_json::to_string(&reader.state()?)?.contains("indigo"));
    Ok(())
}

#[test]
fn model_purpose_is_separate_and_source_correction_retires_both_approvals() -> TestResult {
    let (source, reader, mut offer, expiry) = fixture()?;
    let display = issue(&source, &offer, &expiry, "display")?;
    let processor: Destination = serde_json::from_value(json!({
        "provider":"fixture-provider","model":"fixture-model","api":"openai-chat",
        "endpoint":"https://model.example","binding":ContentDigest::of(b"effective route"),
    }))?;
    offer.processor = Some(processor.clone());
    let model = issue(&source, &offer, &expiry, "model")?;
    assert_ne!(display.id()?, model.id()?);
    attach(&reader, &display, "display", "display")?;
    attach(&reader, &model, "model", "model")?;
    let local = reader.context(false);
    let state = reader.state()?;
    assert!(state.selected(&local, &["model".into()], None).is_err());
    assert!(
        state
            .selected(&local, &["model".into()], Some(&processor))
            .is_ok()
    );
    assert!(
        state
            .selected(&local, &["display".into()], Some(&processor))
            .is_err()
    );
    let mut altered = serde_json::to_value(&processor)?;
    altered["binding"] = json!(ContentDigest::of(b"changed provider config"));
    let another: Destination = serde_json::from_value(altered)?;
    assert!(
        state
            .selected(&local, &["model".into()], Some(&another))
            .is_err()
    );
    let context = source.context(false);
    source.change(
        "correction",
        write("shared", 1, None),
        Some("violet instead\n"),
    )?;
    for old in [display, model] {
        assert!(
            source
                .state()?
                .release(&context, &read(&old)?, |_| true)
                .is_err()
        );
    }
    source.allow("new-reader", Right::Read, "shared")?;
    let latest = issue(&source, &offer, &expiry, "new-approval")?;
    source.change("revoke", Action::Revoke(scope(Right::Read, "shared")), None)?;
    assert!(
        source
            .state()?
            .release(&context, &read(&latest)?, |_| true)
            .is_err()
    );
    Ok(())
}

#[test]
fn only_shared_source_and_non_private_reader_can_activate_and_cli_rejects_partial_models()
-> TestResult {
    let (source, _, offer, expiry) = fixture()?;
    source.select(&["personal", "shared"], "personal", 1)?;
    source.allow("write-personal", Right::Write, "personal")?;
    source.change(
        "personal",
        write("personal", 0, None),
        Some("indigo private\n"),
    )?;
    source.allow("read-personal", Right::Read, "personal")?;
    let doc = serde_json::to_string(&offer)?;
    assert!(
        source
            .change(
                "bad",
                Action::Remote(Command::Share {
                    selector: selector("personal"),
                    expires_at: expiry.clone(),
                }),
                Some(&doc)
            )
            .is_err()
    );
    let grant = issue(&source, &offer, &expiry, "good")?;
    assert!(attach(&Fixture::new(Mode::Private)?, &grant, "bad", "bad").is_err());
    let base = [
        "harw",
        "uia",
        "memory",
        "--device",
        "reader",
        "spaces",
        "--memory-mode",
        "local",
        "remote",
    ];
    let parse = |tail: &[&str]| crate::cli::Cli::try_parse_from([base.as_slice(), tail].concat());
    assert!(parse(&["offer", "--peer", "source"]).is_ok());
    assert!(parse(&["offer", "--peer", "source", "--allow-api"]).is_err());
    assert!(parse(&["offer", "--peer", "source", "--model-id", "model"]).is_err());
    assert!(
        parse(&[
            "ask",
            "--sources",
            "a,b",
            "--expires-at",
            &expiry,
            "--provider-id",
            "local-gguf",
            "--model-id",
            "model",
            "--mutation-id",
            "ask"
        ])
        .is_ok()
    );
    // The recipient is a foreign host or processor, so an end stays mandatory.
    for required in [
        vec!["share", "--space", "shared", "--fact", "label"],
        vec!["attach", "--alias", "palette"],
        vec![
            "ask",
            "--sources",
            "a",
            "--provider-id",
            "local-gguf",
            "--model-id",
            "model",
        ],
    ] {
        assert!(parse(&required).is_err());
        assert!(parse(&[required.as_slice(), &["--expires-at", expiry.as_str()]].concat()).is_ok());
    }
    Ok(())
}

#[test]
fn a_retired_source_lists_and_ends_every_release() -> TestResult {
    let (source, _reader, offer, expiry) = fixture()?;
    let ticket = issue(&source, &offer, &expiry, "allow")?;
    let mut state = source.state()?;
    let rows: Vec<_> = state
        .remote
        .releases()
        .map(|(id, revision, end)| (id.clone(), revision, end))
        .collect();
    let expected = (
        ticket.id()?.to_string(),
        ticket.grant_revision,
        ticket.expires_at,
    );
    assert_eq!(rows, [expected]);
    state.remote.end_releases();
    assert_eq!(state.remote.slots(), 0);
    assert!(state.valid(&source.namespace()?));
    Ok(())
}
