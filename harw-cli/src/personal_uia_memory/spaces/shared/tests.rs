//! Two real catalog entries and the sealed shared store. The fixture has no
//! provider configuration, so read grants use an explicit processor here.

use std::{error::Error, fs, os::unix::fs::PermissionsExt as _};

use harw_types::SessionId;

use super::super::tests::{Fixture, write};
use super::*;
use crate::session_serve_remote::personal_uia::{CONFIG_FILE, Config, FLEET_FILE};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const TEXT: &str = "The heating is off in May.";
const ROUTE: &str = "fixture-route";

pub(in super::super) struct Rig {
    pub(in super::super) f: Fixture,
    pub(in super::super) first: PersonalUiaRecord,
    second: PersonalUiaRecord,
    root: File,
}

fn private_file(path: &Path, value: &impl Serialize) -> TestResult {
    fs::write(path, serde_json::to_vec(value)?)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

impl Rig {
    pub(in super::super) fn new(f: Fixture) -> TestResult<Self> {
        let first = f.context(false).catalog.clone();
        let remote = remote_state_dir(f.context(false).home)?;
        let store = remote.join(STORE);
        let path = store.join("catalog");
        fs::create_dir_all(&path)?;
        for directory in [&remote, &store, &path] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        let mut second = first.clone();
        second.instance.instance_id = AssistantInstanceId::parse("second-uia")?;
        second.canonical_session = SessionId::new();
        private_file(
            &remote.join(CONFIG_FILE),
            &Config {
                version: 1,
                owner: first.instance.scope.clone(),
                instance: first.instance.instance_id.clone(),
            },
        )?;
        private_file(
            &remote.join(FLEET_FILE),
            &json!({"version": 1, "legacy": first.instance, "additional": [second.instance]}),
        )?;
        let entries = PersonalUiaCatalog::open(&path)?;
        entries.compare_and_set(None, &first)?;
        entries.compare_and_set(None, &second)?;
        Ok(Self {
            f,
            first,
            second,
            root: root(&remote)?,
        })
    }

    pub(in super::super) fn context<'a>(&'a self, catalog: &'a PersonalUiaRecord) -> Context<'a> {
        Context {
            catalog,
            ..context(&self.f.context(true), &self.root)
        }
    }

    pub(in super::super) fn namespace(&self) -> Result<Namespace, HostError> {
        Namespace::shared(&self.first, self.f.context(false).member)
    }

    pub(in super::super) fn state(&self) -> Result<State, HostError> {
        store::Store::open(&self.root, &self.namespace()?, false)?.read()
    }

    fn call(
        &self,
        catalog: &PersonalUiaRecord,
        args: &SpaceArgs,
        body: Option<&str>,
    ) -> Result<Value, HostError> {
        execute(
            &self.context(catalog),
            &self.namespace()?,
            args,
            body,
            digest(catalog)?,
            || Ok(()),
        )
    }

    fn view(&self, command: Command) -> Result<Value, HostError> {
        let args = SpaceArgs {
            mode: Mode::Hosted,
            mutation_id: None,
            confirm: None,
            action: Action::Shared(command),
        };
        self.call(&self.first, &args, None)
    }

    pub(in super::super) fn change(
        &self,
        catalog: &PersonalUiaRecord,
        id: &str,
        command: Command,
        body: Option<&str>,
    ) -> TestResult<Value> {
        let mut args = SpaceArgs {
            mode: Mode::Hosted,
            mutation_id: Some(id.into()),
            confirm: None,
            action: Action::Shared(command),
        };
        let preview = self.call(catalog, &args, body)?;
        assert_eq!(preview["state"], "preview");
        args.confirm = preview["confirmation"].as_str().map(str::to_owned);
        let applied = self.call(catalog, &args, body)?;
        assert_eq!(applied["state"], "applied");
        assert_eq!(self.call(catalog, &args, body)?["state"], "replayed");
        Ok(applied)
    }

    /// Add a grant to a state that is already read, with a known processor.
    fn grant(
        &self,
        state: &mut State,
        access: &Access,
        recipient: &PersonalUiaRecord,
        end: Option<Timestamp>,
    ) -> TestResult {
        let next = increment(state.revision)?;
        let to = Recipient {
            record: recipient.clone(),
            pin: (access.right == InstanceRight::Read).then(|| ProcessorPin {
                route: ROUTE.into(),
                provider: "fixture-provider".into(),
                model: "fixture-model".into(),
            }),
        };
        state.grant_shared(&self.context(&self.first), access, end, &to, next)?;
        let id = digest(&("fixture", next))?;
        state.settle_shared(id.to_string(), id, next, next, None);
        assert!(state.valid(&self.namespace()?));
        Ok(())
    }
}

fn create(space: &str) -> Command {
    Command::Create {
        space: space.into(),
    }
}

fn access(record: &PersonalUiaRecord, right: InstanceRight) -> Access {
    Access {
        space: "family".into(),
        assistant: record.instance.instance_id.clone(),
        right,
        purpose: InstancePurpose::Conversation,
    }
}

fn permit(access: Access, end: Option<Timestamp>) -> Command {
    Command::Grant {
        access,
        expires_at: end.map(|time| time.to_string()),
    }
}

fn fact() -> Selector {
    Selector {
        space: "family".into(),
        fact: "heating".into(),
    }
}

fn save(expected_revision: u64) -> Command {
    Command::Write {
        selector: fact(),
        expected_revision,
    }
}

fn soon(seconds: i64) -> TestResult<Timestamp> {
    Ok(Timestamp::now().checked_add(jiff::SignedDuration::from_secs(seconds))?)
}

/// A space with one record that the second assistant wrote.
fn filled() -> TestResult<Rig> {
    let rig = Rig::new(Fixture::new(Mode::Hosted)?)?;
    rig.change(&rig.first, "create", create("family"), None)?;
    let write = access(&rig.second, InstanceRight::Write);
    let granted = rig.change(&rig.first, "write", permit(write, None), None)?;
    assert_eq!(granted["details"]["until_revoked"], true);
    assert_eq!(granted["details"]["recipient"], "second-uia");
    rig.change(&rig.second, "save", save(0), Some(TEXT))?;
    Ok(rig)
}

#[test]
fn private_stores_keep_their_bytes_and_refuse_rights_of_assistants() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    f.create("a")?;
    f.select(&["a"], "a", 0)?;
    f.allow("write-a", Right::Write, "a")?;
    f.change("save-a", write("a", 0, None), Some(TEXT))?;
    let mut state = f.state()?;
    let encoded = serde_json::to_string(&state)?;
    assert!(!encoded.contains("instance_grants") && !encoded.contains("\"author\""));
    assert_eq!(
        serde_json::to_value(f.namespace()?)?
            .as_object()
            .map(serde_json::Map::len),
        Some(2)
    );
    let again: State = serde_json::from_str(&encoded)?;
    assert_eq!(serde_json::to_string(&again)?, encoded);

    let rig = Rig::new(f)?;
    let to = access(&rig.second, InstanceRight::Write);
    let grant = InstanceGrant {
        space: "a".into(),
        instance: to.assistant.clone(),
        right: to.right,
        purpose: to.purpose,
        expires_at: None,
        revision: NonZeroU64::MIN,
        binding: binding(&rig.second)?,
        processor: None,
        approved_by: rig.context(&rig.first).identity,
    };
    assert!(state.valid(&rig.f.namespace()?));
    state.instance_grants.insert(
        Access {
            space: "a".into(),
            ..to
        }
        .key()?,
        grant,
    );
    assert!(!state.valid(&rig.f.namespace()?));
    Ok(())
}

