use std::{error::Error, fs, os::unix::fs::PermissionsExt as _};

use super::super::device::tests::{Laptop, command, row};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const TEXT: &str = "The spare key hangs in the shed.";

/// The error of a call whose result has no `Debug` form.
fn done<T>(result: Result<T, LocalError>) -> TestResult<T> {
    result.map_err(|error| format!("{error:?}").into())
}

fn refusal<T>(result: Result<T, LocalError>) -> Option<LocalError> {
    result.err()
}

fn open(laptop: &Laptop, mode: LocalMode) -> TestResult<LocalConversations> {
    done(LocalConversations::open(laptop.home(), None, None, mode))
}

fn change(opened: &LocalConversations, change: LocalChange) -> TestResult<Vec<LocalEffect>> {
    let mut review = done(opened.review_change(change))?;
    let effects = std::mem::take(&mut review.effects);
    assert_eq!(opened.apply_change(review), LocalApplied::Done);
    Ok(effects)
}

fn save(space: &str, expected: Option<NonZeroU64>, text: &str) -> LocalChange {
    LocalChange::Save {
        space: private(space),
        fact: private("key"),
        expected,
        text: private(text),
    }
}

fn release() -> LocalChange {
    LocalChange::Release {
        space: private("home"),
        fact: private("key"),
    }
}

fn stores(laptop: &Laptop) -> TestResult<usize> {
    let mut found = 0;
    for entry in fs::read_dir(laptop.home())? {
        let name = entry?.file_name();
        found += usize::from(name.to_string_lossy().starts_with("memory-spaces-"));
    }
    Ok(found)
}

fn question(processor: LocalModel) -> LocalQuestion {
    LocalQuestion {
        thread: Some(private("garden")),
        text: private("Where is the key?"),
        records: Vec::new(),
        previous: None,
        processor,
    }
}

fn api() -> LocalModel {
    LocalModel {
        provider: "vendor".into(),
        model: "large".into(),
        place: LocalPlace::Api {
            endpoint: "https://api.example.com".into(),
        },
    }
}

fn embedded() -> LocalModel {
    LocalModel {
        provider: LOCAL_GGUF.into(),
        model: "small".into(),
        place: LocalPlace::InProcess,
    }
}

#[test]
fn a_memory_is_saved_released_read_corrected_and_forgotten() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    let summary = done(opened.summary(None))?;
    assert_eq!((&*summary.host, &*summary.assistant), ("hub", "Sol"));
    assert!(matches!(
        summary.definition,
        LocalDefinition::LastVerified(_)
    ));
    assert!(summary.reads.is_empty() && summary.writes.is_none());
    assert_eq!(summary.transcript, LocalTranscript::Keep);
    assert!(done(opened.spaces())?.is_empty());
    assert!(done(opened.threads())?.is_empty());
    // Looking alone leaves nothing behind.
    assert_eq!(stores(&laptop)?, 0);

    let effects = change(
        &opened,
        LocalChange::CreateSpace {
            space: private("home"),
        },
    )?;
    assert!(matches!(
        effects.as_slice(),
        [
            LocalEffect::Reads { .. },
            LocalEffect::WritesTo { replaces: None, .. }
        ]
    ));
    let spaces = done(opened.spaces())?;
    assert!(matches!(
        spaces.as_slice(),
        [LocalSpace {
            online: true,
            read_only: false,
            reads: true,
            writes: true,
            records: Some(0),
            ..
        }]
    ));

    let effects = change(&opened, save("home", None, TEXT))?;
    assert!(matches!(effects.as_slice(), [LocalEffect::MaySave { .. }]));
    let rows = done(opened.records("home"))?;
    assert!(matches!(
        rows.as_slice(),
        [LocalRecordRow {
            access: LocalAccess::Closed,
            ..
        }]
    ));
    // Saving is no permission to read.
    assert_eq!(
        refusal(opened.record("home", "key")),
        Some(LocalError::Unreadable)
    );

    let effects = change(&opened, release())?;
    assert!(matches!(effects.as_slice(), [LocalEffect::MayRead { .. }]));
    let record = done(opened.record("home", "key"))?;
    assert_eq!(record.text.as_str(), TEXT);
    assert_eq!(record.revision, NonZeroU64::MIN);
    // A name in use is never overwritten by accident.
    assert_eq!(
        refusal(opened.review_change(save("home", None, "Other"))),
        Some(LocalError::Refused)
    );

    let effects = change(
        &opened,
        save("home", Some(record.revision), "It moved to the porch."),
    )?;
    assert!(matches!(effects.as_slice(), [LocalEffect::ReadEnds]));
    assert_eq!(
        refusal(opened.record("home", "key")),
        Some(LocalError::Unreadable)
    );
    let current = done(opened.records("home"))?
        .first()
        .ok_or("missing record")?
        .revision;
    assert_eq!(current.get(), 2);

    let forget = |expected| LocalChange::Forget {
        space: private("home"),
        fact: private("key"),
        expected,
    };
    assert_eq!(
        refusal(opened.review_change(forget(NonZeroU64::MIN))),
        Some(LocalError::Changed)
    );
    assert!(change(&opened, forget(current))?.is_empty());
    assert!(done(opened.records("home"))?.is_empty());
    // The name can be used again, above every revision it ever had.
    change(&opened, save("home", None, TEXT))?;
    let again = done(opened.records("home"))?;
    assert_eq!(again.first().map(|row| row.revision.get()), Some(4));
    assert_eq!(stores(&laptop)?, 1);
    Ok(())
}

