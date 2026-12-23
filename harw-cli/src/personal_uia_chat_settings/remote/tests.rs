//! The settings desk on a real store. The host tests cover admission and
//! carrier.

use std::{
    cell::Cell,
    fs,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
};

use harw_protocol::uia::{AssistantChatToolClass, AssistantTurnRestriction, CoordinatorRef};
use harw_session_host::{
    uia_catalog::PersonalUiaDeviceChoices, uia_grants::AssistantMembershipGate,
};
use harw_types::{DeviceId, NodeId};

use super::*;
use crate::{
    personal_uia_context::ContextField,
    personal_uia_memory::publish_test_standing,
    personal_uia_model::{model_route as route, profile_destination},
    personal_uia_policy::tests::{EPOCH, TestResult, instance, store_policy},
    personal_uia_provision::{STORE, open_private},
};

const KEY: [u8; 32] = [7; 32];
const PROVIDER: &str = "menu-provider";

struct Fixture {
    root: tempfile::TempDir,
    remote: PathBuf,
    path: PathBuf,
    directory: Arc<File>,
    catalog: PersonalUiaCatalog,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    config: ResolvedConfig,
    now: Timestamp,
}

fn choice(model: &str, effort: Option<&str>) -> AssistantModelChoice {
    AssistantModelChoice {
        provider: PROVIDER.into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
    }
}

fn config(home: &Path) -> TestResult<ResolvedConfig> {
    for folder in ["providers", "models"] {
        fs::create_dir_all(home.join(folder))?;
    }
    fs::write(
        home.join("providers").join(format!("{PROVIDER}.toml")),
        format!(
            "name = {PROVIDER:?}\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:39113/v1\"\nauth_header = \"none\"\nenabled = true\n"
        ),
    )?;
    for model in ["assistant", "second", "unlisted"] {
        fs::write(
            home.join("models").join(format!("{model}.toml")),
            format!("id = {model:?}\nprovider = {PROVIDER:?}\ncontext_window = 32768\n"),
        )?;
    }
    Ok(harw_config::discover_config(&[home.to_path_buf()])?)
}

impl Fixture {
    /// An assistant with an approved menu of two models. The effort of the
    /// menu is no choice of its own here.
    fn new() -> TestResult<Self> {
        let (root, remote, mut record) = instance()?;
        let config = config(&root.path().join("home"))?;
        let member = VerifiedUserMembership {
            user_id: record.instance.scope.user_id.clone(),
            tenant: record.instance.scope.tenant.clone(),
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 1,
        };
        record.model_route = Some(route(PROVIDER, "assistant")?);
        record.profile_policy = Some(harw_session_host::uia_catalog::PersonalUiaProfilePolicy {
            device_choices: Some(PersonalUiaDeviceChoices {
                approved_revision: NonZeroU64::MIN,
                approved: vec![
                    choice("assistant", None),
                    choice("second", None),
                    choice("second", Some("high")),
                ],
                selected: 0,
            }),
            owner_device: member.device.clone(),
            membership_revision: 1,
            destinations: [(PROVIDER.to_owned(), profile_destination(&config, PROVIDER)?)].into(),
        });
        let path = remote.join(STORE);
        Ok(Self {
            directory: Arc::new(open_private(&path)?),
            catalog: PersonalUiaCatalog::open(&path.join("catalog"))?,
            root,
            remote,
            path,
            record,
            member,
            config,
            now: Timestamp::now(),
        })
    }

    fn until(&self) -> TestResult<Timestamp> {
        Ok(self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?)
    }