#[test]
fn an_empty_listing_creates_nothing_and_both_assistants_resolve_one_store() -> TestResult {
    let rig = Rig::new(Fixture::new(Mode::Hosted)?)?;
    let listed = rig.view(Command::List)?;
    assert_eq!(listed["revision"], 0);
    assert_eq!(listed["assistants"].as_array().map(Vec::len), Some(2));
    let namespace = rig.namespace()?;
    assert!(store::Store::existing(&rig.root, &namespace, false).is_err());
    assert!(namespace == Namespace::shared(&rig.second, rig.f.context(false).member)?);
    assert!(namespace != rig.f.namespace()?);
    Ok(())
}

#[test]
fn only_a_granted_author_writes_and_the_owner_can_forget() -> TestResult {
    let rig = filled()?;
    let shown = rig.view(Command::Show {
        space: "family".into(),
    })?;
    assert_eq!(shown["grants"][0]["state"], "active");
    assert_eq!(shown["grants"][0]["until_revoked"], true);
    assert_eq!(shown["records"][0]["author"], "second-uia");
    assert!(!shown.to_string().contains(TEXT));
    assert_eq!(rig.view(Command::Read(fact()))?["text"], TEXT);

    // Neither a missing grant nor an own one gives access to the record of
    // another author. The same change ID of another assistant is no replay.
    let attempt = |id: &str| {
        let args = SpaceArgs {
            mode: Mode::Hosted,
            mutation_id: Some(id.into()),
            confirm: None,
            action: Action::Shared(save(1)),
        };
        rig.call(&rig.first, &args, Some("The heating is on."))
    };
    assert!(attempt("other").is_err());
    let own = access(&rig.first, InstanceRight::Write);
    rig.change(&rig.first, "own-write", permit(own, None), None)?;
    assert!(attempt("other").is_err());
    assert!(attempt("save").is_err());

    // Without a confirmed processor nobody can receive the space.
    let read = Action::Shared(permit(access(&rig.second, InstanceRight::Read), None));
    let args = SpaceArgs {
        mode: Mode::Hosted,
        mutation_id: Some("read".into()),
        confirm: None,
        action: read,
    };
    assert!(rig.call(&rig.first, &args, None).is_err());

    let forget = Command::Forget {
        selector: fact(),
        expected_revision: 1,
    };
    rig.change(&rig.first, "forget", forget, None)?;
    assert!(rig.view(Command::Read(fact())).is_err());
    let state = rig.state()?;
    let row = &state.spaces["family"].records["heating"];
    assert_eq!(row.revision.get(), 2);
    assert!(row.value.is_none() && row.author.is_none());
    Ok(())
}

