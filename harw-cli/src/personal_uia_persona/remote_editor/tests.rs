//! The editor on a real journal. The host tests cover admission and carrier.

use std::cell::Cell;

use harw_protocol::uia::{
    AssistantPersonaAnniversary, AssistantPersonaEdit, AssistantPersonaFieldEdit, CoordinatorRef,
};
use harw_types::{DeviceId, NodeId, TenantId};
use tempfile::TempDir;

use super::*;
use crate::{
    personal_uia_persona::store::tests::{fixture, private_fixture_dir},
    personal_uia_provision::open_private,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const KEY: [u8; 32] = [7; 32];

struct Fixture {
    folder: TempDir,
    directory: File,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    base: PersonalPersonaProjection,
    now: Timestamp,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let folder = private_fixture_dir()?;
        Ok(Self {
            directory: open_private(folder.path())?,
            folder,
            record: fixture()?,
            member: VerifiedUserMembership {
                user_id: "u_10000000000000000000000000000000".to_owned(),
                tenant: TenantId::try_from_str("persona-tenant")?,
                device: DeviceId::try_from_str("phone")?,
                node: NodeId::try_from_str("phone-node")?,
                key_fingerprint: [3; 32],
                issued_revision: 1,
            },
            base: PersonalPersonaProjection::compile_local(
                r#"
schema = "harwness.agent/v1"
id = "user.agent.local@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Sage"
[persona.identity]
gender = "female"
age = { mode = "birth-date", birth_date = "2000-02-29", timezone = "Europe/Berlin" }
"#,
            )?
            .ok_or("expected a persona")?,
            now: Timestamp::now(),
        })
    }

    fn holder(&self) -> release::Holder<'_> {
        release::Holder {
            profile: "default",
            remote: (1, 2),
            directory: (3, 4),
            record: &self.record,
            member: &self.member,
            revision: NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
        }
    }

    fn editor(&self, writable: bool) -> TestResult<Editor<'_>> {
        Ok(Editor {
            base: &self.base,
            directory: &self.directory,
            path: self.folder.path(),
            record: &self.record,
            member: &self.member,
            binding: self.holder().binding()?,
            writable,
            epoch: NonZeroU64::MIN,
            key: &KEY,
            now: self.now,
            until: self
                .now
                .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?,
        })
    }

    fn run(&self, action: &Action) -> TestResult<(Outcome, Snapshot)> {
        Ok(self.editor(true)?.run(action, &|| true)?)
    }

    /// Every answer must also pass the check that the host and client make.
    fn validated(&self, action: Action, writable: bool) -> TestResult<Reply> {
        let editor = self.editor(writable)?;
        let (result, snapshot) = editor.run(&action, &|| true)?;
        let request = Request {
            instance: AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    epoch: NonZeroU64::MIN,
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                },
            },
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            action,
        };
        let reply = bounded(Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            persona_revision: snapshot.revision,
            checked_at: editor.now,
            expires_at: editor.until,
            writable,
            result,
        })?;
        reply.validate_for(&request).map_err(|_| "invalid reply")?;
        Ok(reply)
    }

    fn preview(&self, expected: u64, change: AssistantPersonaChange) -> TestResult<Action> {
        let action = Action::Preview {
            expected,
            change: change.clone(),
        };
        let Outcome::Review {
            review,
            review_until,
            ..
        } = self.validated(action, true)?.result
        else {
            return Err("expected a review".into());
        };
        Ok(Action::Apply {
            expected,
            change,
            review,
            review_until,
            request_id: format!("request-{expected}"),
            share_name: false,
        })
    }

    fn store(&self, expected: u64, change: AssistantPersonaChange) -> TestResult {
        let action = self.preview(expected, change)?;
        match self.validated(action, true)?.result {
            Outcome::Applied {
                revision,
                replayed: false,
                ..
            } if revision == expected + 1 => Ok(()),
            _ => Err("expected a new revision".into()),
        }
    }

    fn revision(&self) -> TestResult<u64> {
        Ok(store::peek(&self.directory, &self.record)?.revision())
    }
}