    fn desk(&self, device: &str, writable: bool) -> TestResult<Desk<'_>> {
        Ok(Desk {
            remote_dir: &self.remote,
            directory: &self.directory,
            path: &self.path,
            catalog: &self.catalog,
            record: &self.record,
            member: &self.member,
            config: Some(&self.config),
            binding: ContentDigest::of(device.as_bytes()),
            writable,
            key: &KEY,
            now: self.now,
            until: self.until()?,
        })
    }

    fn instance_ref(&self) -> AssistantInstanceRef {
        AssistantInstanceRef {
            key: self.record.instance.clone(),
            coordinator: CoordinatorRef {
                epoch: EPOCH,
                node: self.record.coordinator_node.clone(),
                key_fingerprint: self.record.coordinator_key,
            },
        }
    }

    /// Every answer must also pass the check that the host and client make.
    fn validated(&self, action: &Action, writable: bool) -> TestResult<Outcome> {
        let (result, settings) = self.desk("phone", writable)?.run(action, &|| true)?;
        let request = Request {
            instance: self.instance_ref(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            action: action.clone(),
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            settings_revision: settings.revision,
            checked_at: self.now,
            expires_at: self.until()?,
            writable,
            result,
        };
        reply.validate_for(&request).map_err(|_| "invalid reply")?;
        Ok(reply.result)
    }

    fn reviewed(&self, expected: u64, change: &Change, id: &str) -> TestResult<(Action, u16)> {
        let preview = Action::Preview {
            expected,
            change: change.clone(),
        };
        let Outcome::Review {
            review,
            review_until,
            invalidates,
        } = self.validated(&preview, true)?
        else {
            return Err("expected a review".into());
        };
        let apply = Action::Apply {
            expected,
            change: change.clone(),
            review,
            review_until,
            request_id: id.to_owned(),
        };
        Ok((apply, invalidates))
    }

    fn settings(&self) -> TestResult<Settings> {
        Ok(storage::read(&self.directory, &self.record.instance)?)
    }

    fn approve_persona(&self) -> TestResult<ContentDigest> {
        publish_test_standing(&self.directory, &self.path, &self.record, &self.member)?;
        let (_, reference) = persona(&self.directory, &self.member).ok_or("no approval")?;
        Ok(reference)
    }
}

fn restrict(restriction: AssistantTurnRestriction) -> Change {
    Change::Restriction {
        restriction: Some(restriction),
    }
}

fn worker(model: &str) -> Change {
    Change::WorkerRoute {
        route: AssistantChatRoute::Model {
            choice: choice(model, None),
        },
    }
}

fn reason(outcome: &Outcome) -> Option<Refusal> {
    match outcome {
        Outcome::Refused { reason } => Some(*reason),
        _ => None,
    }
}

#[test]
fn a_device_without_the_right_reads_and_cannot_write() -> TestResult {
    let fixture = Fixture::new()?;
    let Outcome::View {
        default_purpose: None,
        restriction: None,
        working_context: AssistantWorkingContext::NotGranted,
        choices,
        disclosures,
        budget: None,
        ..
    } = fixture.validated(&Action::Inspect {}, false)?
    else {
        return Err("expected the defaults".into());
    };
    assert!(choices == [choice("assistant", None), choice("second", None)]);
    assert!(disclosures.is_empty());
    let change = restrict(AssistantTurnRestriction::NoTools);
    let (apply, _) = fixture.reviewed(0, &change, "one")?;
    let preview = Action::Preview {
        expected: 0,
        change,
    };
    for action in [&preview, &apply] {
        assert!(matches!(
            fixture.validated(action, false)?,
            Outcome::Protected {}
        ));
    }
    assert_eq!(fixture.settings()?.revision, 0);
    Ok(())
}

