use std::{fs, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

use super::*;
use crate::cli::{Cli, Command as RootCommand, UiaAction};
use clap::Parser as _;
use harwness_sdk::AssistantHistoryMessage;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn row(id: &str) -> TestResult<Snapshot> {
    Ok(serde_json::from_value(json!({
        "instance": {
            "key": {
                "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                            "tenant":"tenant","user_id":"private-owner"},
                "instance_id":id
            },
            "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
        },
        "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
        "config_revision":5, "display_name":"Sol", "availability":"available",
        "last_verified_unix":1, "capabilities":["discover","read_conversation"]
    }))?)
}

#[test]
fn typed_personal_entry_rejects_text_secrets_and_implicit_changes() -> TestResult {
    let parse = |args: &[&str]| {
        Cli::try_parse_from(
            ["harw", "uia", "chat"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    assert!(parse(&[]).is_err());
    assert!(parse(&["--host", "studio", "send", "--message", "private"]).is_err());
    assert!(parse(&["--host", "studio", "send", "private"]).is_err());
    assert!(parse(&["--host", "studio", "send"]).is_err());
    assert!(parse(&["--host", "studio", "resume"]).is_err());
    assert!(parse(&["--host", "studio", "inbox"]).is_ok());
    assert!(parse(&["--host", "studio", "mark-read"]).is_err());
    assert!(parse(&["--host", "studio", "apply", "--index", "1"]).is_err());
    assert!(parse(&["--host", "studio", "history", "--part", "2"]).is_err());
    assert!(
        parse(&[
            "--host", "studio", "history", "--before", "a", "--item", "b"
        ])
        .is_err()
    );
    assert!(parse(&["--host", "studio", "--device", "phone", "status"]).is_err());
    let cli = parse(&[
        "--host",
        "studio",
        "--instance",
        "first",
        "send",
        "--review",
        "token",
    ])?;
    let Some(RootCommand::Uia { action }) = cli.command else {
        return Err("Missing action".into());
    };
    assert!(action.uses_own_configuration_flow());
    assert!(matches!(action, UiaAction::Chat(ChatArgs {
        instance: Some(id), operation: Some(Operation::Send { .. }), ..
    }) if id == "first"));
    let grant = |args: &[&str]| {
        Cli::try_parse_from(
            [
                "harw",
                "uia",
                "grant-personal",
                "--device",
                "phone",
                "--instance",
                "first",
                "--manage-lifecycle",
            ]
            .into_iter()
            .chain(args.iter().copied()),
        )
    };
    assert!(grant(&["--expires-at", "2030-01-01T10:00:00Z"]).is_ok());
    assert!(grant(&["--until-revoked", "--read-conversation", "--send-messages"]).is_err());
    Ok(())
}

#[test]
fn same_name_rename_reselection_and_permission_retirement_are_scoped() -> TestResult {
    let first = row("first")?;
    let second = row("second")?;
    let mut state = store::State::default();
    state.select(&first)?;
    state.current_mut()?.anchor = Some("private-position".into());
    state.current_mut()?.pending = Some(store::Pending {
        revision: first.config_revision,
        checkpoint: "unresolved".into(),
    });
    state.select(&second)?;
    assert!(state.current()?.anchor.is_none());
    assert!(state.current()?.pending.is_none());
    assert_ne!(selection_review(&first)?, selection_review(&second)?);
    let mut renamed = first.clone();
    renamed.display_name = "Neue Bezeichnung".into();
    renamed.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
    renamed.config_revision = NonZeroU64::new(6).ok_or("revision")?;
    state.select(&renamed)?;
    assert_eq!(state.current()?.anchor.as_deref(), Some("private-position"));
    assert!(state.current()?.pending.is_some());
    assert_ne!(selection_review(&first)?, selection_review(&renamed)?);
    assert!(state.select(&first).is_err(), "rollback");
    let mut other = renamed.clone();
    other.instance.coordinator.key_fingerprint = [5; 32];
    assert!(state.select(&other).is_err(), "coordinator substitution");
    let mut directory = renamed.clone();
    directory.capabilities = vec![Capability::Discover];
    state.reconcile(std::slice::from_ref(&directory))?;
    assert!(
        state.current()?.pending.is_some(),
        "directory is not an exact read"
    );
    state.select(&directory)?;
    assert!(
        state.current()?.pending.is_none(),
        "read permission was withdrawn"
    );
    state.reconcile(&[])?;
    assert!(state.current().is_err());
    Ok(())
}

#[test]
fn encrypted_recovery_survives_restart_but_refuses_swap_and_tampering() -> TestResult {
    let profile = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let binding = "ab".repeat(32);
    let item = row("first")?;
    {
        let mut saved = Store::open(profile.path(), binding.clone())?;
        assert!(Store::open(profile.path(), binding.clone()).is_err());
        saved.edit(|state| {
            state.select(&item)?;
            state.current_mut()?.pending = Some(store::Pending {
                revision: item.config_revision,
                checkpoint: "private-pending-request".into(),
            });
            Ok(())
        })?;
    }
    let dir = profile.path().join("personal-uia-chat").join(&binding);
    let file = dir.join("state.v1");
    let bytes = fs::read(&file)?;
    let wire = String::from_utf8_lossy(&bytes);
    assert!(!wire.contains("private-pending-request"));
    assert!(!wire.contains("private-owner"));
    let saved = Store::open(profile.path(), binding.clone())?;
    assert!(saved.state().current()?.pending.is_some());
    drop(saved);
    let other = "cd".repeat(32);
    let other_dir = profile.path().join("personal-uia-chat").join(&other);
    fs::rename(&dir, &other_dir)?;
    assert!(Store::open(profile.path(), other).is_err());
    fs::rename(&other_dir, &dir)?;
    fs::write(file, b"{}")?;
    assert!(Store::open(profile.path(), binding).is_err());
    Ok(())
}

#[test]
fn page_review_and_recovery_cursor_bind_exact_visible_messages() -> TestResult {
    let mut messages: Vec<AssistantHistoryMessage> = serde_json::from_value(json!([
        {"id":"one","role":"user","text":"first","truncated":false},
        {"id":"two","role":"assistant","text":"second","truncated":false}
    ]))?;
    assert_eq!(history::continuity(&messages, None), "initial");
    assert_eq!(history::continuity(&messages, Some("one")), "advanced");
    assert_eq!(history::continuity(&messages, Some("two")), "unchanged");
    assert_eq!(history::continuity(&messages, Some("gone")), "gap");
    let reviewed = digest(&messages)?;
    messages[1].text.push('!');
    assert_ne!(reviewed, digest(&messages)?);
    Ok(())
}

#[test]
fn recorded_time_follows_message_id_across_item_selection_and_text_parts() -> TestResult {
    let mut messages: Vec<AssistantHistoryMessage> = serde_json::from_value(json!([
        {"id":"one","role":"user","text":"first","truncated":false},
        {"id":"two","role":"assistant","text":"second","truncated":true}
    ]))?;
    let time = "2030-01-01T10:00:00.123456789Z";
    assert!(history::record_times(&messages, None)?.is_empty());
    assert!(history::record_times(&messages, Some(vec![time.parse()?])).is_err());
    let by_id = history::record_times(
        &messages,
        Some(vec!["2030-01-01T09:00:00Z".parse()?, time.parse()?]),
    )?;
    messages.remove(0);
    messages[0].text = "continued".into();
    assert_eq!(
        by_id.get(messages[0].id.as_str()).map(String::as_str),
        Some(time)
    );
    Ok(())
}

#[test]
fn optional_capability_extension_does_not_mask_revocation_or_protocol_errors() -> TestResult {
    use harwness_sdk::{RemoteCallErrorKind as Kind, SdkError};
    for kind in [
        Kind::AuthorityRevoked,
        Kind::AssistantNameChanged,
        Kind::AssistantCoordinatorChanged,
        Kind::NotFound,
        Kind::Protocol,
    ] {
        assert!(optional::<()>(Err(SdkError::RemoteCall(kind))).is_err());
    }
    assert!(optional::<()>(Err(SdkError::RemoteCall(Kind::Transport)))?.is_none());
    for failure in [
        harwness_sdk::RolloverFailure::Signature,
        harwness_sdk::RolloverFailure::Expired,
        harwness_sdk::RolloverFailure::Scope,
        harwness_sdk::RolloverFailure::OutcomeUncertain,
    ] {
        assert!(optional::<()>(Err(SdkError::Rollover(failure))).is_err());
    }
    assert_eq!(optional(Ok(7))?, Some(7));
    Ok(())
}

#[test]
fn remote_grant_lifetime_charges_round_trip_without_assuming_synchronized_clocks() -> TestResult {
    let checked = jiff::Timestamp::from_second(10)?;
    let expiry = jiff::Timestamp::from_second(20)?;
    let start = Instant::now();
    assert_eq!(
        projection_deadline(start, checked, expiry)?,
        start + Duration::from_secs(10)
    );
    assert!(projection_deadline(start, checked, checked).is_err());
    let delayed = start.checked_sub(Duration::from_secs(10)).ok_or("clock")?;
    assert!(projection_deadline(delayed, checked, expiry).is_err());
    Ok(())
}

#[test]
fn complete_recovery_roster_preserves_every_selected_instance() -> TestResult {
    let limit = harw_protocol::uia::MAX_PROFILE_ASSISTANTS;
    let profile = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let binding = "cd".repeat(32);
    let roster = (0..limit)
        .map(|i| row(&format!("instance-{i}")))
        .collect::<TestResult<Vec<_>>>()?;
    {
        let mut saved = Store::open(profile.path(), binding.clone())?;
        saved.edit(|state| {
            for (index, entry) in roster.iter().enumerate() {
                state.select(entry)?;
                state.current_mut()?.anchor = Some(format!("cursor-{index}"));
            }
            Ok(())
        })?;
    }
    let saved = Store::open(profile.path(), binding)?;
    let mut state = saved.state().clone();
    for (index, entry) in roster.iter().enumerate().rev() {
        state.select(entry)?;
        assert_eq!(state.current()?.anchor, Some(format!("cursor-{index}")));
    }
    assert!(state.select(&row("beyond-limit")?).is_err());
    Ok(())
}