fn set(field: AssistantPersonaField, value: AssistantPersonaValue) -> AssistantPersonaChange {
    AssistantPersonaChange::Edit {
        fields: vec![AssistantPersonaFieldEdit {
            field,
            edit: AssistantPersonaEdit::Set { value },
        }],
    }
}

fn humor(text: &str) -> AssistantPersonaChange {
    set(
        AssistantPersonaField::Humor,
        AssistantPersonaValue::Text {
            text: text.to_owned(),
        },
    )
}

#[test]
fn a_device_without_the_release_reads_and_cannot_write() -> TestResult {
    let fixture = Fixture::new()?;
    let reply = fixture.validated(Action::Show {}, false)?;
    let Outcome::View {
        fields,
        created_at: None,
        age_years: Some(_),
        next_anniversary: Some(_),
    } = reply.result
    else {
        return Err("expected a view".into());
    };
    assert_eq!(fields.len(), 16);
    let origin = |field| {
        fields
            .iter()
            .find(|row| row.field == field)
            .map(|row| row.origin)
    };
    for (field, expected) in [
        (
            AssistantPersonaField::Name,
            AssistantPersonaOrigin::Inherited,
        ),
        (
            AssistantPersonaField::Age,
            AssistantPersonaOrigin::Inherited,
        ),
        (AssistantPersonaField::Humor, AssistantPersonaOrigin::Unset),
        (
            AssistantPersonaField::Anniversary,
            AssistantPersonaOrigin::Unset,
        ),
    ] {
        assert_eq!(origin(field), Some(expected));
    }
    assert!(matches!(
        fixture.validated(Action::Export {}, false)?.result,
        Outcome::Exported { .. }
    ));
    assert!(matches!(
        fixture.validated(Action::History { before: None }, false)?.result,
        Outcome::History { rows, next_before: None } if rows.len() == 1
    ));
    let preview = Action::Preview {
        expected: 0,
        change: humor("dry"),
    };
    assert!(matches!(
        fixture.validated(preview, false)?.result,
        Outcome::Protected {}
    ));
    let apply = fixture.preview(0, humor("dry"))?;
    assert!(matches!(
        fixture.validated(apply, false)?.result,
        Outcome::Protected {}
    ));
    assert_eq!(fixture.revision()?, 0);
    Ok(())
}

#[test]
fn a_reviewed_change_is_stored_once_and_found_again() -> TestResult {
    let fixture = Fixture::new()?;
    let apply = fixture.preview(0, humor("dry"))?;
    assert_eq!(fixture.revision()?, 0, "a preview stores nothing");
    let Outcome::Applied {
        revision: 1,
        receipt,
        replayed: false,
    } = fixture.validated(apply.clone(), true)?.result
    else {
        return Err("expected a new revision".into());
    };
    let Outcome::View { fields, .. } = fixture.validated(Action::Show {}, true)?.result else {
        return Err("expected a view".into());
    };
    assert!(fields.iter().any(|row| {
        row.field == AssistantPersonaField::Humor && row.origin == AssistantPersonaOrigin::Owner
    }));

    // The answer got lost and another revision followed.
    fixture.store(1, humor("warm"))?;
    let reply = fixture.validated(apply.clone(), true)?;
    assert_eq!(reply.persona_revision, 2);
    assert!(matches!(
        reply.result,
        Outcome::Applied { revision: 1, receipt: same, replayed: true } if same == receipt
    ));

    // The same request ID with other content is never a new change.
    let mut other = apply;
    if let Action::Apply { change, .. } = &mut other {
        *change = humor("loud");
    }
    assert!(fixture.run(&other).is_err());
    assert_eq!(fixture.revision()?, 2);
    Ok(())
}