#[test]
fn a_reviewed_change_is_stored_once_and_found_again() -> TestResult {
    let fixture = Fixture::new()?;
    let change = restrict(AssistantTurnRestriction::NoTools);
    let (apply, invalidates) = fixture.reviewed(0, &change, "one")?;
    assert_eq!((invalidates, fixture.settings()?.revision), (0, 0));
    let Outcome::Applied {
        revision: 1,
        receipt,
        replayed: false,
    } = fixture.validated(&apply, true)?
    else {
        return Err("expected a new revision".into());
    };
    // Another change follows, and the first request still finds its result.
    let (second, _) = fixture.reviewed(1, &worker("second"), "two")?;
    fixture.validated(&second, true)?;
    let Outcome::Applied {
        revision: 1,
        receipt: again,
        replayed: true,
    } = fixture.validated(&apply, true)?
    else {
        return Err("expected the stored result".into());
    };
    assert_eq!(receipt, again);
    assert_eq!(fixture.settings()?.revision, 2);

    // The same request ID with another content is refused.
    let (Action::Apply { request_id, .. }, _) =
        fixture.reviewed(2, &restrict(AssistantTurnRestriction::ReadOnly), "one")?
    else {
        return Err("expected a request".into());
    };
    let (mut other, _) = fixture.reviewed(2, &worker("assistant"), "three")?;
    if let Action::Apply { request_id: id, .. } = &mut other {
        *id = request_id;
    }
    assert!(fixture.validated(&other, true).is_err());
    assert_eq!(fixture.settings()?.revision, 2);

    // The stored state decides, not the state which the client saw.
    let stale = Action::Preview {
        expected: 0,
        change: change.clone(),
    };
    assert!(matches!(
        fixture.validated(&stale, true)?,
        Outcome::Conflict {}
    ));
    let same = Action::Preview {
        expected: 2,
        change,
    };
    assert!(matches!(
        fixture.validated(&same, true)?,
        Outcome::Unchanged {}
    ));
    Ok(())
}

#[test]
fn a_tool_class_is_off_until_the_owner_enables_it() -> TestResult {
    use AssistantChatToolClass as T;
    let fixture = Fixture::new()?;
    let read = |action: &Action| -> TestResult<Vec<(T, bool)>> {
        match fixture.validated(action, false)? {
            Outcome::View {
                tools: Some(tools), ..
            } => Ok(tools
                .iter()
                .map(|tool| (tool.class, tool.enabled))
                .collect()),
            _ => Err("expected the tools".into()),
        }
    };
    // An older client gets only the classes that it can read.
    let shown = || read(&Action::Inspect {});
    let all = |on: &[T]| -> Vec<(T, bool)> {
        [T::Status, T::Sessions, T::Web, T::Work, T::Proposals]
            .map(|class| (class, on.contains(&class)))
            .to_vec()
    };
    assert_eq!(shown()?, all(&[]));
    let switch = |class, enabled| Change::Tool { class, enabled };
    let preview = |expected, change| Action::Preview { expected, change };
    assert!(matches!(
        fixture.validated(&preview(0, switch(T::Work, true)), false)?,
        Outcome::Protected {}
    ));
    let (apply, invalidates) = fixture.reviewed(0, &switch(T::Work, true), "one")?;
    assert_eq!(invalidates, 0);
    fixture.validated(&apply, true)?;
    let (apply, _) = fixture.reviewed(1, &switch(T::Sessions, true), "two")?;
    fixture.validated(&apply, true)?;
    assert_eq!(shown()?, all(&[T::Sessions, T::Work]));

    for (class, enabled) in [(T::Work, true), (T::Web, false)] {
        assert!(matches!(
            fixture.validated(&preview(2, switch(class, enabled)), true)?,
            Outcome::Unchanged {}
        ));
    }
    let (apply, _) = fixture.reviewed(2, &switch(T::Sessions, false), "three")?;
    fixture.validated(&apply, true)?;
    assert_eq!(shown()?, all(&[T::Work]));
    let (apply, _) = fixture.reviewed(3, &switch(T::Proposals, true), "four")?;
    fixture.validated(&apply, true)?;
    assert_eq!(shown()?, all(&[T::Work, T::Proposals]));
    let (apply, _) = fixture.reviewed(4, &switch(T::Proposals, false), "five")?;
    fixture.validated(&apply, true)?;
    assert_eq!(shown()?, all(&[T::Work]));

    let (apply, _) = fixture.reviewed(5, &switch(T::HostFiles, true), "six")?;
    fixture.validated(&apply, true)?;
    assert_eq!(shown()?, all(&[T::Work]));
    let mut every = all(&[T::Work]);
    every.extend([(T::HostFiles, true), (T::HostCommands, false)]);
    assert_eq!(read(&Action::InspectAll {})?, every);
    Ok(())
}