#[test]
fn a_recall_needs_the_read_grant_of_exactly_this_assistant_and_processor() -> TestResult {
    let rig = filled()?;
    let selected = RecordSelector::selection("family:heating").ok_or("selection")?;
    let mut state = rig.state()?;
    let context = rig.context(&rig.second);
    // Writing does not include reading.
    assert!(state.authorize_shared(&context, ROUTE, &selected).is_err());
    let read = access(&rig.second, InstanceRight::Read);
    rig.grant(&mut state, &read, &rig.second, None)?;
    let (proof, deadline) = state.authorize_shared(&context, ROUTE, &selected)?;
    assert_eq!(Some(deadline), context.device_grant.map(|grant| grant.1));
    let first = rig.context(&rig.first);
    assert!(state.authorize_shared(&first, ROUTE, &selected).is_err());
    assert!(
        state
            .authorize_shared(&context, "other-route", &selected)
            .is_err()
    );

    // A later assistant or model with the same name inherits nothing.
    let mut changed = rig.second.clone();
    changed.canonical_session = SessionId::new();
    let other = rig.context(&changed);
    assert!(state.authorize_shared(&other, ROUTE, &selected).is_err());
    let mut changed = rig.second.clone();
    changed.model_route = None;
    let other = rig.context(&changed);
    assert!(state.authorize_shared(&other, ROUTE, &selected).is_err());

    // A new grant of the same right is a new decision.
    let revision = state.shared_revision(&read)?.ok_or("grant")?.get();
    assert!(state.revoke_shared(&read, revision + 1).is_err());
    state.revoke_shared(&read, revision)?;
    assert!(state.authorize_shared(&context, ROUTE, &selected).is_err());
    let end = soon(60)?;
    rig.grant(&mut state, &read, &rig.second, Some(end))?;
    let (again, deadline) = state.authorize_shared(&context, ROUTE, &selected)?;
    assert!(again != proof && deadline == end);
    let late = Context {
        now: end,
        ..rig.context(&rig.second)
    };
    assert!(state.authorize_shared(&late, ROUTE, &selected).is_err());
    assert!(
        rig.grant(&mut state, &read, &rig.second, Some(Timestamp::UNIX_EPOCH))
            .is_err()
    );
    Ok(())
}

#[test]
fn an_own_name_hides_the_shared_space_and_private_ones_stay_out_of_reach() -> TestResult {
    let rig = filled()?;
    rig.f.create("private")?;
    let selected =
        RecordSelector::selection("family:heating,private:heating").ok_or("selection")?;
    let (own, others) = rig.f.state()?.split_own(&selected);
    assert!(own == selected[1..] && others == selected[..1]);
    let mut state = rig.state()?;
    let read = access(&rig.second, InstanceRight::Read);
    rig.grant(&mut state, &read, &rig.second, None)?;
    let context = rig.context(&rig.second);
    assert!(state.authorize_shared(&context, ROUTE, &others).is_ok());
    assert!(state.authorize_shared(&context, ROUTE, &own).is_err());
    assert!(state.authorize_shared(&context, ROUTE, &selected).is_err());
    let private = rig.f.state()?;
    assert!(private.authorize_shared(&context, ROUTE, &own).is_err());

    // Even an empty own space of that name wins.
    rig.f.create("family")?;
    let (own, others) = rig.f.state()?.split_own(&selected);
    assert!(own == selected && others.is_empty());
    Ok(())
}

#[test]
fn the_acting_assistant_and_every_listed_state_follow_the_catalog() -> TestResult {
    let rig = filled()?;
    require_acting(&rig.context(&rig.second))?;
    let mut stale = rig.second.clone();
    stale.config_revision = NonZeroU64::new(2).ok_or("revision")?;
    assert!(require_acting(&rig.context(&stale)).is_err());

    let mut state = rig.state()?;
    let read = access(&rig.second, InstanceRight::Read);
    rig.grant(&mut state, &read, &rig.second, None)?;
    let context = rig.context(&rig.first);
    let mut roster = Roster::load(&context)?;
    let grant = state.instance_grants[&read.key()?].clone();
    // No route can be computed, so a read grant never looks active.
    assert!(roster.state_of(&grant, context.now) == AssistantSharedMemoryState::ModelChanged);
    let ended = InstanceGrant {
        expires_at: Some(context.now),
        ..grant.clone()
    };
    assert!(roster.state_of(&ended, context.now) == AssistantSharedMemoryState::Expired);
    let foreign = InstanceGrant {
        binding: binding(&rig.first)?,
        ..grant.clone()
    };
    assert!(roster.state_of(&foreign, context.now) == AssistantSharedMemoryState::Unavailable);
    roster.records.remove("second-uia");
    assert!(roster.state_of(&grant, context.now) == AssistantSharedMemoryState::Unavailable);
    let revision = grant.revision.get();
    state.revoke_shared(&read, revision)?;
    assert!(state.shared_revision(&read)?.is_none());
    Ok(())
}