#[test]
fn an_altered_expired_or_outdated_review_stores_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let reviewed = fixture.preview(0, humor("dry"))?;
    for altered in 0..4 {
        let mut action = reviewed.clone();
        if let Action::Apply {
            change,
            review,
            review_until,
            ..
        } = &mut action
        {
            match altered {
                0 => *change = humor("loud"),
                1 => *review = "0".repeat(64),
                2 => *review_until = fixture.now,
                _ => *review_until = review_until.checked_add(SignedDuration::from_secs(60))?,
            }
        }
        assert!(fixture.run(&action).is_err(), "{altered}");
    }
    // Another process, coordinator epoch or release did not see this review.
    let other_key = [8; 32];
    for changed in 0..3 {
        let mut editor = fixture.editor(true)?;
        match changed {
            0 => editor.key = &other_key,
            1 => editor.epoch = NonZeroU64::MAX,
            _ => editor.binding = ContentDigest::of(b"another release"),
        }
        assert!(editor.run(&reviewed, &|| true).is_err(), "{changed}");
    }
    assert_eq!(fixture.revision()?, 0);

    fixture.store(0, humor("warm"))?;
    let mut late = reviewed;
    if let Action::Apply { request_id, .. } = &mut late {
        *request_id = "late".to_owned();
    }
    assert!(matches!(
        fixture.validated(late, true)?.result,
        Outcome::Conflict {}
    ));
    assert_eq!(fixture.revision()?, 1);
    Ok(())
}

#[test]
fn a_right_withdrawn_before_the_commit_stores_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let apply = fixture.preview(0, humor("dry"))?;
    let asked = Cell::new(false);
    let withdrawn = || {
        asked.set(true);
        false
    };
    assert!(fixture.editor(true)?.run(&apply, &withdrawn).is_err());
    assert!(asked.get());
    assert_eq!(fixture.revision()?, 0);
    Ok(())
}

#[test]
fn a_new_visible_name_needs_its_own_consent() -> TestResult {
    let fixture = Fixture::new()?;
    let name = set(
        AssistantPersonaField::Name,
        AssistantPersonaValue::Text {
            text: "Mira".to_owned(),
        },
    );
    let mut apply = fixture.preview(0, name)?;
    assert!(matches!(
        fixture.validated(apply.clone(), true)?.result,
        Outcome::Refused {
            reason: AssistantPersonaRefusal::InvalidValue,
            field: Some(AssistantPersonaField::Name),
        }
    ));
    assert_eq!(fixture.revision()?, 0);
    if let Action::Apply { share_name, .. } = &mut apply {
        *share_name = true;
    }
    assert!(matches!(
        fixture.validated(apply, true)?.result,
        Outcome::Applied { revision: 1, .. }
    ));
    Ok(())
}

#[test]
fn a_restoration_an_import_and_the_wish_explain_themselves() -> TestResult {
    let fixture = Fixture::new()?;
    let wish = set(
        AssistantPersonaField::Anniversary,
        AssistantPersonaValue::Anniversary {
            anniversary: AssistantPersonaAnniversary::Notify,
        },
    );
    fixture.store(0, wish.clone())?;
    assert!(matches!(
        fixture
            .validated(
                Action::Preview {
                    expected: 1,
                    change: wish,
                },
                true,
            )?
            .result,
        Outcome::Unchanged {}
    ));
    let text = "[persona.interaction]\nlanguage = \"de\"\n\
                [persona.by_language.de]\nform_of_address = \"Freundin\"\n";
    fixture.store(
        1,
        AssistantPersonaChange::ImportToml {
            text: text.to_owned(),
        },
    )?;
    fixture.store(2, AssistantPersonaChange::Restore { revision: 0 })?;

    let history = fixture.validated(Action::History { before: None }, false)?;
    let Outcome::History { rows, .. } = history.result else {
        return Err("expected a history".into());
    };
    let sources: Vec<_> = rows.iter().map(|row| row.source).collect();
    assert_eq!(
        sources,
        [
            AssistantPersonaSource::Restore,
            AssistantPersonaSource::Import,
            AssistantPersonaSource::OwnerEdit,
            AssistantPersonaSource::Installed,
        ]
    );
    // The restoration also takes the wish back.
    assert!(
        rows[0]
            .changes
            .iter()
            .any(|row| row.field == AssistantPersonaField::Anniversary && row.current.is_none())
    );
    let localized: Vec<_> = rows[1]
        .changes
        .iter()
        .map(|row| (row.field, row.language.as_deref()))
        .collect();
    assert_eq!(
        localized,
        [
            (AssistantPersonaField::Language, None),
            (AssistantPersonaField::FormOfAddress, Some("de")),
        ]
    );
    Ok(())
}