#[test]
fn a_new_target_is_part_of_the_review() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Private)?;
    for space in ["home", "work"] {
        change(
            &opened,
            LocalChange::CreateSpace {
                space: private(space),
            },
        )?;
    }
    let summary = done(opened.summary(None))?;
    assert_eq!(summary.writes.as_deref().map(String::as_str), Some("home"));
    let effects = change(&opened, save("work", None, TEXT))?;
    let [
        LocalEffect::WritesTo { space, replaces },
        LocalEffect::MaySave { .. },
    ] = effects.as_slice()
    else {
        return Err("unexpected effects".into());
    };
    assert_eq!(space.as_str(), "work");
    assert_eq!(replaces.as_deref().map(String::as_str), Some("home"));
    // Private and local memories are different stores.
    let local = open(&laptop, LocalMode::Local)?;
    assert!(done(local.spaces())?.is_empty());
    Ok(())
}

#[test]
fn a_review_counts_once_and_only_for_the_state_it_showed() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    change(
        &opened,
        LocalChange::CreateSpace {
            space: private("home"),
        },
    )?;
    let first = done(opened.review_change(save("home", None, TEXT)))?;
    let second = done(opened.review_change(save("home", None, "Other")))?;
    assert_ne!(first.confirmation, second.confirmation);
    assert_eq!(opened.apply_change(first), LocalApplied::Done);
    assert_eq!(
        opened.apply_change(second),
        LocalApplied::Refused(LocalError::Changed)
    );
    change(&opened, release())?;
    assert_eq!(done(opened.record("home", "key"))?.text.as_str(), TEXT);

    let mut late = done(opened.review_change(release()))?;
    late.expires_at = Timestamp::now();
    assert_eq!(
        opened.apply_change(late),
        LocalApplied::Refused(LocalError::Expired)
    );
    // Another definition at the host voids what was reviewed before.
    let open_review = done(opened.review_change(release()))?;
    let mut edited = row("first")?;
    edited.verified.definition.digest = "cd".repeat(32).parse()?;
    laptop.knows(vec![edited]);
    assert_eq!(
        opened.apply_change(open_review),
        LocalApplied::Refused(LocalError::Changed)
    );
    Ok(())
}

#[test]
fn a_secret_or_an_instruction_is_not_saved() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    change(
        &opened,
        LocalChange::CreateSpace {
            space: private("home"),
        },
    )?;
    let secret = format!("password={}", "x".repeat(12));
    assert_eq!(
        refusal(opened.review_change(save("home", None, &secret))),
        Some(LocalError::Refused)
    );
    let long = "a ".repeat(MAX_STDIN_BYTES);
    assert_eq!(
        refusal(opened.review_change(save("home", None, &long))),
        Some(LocalError::TooLong)
    );
    assert!(done(opened.records("home"))?.is_empty());
    Ok(())
}

#[test]
fn without_transcripts_nothing_can_be_continued_or_listed() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    let mut args = command(&[
        "settings",
        "transcript",
        "--keep",
        "off",
        "--expected-revision",
        "0",
        "--memory-mode",
        "local",
        "--mutation-id",
        "no-transcript",
    ])?;
    let mut preview = done(opened.call(&args, None))?;
    args.confirm = Some(done(field(&mut preview, "confirmation"))?);
    assert_eq!(done(opened.call(&args, None))?["state"], "applied");

    assert_eq!(done(opened.summary(None))?.transcript, LocalTranscript::Off);
    assert!(done(opened.threads())?.is_empty());
    assert!(done(opened.history("garden"))?.is_empty());
    let mut ask = question(api());
    ask.previous = Some("turn-1".into());
    assert_eq!(refusal(opened.prepare(ask)), Some(LocalError::Continuation));
    Ok(())
}