#[test]
fn a_review_holds_for_one_change_one_device_and_a_short_time() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (apply, _) = fixture.reviewed(0, &restrict(AssistantTurnRestriction::NoTools), "one")?;
    let mut other = apply.clone();
    if let Action::Apply { change, .. } = &mut other {
        *change = restrict(AssistantTurnRestriction::ReadOnly);
    }
    let desk = fixture.desk("phone", true)?;
    assert!(desk.run(&other, &|| true).is_err());
    let device = fixture.desk("another-phone", true)?;
    assert!(device.run(&apply, &|| true).is_err());
    // The right ended between the review and the commit.
    let calls = Cell::new(0);
    let ended = || {
        calls.set(calls.get() + 1);
        false
    };
    assert!(desk.run(&apply, &ended).is_err());
    assert!(calls.get() > 0);
    fixture.now = fixture
        .now
        .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?;
    assert!(fixture.desk("phone", true)?.run(&apply, &|| true).is_err());
    assert_eq!(fixture.settings()?.revision, 0);
    Ok(())
}

#[test]
fn unsupported_and_unapproved_values_are_refused() -> TestResult {
    let fixture = Fixture::new()?;
    let answer = |change: Change| {
        let preview = Action::Preview {
            expected: 0,
            change,
        };
        fixture
            .validated(&preview, true)
            .map(|outcome| reason(&outcome))
    };
    for purpose in [
        AssistantTurnPurpose::Research,
        AssistantTurnPurpose::Execute,
    ] {
        let change = Change::DefaultPurpose {
            purpose: Some(purpose),
        };
        assert_eq!(answer(change)?, Some(Refusal::NotSupported));
    }
    assert_eq!(
        answer(Change::WorkingContext { enabled: true })?,
        Some(Refusal::NotGranted)
    );
    assert_eq!(answer(worker("unlisted"))?, Some(Refusal::ChoiceNotOffered));
    let effort = Change::ReflectionRoute {
        route: AssistantChatRoute::Model {
            choice: choice("second", Some("high")),
        },
    };
    assert_eq!(answer(effort)?, Some(Refusal::ChoiceNotOffered));
    let unknown = Change::RevokeDisclosure {
        reference: ContentDigest::of(b"unknown"),
    };
    assert_eq!(answer(unknown)?, Some(Refusal::NotGranted));
    let reflection = Change::ReflectionRoute {
        route: AssistantChatRoute::Model {
            choice: choice("second", None),
        },
    };
    assert_eq!(fixture.reviewed(0, &reflection, "one")?.1, 0);
    Ok(())
}

#[test]
fn a_revoked_approval_ends_and_a_repeat_completes_an_interrupted_one() -> TestResult {
    let fixture = Fixture::new()?;
    let reference = fixture.approve_persona()?;
    let Outcome::View { disclosures, .. } = fixture.validated(&Action::Inspect {}, false)? else {
        return Err("expected a view".into());
    };
    let [row] = disclosures.as_slice() else {
        return Err("expected one disclosure".into());
    };
    assert!(row.reference == reference && row.route == Some(choice("assistant", None)));
    assert!(row.granted_at.is_none() && row.expires_at.is_none());

    let change = Change::RevokeDisclosure { reference };
    let (apply, invalidates) = fixture.reviewed(0, &change, "one")?;
    assert_eq!(invalidates, 1);
    // The process ends after the first of the two files.
    let calls = Cell::new(0);
    let once = || {
        calls.set(calls.get() + 1);
        calls.get() == 1
    };
    assert!(fixture.desk("phone", true)?.run(&apply, &once).is_err());
    assert!(persona(&fixture.directory, &fixture.member).is_none());
    assert_eq!(fixture.settings()?.revision, 0);
    assert!(matches!(
        fixture.validated(&apply, true)?,
        Outcome::Applied {
            revision: 1,
            replayed: true,
            ..
        }
    ));
    assert!(fixture.settings()?.withdrawals.is_empty());

    // A newer approval has another reference, and the old request keeps it.
    let newer = fixture.approve_persona()?;
    assert_ne!(newer, reference);
    assert!(matches!(
        fixture.validated(&apply, true)?,
        Outcome::Applied { replayed: true, .. }
    ));
    assert!(persona(&fixture.directory, &fixture.member).is_some());
    Ok(())
}