#[test]
fn a_history_page_ends_early_at_the_carrier_limit() -> TestResult {
    let fixture = Fixture::new()?;
    let long = |ch: char| {
        set(
            AssistantPersonaField::SelfDescription,
            AssistantPersonaValue::Text {
                text: ch.to_string().repeat(1024),
            },
        )
    };
    for revision in 0..12 {
        fixture.store(revision, long(if revision % 2 == 0 { 'ä' } else { 'ö' }))?;
    }
    let reply = fixture.validated(Action::History { before: None }, false)?;
    let filler = "x".repeat(MAX_REPLY_BYTES / 2);
    let Outcome::History { mut rows, .. } = reply.result.clone() else {
        return Err("expected a history".into());
    };
    assert_eq!(rows.len(), ASSISTANT_PERSONA_HISTORY_PAGE);
    // Enlarge the rows, because the stored fields alone stay below the limit.
    for row in &mut rows {
        for change in &mut row.changes {
            change.previous = Some(AssistantPersonaValue::Text {
                text: filler.clone(),
            });
        }
    }
    let trimmed = bounded(Reply {
        result: Outcome::History {
            rows,
            next_before: Some(3),
        },
        ..reply
    })?;
    assert!(serde_json::to_vec(&trimmed)?.len() <= MAX_REPLY_BYTES);
    assert!(matches!(
        trimmed.result,
        Outcome::History { rows, next_before: Some(12) } if rows.len() == 1
    ));
    Ok(())
}

#[test]
fn a_release_ends_with_the_grant_and_not_with_a_restart() -> TestResult {
    let fixture = Fixture::new()?;
    let device = &fixture.member.device;
    let binding = fixture.holder().binding()?;
    let held = |binding| release::held(&fixture.directory, device, binding, fixture.now);
    assert!(!held(binding)?);
    release::set(
        &fixture.directory,
        device,
        Some((binding, Timestamp::MAX)),
        fixture.now,
        UiLanguage::English,
    )?;
    assert!(held(binding)?);

    // Another configuration, model route or definition keeps the binding.
    let mut configured = fixture.record.clone();
    configured.config_revision = NonZeroU64::MAX;
    configured.definition.digest = ContentDigest::of(b"new definition");
    let same = release::Holder {
        record: &configured,
        ..fixture.holder()
    };
    assert_eq!(same.binding()?, binding);
    // A new device grant or enrolment does not.
    let renewed = release::Holder {
        revision: NonZeroU64::MAX,
        ..fixture.holder()
    };
    let enrolled = VerifiedUserMembership {
        issued_revision: 2,
        ..fixture.member.clone()
    };
    let enrolled = release::Holder {
        member: &enrolled,
        ..fixture.holder()
    };
    for other in [renewed.binding()?, enrolled.binding()?] {
        assert!(!held(other)?);
    }

    release::set(
        &fixture.directory,
        device,
        None,
        fixture.now,
        UiLanguage::English,
    )?;
    assert!(!held(binding)?);
    release::set(
        &fixture.directory,
        device,
        Some((binding, fixture.now)),
        fixture.now,
        UiLanguage::English,
    )?;
    assert!(!held(binding)?, "an expired release permits nothing");

    // A damaged file releases nothing. Only a withdrawal replaces it.
    store::write_private(
        &fixture.directory,
        ".personal-persona-editors.json",
        b"{\"version\":2,\"rows\":[]}",
    )?;
    assert!(!held(binding)?);
    let change = |release| {
        release::set(
            &fixture.directory,
            device,
            release,
            fixture.now,
            UiLanguage::English,
        )
    };
    assert!(change(Some((binding, Timestamp::MAX))).is_err());
    change(None)?;
    change(Some((binding, Timestamp::MAX)))?;
    assert!(held(binding)?);
    Ok(())
}