#[test]
fn a_private_conversation_knows_no_connection() -> TestResult {
    let laptop = Laptop::new()?;
    // Looking up a provider would fail here. The own node, whose key also
    // needs this configuration outside of tests, is given by `Laptop`.
    for name in ["config.toml", "harness.toml"] {
        fs::write(laptop.home().join(name), "[broken")?;
    }
    let models = laptop.home().join(MODEL_DIR);
    fs::create_dir(&models)?;
    fs::set_permissions(&models, fs::Permissions::from_mode(0o700))?;
    for name in ["small.gguf", "notes.txt", "Upper.gguf"] {
        fs::write(models.join(name), b"GGUF")?;
        fs::set_permissions(models.join(name), fs::Permissions::from_mode(0o600))?;
    }
    fs::write(models.join("shown.gguf"), b"GGUF")?;
    fs::set_permissions(models.join("shown.gguf"), fs::Permissions::from_mode(0o644))?;

    let opened = open(&laptop, LocalMode::Private)?;
    let offered = done(opened.models())?;
    assert!(matches!(offered.api, LocalApiModels::NotOffered));
    assert_eq!(offered.embedded, [embedded()]);
    assert_eq!(
        refusal(opened.prepare(question(api()))),
        Some(LocalError::Refused)
    );
    let mut disguised = api();
    disguised.place = LocalPlace::InProcess;
    assert_eq!(
        refusal(opened.prepare(question(disguised))),
        Some(LocalError::Refused)
    );
    if !cfg!(feature = "uia-local-llama") {
        assert_eq!(refusal(offered.usable()), Some(LocalError::NoModel));
        assert_eq!(
            refusal(opened.prepare(question(embedded()))),
            Some(LocalError::Unsupported)
        );
    }
    assert_eq!(stores(&laptop)?, 0);
    Ok(())
}

#[test]
fn a_question_names_readable_records_in_their_shown_version() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    change(
        &opened,
        LocalChange::CreateSpace {
            space: private("home"),
        },
    )?;
    change(&opened, save("home", None, TEXT))?;
    let ask = |revision| {
        let mut ask = question(api());
        ask.records = vec![LocalRecordUse {
            space: private("home"),
            fact: private("key"),
            revision,
        }];
        opened.prepare(ask)
    };
    assert_eq!(refusal(ask(NonZeroU64::MIN)), Some(LocalError::Unreadable));
    change(&opened, release())?;
    assert_eq!(refusal(ask(NonZeroU64::MAX)), Some(LocalError::Changed));
    // Readable now, but no such provider is configured.
    assert_eq!(refusal(ask(NonZeroU64::MIN)), Some(LocalError::Refused));
    let mut long = question(api());
    long.text = private(&"a".repeat(MAX_STDIN_BYTES + 1));
    assert_eq!(refusal(opened.prepare(long)), Some(LocalError::TooLong));
    assert!(done(opened.threads())?.is_empty());
    Ok(())
}

#[test]
fn a_temporary_conversation_opens_no_store() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Temporary)?;
    let summary = done(opened.summary(None))?;
    assert_eq!(summary.transcript, LocalTranscript::Off);
    assert_eq!(refusal(opened.threads()), Some(LocalError::Refused));
    assert_eq!(refusal(opened.history("garden")), Some(LocalError::Refused));
    assert_eq!(
        refusal(opened.review_change(release())),
        Some(LocalError::Refused)
    );
    // A thread name would promise a history.
    assert_eq!(
        refusal(opened.prepare(question(api()))),
        Some(LocalError::Refused)
    );
    assert_eq!(stores(&laptop)?, 0);
    Ok(())
}

#[test]
fn the_assistant_is_named_once_and_stays_the_same() -> TestResult {
    let laptop = Laptop::new()?;
    let opened = open(&laptop, LocalMode::Local)?;
    laptop.knows(vec![row("first")?, row("second")?]);
    assert!(done(opened.spaces())?.is_empty());
    let known = done(assistants(laptop.home()))?;
    assert_eq!(known.len(), 2);
    let again =
        |assistant| LocalConversations::open(laptop.home(), None, assistant, LocalMode::Local);
    assert_eq!(refusal(again(None)), Some(LocalError::AssistantRequired));
    for assistant in &known {
        assert!(again(Some(assistant.choice.as_str())).is_ok());
        assert!(again(Some(assistant.instance.as_str())).is_ok());
    }
    laptop.knows(Vec::new());
    assert_eq!(refusal(again(None)), Some(LocalError::NoAssistant));
    assert_eq!(refusal(opened.spaces()), Some(LocalError::NoAssistant));
    Ok(())
}