#[test]
fn an_interrupted_revocation_is_found_again_after_another_change() -> TestResult {
    let fixture = Fixture::new()?;
    let reference = fixture.approve_persona()?;
    let (revoke, _) = fixture.reviewed(0, &Change::RevokeDisclosure { reference }, "one")?;
    let calls = Cell::new(0);
    let once = || {
        calls.set(calls.get() + 1);
        calls.get() == 1
    };
    assert!(fixture.desk("phone", true)?.run(&revoke, &once).is_err());
    assert!(persona(&fixture.directory, &fixture.member).is_none());

    let change = restrict(AssistantTurnRestriction::NoTools);
    let (other, _) = fixture.reviewed(0, &change, "two")?;
    fixture.validated(&other, true)?;
    let (next, _) = fixture.reviewed(1, &worker("second"), "three")?;
    fixture.validated(&next, true)?;
    assert_eq!(fixture.settings()?.withdrawals.len(), 1);

    // The first request keeps its own result and lifts nothing newer.
    for _ in 0..2 {
        assert!(matches!(
            fixture.validated(&revoke, true)?,
            Outcome::Applied {
                revision: 1,
                replayed: true,
                ..
            }
        ));
    }
    let settings = fixture.settings()?;
    assert_eq!(settings.revision, 2);
    assert!(settings.withdrawals.is_empty());
    assert_eq!(
        settings.restriction,
        Some(AssistantTurnRestriction::NoTools)
    );
    Ok(())
}

#[test]
fn an_existing_working_context_approval_is_paused_resumed_and_revoked() -> TestResult {
    type Shown = (AssistantWorkingContext, Vec<AssistantChatDisclosure>);
    let fixture = Fixture::new()?;
    let shown = || -> TestResult<Shown> {
        match fixture.validated(&Action::Inspect {}, true)? {
            Outcome::View {
                working_context,
                disclosures,
                ..
            } => Ok((working_context, disclosures)),
            _ => Err("expected a view".into()),
        }
    };
    let switch = |enabled| Change::WorkingContext { enabled };
    let (state, disclosures) = shown()?;
    assert!(matches!(state, AssistantWorkingContext::NotGranted) && disclosures.is_empty());

    let model = route(PROVIDER, "assistant")?;
    let processor = processor_route_for_config(
        &fixture.config,
        &model.provider,
        &model.model,
        fixture.record.config_revision,
    )?;
    let row = StandingContext::grant(
        &fixture.record,
        &fixture.member,
        processor,
        [ContextField::Work].into(),
        NonZeroU64::MIN,
    )?;
    StandingContext::publish(&fixture.directory, &fixture.path, None, &row)?;
    let (state, disclosures) = shown()?;
    assert!(matches!(state, AssistantWorkingContext::On));
    assert!(matches!(
        disclosures.as_slice(),
        [AssistantChatDisclosure {
            kind: AssistantChatDisclosureKind::WorkingContext,
            current: true,
            ..
        }]
    ));

    let (pause, _) = fixture.reviewed(0, &switch(false), "pause")?;
    fixture.validated(&pause, true)?;
    assert!(matches!(shown()?.0, AssistantWorkingContext::Off));
    let (resume, _) = fixture.reviewed(1, &switch(true), "resume")?;
    fixture.validated(&resume, true)?;
    let (state, disclosures) = shown()?;
    assert!(matches!(state, AssistantWorkingContext::On));
    let same = Action::Preview {
        expected: 2,
        change: switch(true),
    };
    assert!(matches!(
        fixture.validated(&same, true)?,
        Outcome::Unchanged {}
    ));

    let reference = disclosures.first().ok_or("no approval")?.reference;
    let (revoke, invalidates) =
        fixture.reviewed(2, &Change::RevokeDisclosure { reference }, "revoke")?;
    assert_eq!(invalidates, 1);
    fixture.validated(&revoke, true)?;
    let (state, disclosures) = shown()?;
    assert!(matches!(state, AssistantWorkingContext::NotGranted) && disclosures.is_empty());
    // The switch never creates an approval.
    let again = Action::Preview {
        expected: 3,
        change: switch(true),
    };
    assert_eq!(
        reason(&fixture.validated(&again, true)?),
        Some(Refusal::NotGranted)
    );
    Ok(())
}

#[test]
fn unknown_use_stays_unknown_and_no_policy_shows_no_budget() -> TestResult {
    let mut fixture = Fixture::new()?;
    // The catalog holds the record without a model.
    fixture.record = instance_record(&fixture)?;
    assert!(fixture.desk("phone", true)?.budget().is_none());
    store_policy(&fixture.remote, &fixture.record, |policy| {
        policy.settings.budget.tokens = Some(100);
    })?;
    let budget = fixture
        .desk("phone", true)?
        .budget()
        .ok_or("expected a budget")?;
    assert_eq!(budget.currency.as_deref(), Some("USD"));
    assert!(budget.resets_at.is_some_and(|time| time > fixture.now));
    let tokens = budget
        .rows
        .iter()
        .find(|row| row.resource == AssistantChatBudgetResource::Tokens)
        .ok_or("no row")?;
    // Nothing was ever recorded, which is not zero use.
    assert_eq!(
        (tokens.limit, tokens.used, tokens.remaining),
        (Some(100), None, None)
    );
    let row = |used, reserved| {
        budget_row(&AssistantPolicyUsage {
            resource: AssistantBudgetResource::Tokens,
            limit: Some(100),
            limit_source: None,
            used,
            reserved,
        })
        .and_then(|row| row.remaining)
    };
    assert_eq!(row(Some(30), Some(20)), Some(50));
    assert_eq!(row(Some(90), Some(20)), Some(0));
    assert_eq!(row(None, Some(20)), None);
    Ok(())
}

fn instance_record(fixture: &Fixture) -> TestResult<PersonalUiaRecord> {
    fixture
        .catalog
        .read(&fixture.record.instance)?
        .ok_or_else(|| "no record".into())
}

struct Everyone;

impl AssistantMembershipGate for Everyone {
    fn with_current_member(
        &self,
        _member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        operation()
    }
}

#[test]
fn only_the_configure_right_for_this_record_can_write() -> TestResult {
    let fixture = Fixture::new()?;
    let folder = fixture.root.path().join("device-grants");
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
    let instance = fixture.instance_ref();
    let grants = Arc::new(PersonalUiaGrantStore::from_directory(
        open_private(&folder)?,
        instance.clone(),
        Arc::new(Everyone),
    )?);
    let served = Served {
        source: Source {
            home: fixture.root.path().join("home"),
            remote: fixture.remote.clone(),
            profile: "default".into(),
            identity: (0, 0),
            instance,
            directory: Arc::clone(&fixture.directory),
        },
        path: fixture.path.clone(),
        grants: Arc::clone(&grants),
    };
    let may_write = |record: &PersonalUiaRecord, revision, expires_at| {
        configures(&served, record, &fixture.member, revision, expires_at)
    };
    let expires_at = fixture.until()?;
    let conversation = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
    ];
    assert!(!may_write(&fixture.record, NonZeroU64::MIN, expires_at));
    let plain = grants.grant(&fixture.member, None, expires_at, &conversation)?;
    assert!(!may_write(&fixture.record, plain, expires_at));

    let mut capabilities = conversation.to_vec();
    capabilities.push(AssistantCapability::Configure);
    let configured = grants.try_publish_settings_grant(
        &fixture.member,
        Some(plain),
        expires_at,
        &capabilities,
        &fixture.record,
    )?;
    assert!(may_write(&fixture.record, configured, expires_at));
    // An earlier admission of the same device counts for nothing.
    assert!(!may_write(&fixture.record, plain, expires_at));
    // Nor does the right for another approved menu.
    let mut other = fixture.record.clone();
    if let Some(menu) = other
        .profile_policy
        .as_mut()
        .and_then(|policy| policy.device_choices.as_mut())
    {
        menu.approved.pop();
    }
    assert!(!may_write(&other, configured, expires_at));
    Ok(())
}
