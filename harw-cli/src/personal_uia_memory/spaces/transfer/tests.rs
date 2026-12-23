//! Two real sealed stores of one fixture, or one store with a real mounted
//! project. Only the guards of the installed assistant are left out.

use std::{error::Error, path::PathBuf};

use clap::Parser as _;
use harw_memory::{Fact, FactScope, FactStore, FactType};
use harw_protocol::uia::AssistantSensitivity as Sensitivity;
use harw_secrets::SecretRecord;

use super::super::{
    model::ValueRecord,
    settings::tests::rewrite,
    tests::{Fixture, scope, selector, write},
};
use super::*;
use crate::{
    cli::{Cli, Command, UiaAction},
    personal_uia_memory::MemoryAction,
    runtime_entry::memory_fixture::World,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const TEXT: &str = "The kettle whistles at noon.";
const PAIRS: [(Mode, Mode); 3] = [
    (Mode::Local, Mode::Hosted),
    (Mode::Hosted, Mode::Local),
    (Mode::Local, Mode::Private),
];

fn command(tail: &[&str]) -> TestResult<SpaceArgs> {
    let base = ["harw", "uia", "memory", "--device", "device-a", "spaces"];
    let cli = Cli::try_parse_from([base.as_slice(), tail].concat())?;
    let Some(Command::Uia {
        action: UiaAction::Memory(args),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    let MemoryAction::Spaces(spaces) = args.action else {
        return Err("wrong memory action".into());
    };
    Ok(spaces)
}

/// From `a:label` at revision 1 to a new `b:label`.
fn plan(from_mode: Mode, to_mode: Mode) -> Transfer {
    Transfer {
        from_mode,
        from: "a:label".into(),
        expected_source_revision: 1,
        to_mode,
        to: "b:label".into(),
        expected_revision: 0,
    }
}

/// One store of the fixture's owner.
struct Place<'a> {
    context: Context<'a>,
    namespace: Namespace,
}

impl<'a> Place<'a> {
    /// The fixture itself is a hosted one.
    fn of(f: &'a Fixture, mode: Mode) -> TestResult<Self> {
        let context = f.context(false);
        if mode == Mode::Hosted {
            return Ok(Self {
                namespace: f.namespace()?,
                context,
            });
        }
        let context = Context {
            device_grant: None,
            source_epoch: None,
            ..context
        };
        Ok(Self {
            namespace: local::namespace(&context, mode)?,
            context,
        })
    }

    fn side(&self) -> Side<'_, 'a> {
        Side {
            context: &self.context,
            namespace: &self.namespace,
        }
    }

    fn prepare(
        &self,
        id: &str,
        action: Action,
        body: Option<&str>,
    ) -> Result<(SpaceArgs, Value), HostError> {
        let args = SpaceArgs {
            mode: self.namespace.mode,
            mutation_id: Some(id.into()),
            confirm: None,
            action,
        };
        let preview = self.call(&args, body)?;
        Ok((args, preview))
    }

    fn call(&self, args: &SpaceArgs, body: Option<&str>) -> Result<Value, HostError> {
        execute(
            &self.context,
            &self.namespace,
            args,
            body,
            digest(&"fixture")?,
            || Ok(()),
        )
    }

    fn change(&self, id: &str, action: Action, body: Option<&str>) -> TestResult {
        let (mut args, preview) = self.prepare(id, action, body)?;
        args.confirm = token(&preview);
        assert_eq!(self.call(&args, body)?["state"], "applied");
        Ok(())
    }

    fn select(&self, read: &[&str], target: &str, revision: u64) -> TestResult {
        let action = Action::Select {
            read: read.iter().map(|name| (*name).to_owned()).collect(),
            write: Some(target.into()),
            expected_revision: revision,
        };
        self.change(&format!("select-{revision}"), action, None)
    }

    /// Two spaces with write grants, a readable `a:label` and `b` as target.
    fn stock(self, f: &Fixture, text: &str) -> TestResult<Self> {
        for space in ["a", "b"] {
            let action = Action::Create {
                space: space.into(),
                shared: false,
            };
            self.change(&format!("create-{space}"), action, None)?;
            let grant = f.grant(scope(Right::Write, space));
            self.change(&format!("write-{space}"), grant, None)?;
        }
        self.select(&["a", "b"], "a", 0)?;
        self.change("fact", write("a", 0, None), Some(text))?;
        self.change("read-a", f.grant(scope(Right::Read, "a")), None)?;
        self.select(&["a", "b"], "b", 1)?;
        Ok(self)
    }

    fn state(&self) -> Result<State, HostError> {
        store::Store::open(self.context.instance, &self.namespace, false)?.read()
    }
}

fn token(preview: &Value) -> Option<String> {
    preview["confirmation"].as_str().map(str::to_owned)
}

fn attempt(
    from: &Place<'_>,
    to: &Place<'_>,
    id: &str,
    command: &Transfer,
    confirm: Option<String>,
) -> Result<Value, HostError> {
    let args = SpaceArgs {
        mode: Mode::Hosted,
        mutation_id: Some(id.into()),
        confirm,
        action: Action::Transfer(command.clone()),
    };
    let scope = digest(&"fixture")?;
    copy(&from.side(), &to.side(), &args, command, scope, &|| Ok(()))
}

fn carry(from: &Place<'_>, to: &Place<'_>, id: &str, command: &Transfer) -> TestResult<Value> {
    let preview = attempt(from, to, id, command, None)?;
    assert_eq!(preview["state"], "preview");
    let applied = attempt(from, to, id, command, token(&preview))?;
    assert_eq!(applied["state"], "applied");
    Ok(applied)
}

fn says<T>(result: Result<T, HostError>, reason: &str) -> bool {
    matches!(result, Err(HostError::Denied(text)) if text == reason)
}

fn stored<'s>(state: &'s mut State, space: &str) -> TestResult<&'s mut ValueRecord> {
    Ok(state
        .spaces
        .get_mut(space)
        .and_then(|space| space.records.get_mut("label"))
        .and_then(|record| record.value.as_mut())
        .ok_or("no value")?)
}

#[test]
fn the_command_names_both_places_and_exactly_one_fact() -> TestResult {
    let tail = |from: &'static str, to_mode: &'static str| {
        [
            "transfer",
            "--from-mode",
            "local",
            "--from",
            from,
            "--expected-source-revision",
            "3",
            "--to-mode",
            to_mode,
            "--to",
            "b:label",
            "--expected-revision",
            "0",
            "--mutation-id",
            "copy",
        ]
    };
    let args = command(&tail("a:label", "hosted"))?;
    assert_eq!(args.mode, Mode::Hosted);
    assert!(args.action.uses_device_grant() && args.action.changes_store());
    assert!(!args.action.readonly() && !args.action.permitted_while_paused());
    assert!(!args.action.discloses() && !args.action.on_shared_store());
    let Action::Transfer(parsed) = &args.action else {
        return Err("wrong action".into());
    };
    assert_eq!(parsed.expected_source_revision, 3);
    assert_eq!(parsed.check(args.mode), Ok(()));
    for mode in [Mode::Local, Mode::Private] {
        assert_eq!(parsed.check(mode), Err(MODE.into()));
    }
    for from in ["a:label,a:other", "a:label,a:label", "a", "a:label,", ""] {
        let args = command(&tail(from, "hosted"))?;
        let Action::Transfer(parsed) = &args.action else {
            return Err("wrong action".into());
        };
        assert_eq!(parsed.check(Mode::Hosted), Err(SELECTOR.into()), "{from}");
    }
    assert!(command(&tail("a:label", "shared")).is_err());
    assert!(command(&["transfer", "--from-mode", "local", "--from", "a:label"]).is_err());

    use Mode::{Hosted, Local, Private};
    for (from, to, hosted, answer) in [
        (Hosted, Hosted, true, Ok(())),
        (Hosted, Local, true, Ok(())),
        (Hosted, Private, true, Err(PRIVATE_TARGET.to_owned())),
        (Local, Hosted, true, Ok(())),
        (Local, Local, false, Ok(())),
        (Local, Private, false, Ok(())),
        (Private, Hosted, true, Err(PRIVATE_SOURCE.to_owned())),
        (Private, Local, false, Err(PRIVATE_SOURCE.to_owned())),
        (Private, Private, false, Err(PRIVATE_SOURCE.to_owned())),
    ] {
        let plan = plan(from, to);
        assert_eq!(plan.check(Hosted), answer, "{from:?} {to:?}");
        assert_eq!(plan.hosted(), hosted);
        assert_eq!(plan.within_device(), (from, to) == (Local, Private));
    }
    Ok(())
}

#[test]
fn a_confirmed_copy_is_separate_and_needs_its_own_read_grant() -> TestResult {
    for (one, other) in PAIRS {
        let f = Fixture::new(Mode::Hosted)?;
        let from = Place::of(&f, one)?.stock(&f, TEXT)?;
        let to = Place::of(&f, other)?.stock(&f, "Something else.")?;
        let before = (from.state()?.revision, to.state()?.revision);
        let plan = plan(one, other);

        let preview = attempt(&from, &to, "copy", &plan, None)?;
        assert_eq!(preview["state"], "preview");
        assert_eq!(preview["text"], TEXT);
        assert_eq!(preview["mode"], json!(other));
        let details = &preview["details"];
        assert_eq!(details["source"]["mode"], json!(one));
        assert_eq!(details["source"]["revision"], 1);
        assert_eq!(details["source"]["sensitive"], false);
        assert_eq!(details["destination"]["mode"], json!(other));
        assert_eq!(details["destination"]["expected_revision"], 0);
        assert_eq!(details["destination"]["revision"], 1);
        assert_eq!(details["destination"]["replaces_text"], false);
        assert_eq!(details["readers"]["readership"], "own_device");
        assert_eq!(details["readers"]["requires_new_read_grants"], true);
        assert_eq!(details["source_unchanged"], true);
        assert_eq!(details["grants_moved"], false);
        assert_eq!(details["later_withdrawal_recalls_copy"], false);
        assert_eq!(to.state()?.revision, before.1);

        let applied = attempt(&from, &to, "copy", &plan, token(&preview))?;
        assert_eq!(applied["state"], "applied");
        assert_eq!(applied["receipt"], preview["receipt"]);
        assert!(!applied.to_string().contains("kettle"));
        assert_eq!(from.state()?.revision, before.0);

        let target = selector("b").checked()?;
        let mut state = to.state()?;
        assert!(state.read_right(&to.context, &target).is_err());
        let value = stored(&mut state, "b")?;
        assert!(value.origins.is_empty());
        let origin = value.transferred.as_ref().ok_or("no origin")?;
        let expected = if one == Mode::Hosted {
            Residence::Hosted
        } else {
            Residence::Local
        };
        assert_eq!(origin.residence, expected);
        assert_eq!(origin.digest, ContentDigest::of(TEXT.as_bytes()));
        assert_eq!(origin.revision, NonZeroU64::MIN);

        to.change("read-b", f.grant(scope(Right::Read, "b")), None)?;
        let read = SpaceArgs {
            mode: other,
            mutation_id: None,
            confirm: None,
            action: Action::Read(selector("b")),
        };
        assert_eq!(to.call(&read, None)?["text"], TEXT);
        let inspect = SpaceArgs {
            action: Action::Inspect(selector("b")),
            ..read
        };
        let shown = to.call(&inspect, None)?;
        assert_eq!(shown["transferred"]["residence"], json!(expected));

        // A text of the owner is no copy any more.
        to.change("edit", write("b", 1, None), Some("Written anew."))?;
        assert!(stored(&mut to.state()?, "b")?.transferred.is_none());
    }
    Ok(())
}

#[test]
fn a_replacement_reports_what_it_ends() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let from = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let to = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    to.change("older", write("b", 0, None), Some("An older text."))?;
    to.change("read-b", f.grant(scope(Right::Read, "b")), None)?;
    let mut plan = plan(Mode::Local, Mode::Hosted);
    assert!(attempt(&from, &to, "copy", &plan, None).is_err());
    plan.expected_revision = 1;
    let applied = carry(&from, &to, "copy", &plan)?;
    assert_eq!(applied["details"]["destination"]["replaces_text"], true);
    assert_eq!(applied["details"]["destination"]["revision"], 2);
    assert_eq!(applied["details"]["readers"]["read_grants_ended"], 1);
    let target = selector("b").checked()?;
    assert!(to.state()?.read_right(&to.context, &target).is_err());
    Ok(())
}

#[test]
fn every_missing_right_or_changed_revision_is_refused() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let private = Place::of(&f, Mode::Private)?.stock(&f, TEXT)?;
    let from = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let to = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    let good = plan(Mode::Local, Mode::Hosted);
    let refused = |plan: &Transfer| attempt(&from, &to, "copy", plan, None).is_err();
    assert!(!refused(&good));

    let banned = plan(Mode::Private, Mode::Hosted);
    assert!(says(
        attempt(&private, &to, "copy", &banned, None),
        PRIVATE_SOURCE
    ));
    // Naming it as another store does not help.
    assert!(says(
        attempt(&private, &to, "copy", &good, None),
        PRIVATE_SOURCE
    ));
    let banned = plan(Mode::Hosted, Mode::Private);
    assert!(says(
        attempt(&to, &private, "copy", &banned, None),
        PRIVATE_TARGET
    ));
    for place in [&from, &to] {
        let same = plan(place.namespace.mode, place.namespace.mode);
        assert!(says(attempt(place, place, "copy", &same, None), SAME_STORE));
    }

    let changes: [fn(&mut Transfer); 4] = [
        |plan| plan.expected_source_revision = 2,
        |plan| plan.expected_revision = 1,
        // Not the selected destination.
        |plan| plan.to = "a:other".into(),
        // Not readable.
        |plan| plan.from = "b:label".into(),
    ];
    for change in changes {
        let mut wrong = good.clone();
        change(&mut wrong);
        assert!(refused(&wrong));
    }

    let preview = attempt(&from, &to, "copy", &good, None)?;
    assert!(says(
        attempt(&from, &to, "copy", &good, Some("0".repeat(64))),
        INVALID_CONFIRMATION
    ));
    // A new source text is a new review, whatever the old token says.
    from.select(&["a", "b"], "a", 2)?;
    from.change("edit", write("a", 1, None), Some("It whistles later."))?;
    from.change("read-again", f.grant(scope(Right::Read, "a")), None)?;
    assert!(attempt(&from, &to, "copy", &good, token(&preview)).is_err());
    let mut next = good;
    next.expected_source_revision = 2;
    assert!(attempt(&from, &to, "copy", &next, token(&preview)).is_err());

    // Neither side can do without its own grant.
    let preview = attempt(&from, &to, "copy", &next, None)?;
    to.change("no-write", Action::Revoke(scope(Right::Write, "b")), None)?;
    assert!(attempt(&from, &to, "copy", &next, token(&preview)).is_err());
    to.change("write-back", f.grant(scope(Right::Write, "b")), None)?;
    assert!(!refused(&next));
    from.change("no-read", Action::Revoke(scope(Right::Read, "a")), None)?;
    assert!(refused(&next));
    assert!(to.state()?.spaces["b"].records.is_empty());
    Ok(())
}

#[test]
fn the_same_id_never_writes_twice_and_needs_no_source() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let from = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let to = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    let plan = plan(Mode::Local, Mode::Hosted);
    let preview = attempt(&from, &to, "copy", &plan, None)?;
    let applied = attempt(&from, &to, "copy", &plan, token(&preview))?;
    let revision = to.state()?.revision;
    let again = |holds: bool| -> TestResult {
        for confirm in [None, token(&preview)] {
            let reply = attempt(&from, &to, "copy", &plan, confirm)?;
            assert_eq!(reply["state"], "replayed");
            assert_eq!(reply["receipt"], applied["receipt"]);
            assert_eq!(reply["destination_has_copy"], holds);
            assert!(!reply.to_string().contains("kettle"));
        }
        Ok(())
    };
    again(true)?;
    assert_eq!(to.state()?.revision, revision);
    assert_eq!(to.state()?.spaces["b"].records.len(), 1);

    let forget = |space| Action::Forget {
        selector: selector(space),
        expected_revision: 1,
    };
    from.change("forget", forget("a"), None)?;
    again(true)?;
    // A suspended space still has it.
    for online in [false, true] {
        let space = "b".into();
        let action = Action::Availability { space, online };
        to.change(&format!("online-{online}"), action, None)?;
        again(true)?;
    }
    let mut other = plan.clone();
    other.to = "b:other".into();
    assert!(attempt(&from, &to, "copy", &other, None).is_err());
    to.change("forget", forget("b"), None)?;
    again(false)?;
    Ok(())
}

#[test]
fn a_derivative_needs_every_origin() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let from = Place::of(&f, Mode::Hosted)?.stock(&f, "The stove is old.")?;
    f.create("c")?;
    f.allow("write-c", Right::Write, "c")?;
    f.allow("derive-a", Right::Derive, "a")?;
    f.select(&["a", "c"], "c", 2)?;
    f.change("derived", write("c", 0, Some("a:label")), Some(TEXT))?;
    f.allow("read-c", Right::Read, "c")?;
    let to = Place::of(&f, Mode::Local)?.stock(&f, "Something else.")?;
    let mut plan = plan(Mode::Hosted, Mode::Local);
    plan.from = "c:label".into();
    let preview = attempt(&from, &to, "copy", &plan, None)?;
    let origins = &preview["details"]["source"]["origins"];
    assert_eq!(origins[0]["source"]["space"], "a");
    carry(&from, &to, "first", &plan)?;
    // The copy stands alone, so it can never name records of another store.
    assert!(stored(&mut to.state()?, "b")?.origins.is_empty());

    plan.expected_revision = 1;
    let preview = attempt(&from, &to, "second", &plan, None)?;
    let revoke = Action::Revoke(scope(Right::Derive, "a"));
    f.change("revoke", revoke, None)?;
    assert!(attempt(&from, &to, "second", &plan, token(&preview)).is_err());
    assert!(attempt(&from, &to, "third", &plan, None).is_err());
    Ok(())
}

fn project_fact(repo: &Path, body: &str) -> TestResult {
    let now = time::OffsetDateTime::now_utc();
    let source = FactStore::open(&repo.join(".harw/memories"), FactScope::Project)?;
    source.write(&Fact {
        name: "label".into(),
        description: "project fixture".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: now,
        updated: now,
        confidence: 1.0,
        sources: Vec::new(),
        tags: Vec::new(),
        body: body.into(),
    })?;
    Ok(())
}

fn mount(repo: &Path, revision: &str) -> TestResult<Action> {
    let key = harw_home::project_key(repo);
    let args = command(&[
        "mount",
        "--project-key",
        &key,
        "--space",
        "repo",
        "--fact",
        "label",
        "--expected-revision",
        revision,
    ])?;
    Ok(args.action)
}

/// A readable `repo:label` from a trusted ordinary project, next to `stock`.
fn mounted<'a>(
    f: &'a Fixture,
    world: &'a World,
    mode: Mode,
) -> TestResult<(Place<'a>, PathBuf, Transfer)> {
    let repo = world.folder("open")?;
    project_fact(&repo, TEXT)?;
    harw_home::trust_project(&world.home, &repo)?;
    let place = Place::of(f, mode)?.stock(f, "Something else.")?;
    let place = Place {
        context: Context {
            home: &world.home,
            ..place.context
        },
        namespace: place.namespace,
    };
    place.change("mount", mount(&repo, "0")?, None)?;
    place.select(&["repo", "b"], "b", 2)?;
    let mut plan = plan(mode, mode);
    plan.from = "repo:label".into();
    Ok((place, repo, plan))
}

#[test]
fn a_mounted_fact_is_copied_only_by_this_command() -> TestResult {
    for mode in [Mode::Hosted, Mode::Local] {
        let f = Fixture::new(Mode::Hosted)?;
        let world = World::new()?;
        let (place, _, mut plan) = mounted(&f, &world, mode)?;
        // The mount alone releases nothing.
        assert!(attempt(&place, &place, "copy", &plan, None).is_err());
        place.change("read-repo", f.grant(scope(Right::Read, "repo")), None)?;
        let mut derive = scope(Right::Derive, "repo");
        derive.destination = Some("b".into());
        assert!(place.prepare("derive", f.grant(derive), None).is_err());
        let derived = write("b", 0, Some("repo:label"));
        assert!(place.prepare("derived", derived, Some(TEXT)).is_err());

        let applied = carry(&place, &place, "copy", &plan)?;
        assert_eq!(applied["details"]["source"]["mount"]["kind"], "project");
        let mut state = place.state()?;
        assert!(state.valid(&place.namespace));
        let origin = stored(&mut state, "b")?.transferred.as_ref();
        assert!(origin.is_some_and(|from| from.residence == Residence::Project));
        let target = selector("b").checked()?;
        assert_eq!(state.open_body(&place.context, &target)?.as_str(), TEXT);

        // Also into the other store, but never into a private one.
        let other = if mode == Mode::Hosted {
            Mode::Local
        } else {
            Mode::Hosted
        };
        let beside = Place::of(&f, other)?.stock(&f, "Something else.")?;
        plan.to_mode = other;
        carry(&place, &beside, "beside", &plan)?;
        let private = Place::of(&f, Mode::Private)?.stock(&f, "Something else.")?;
        plan.to_mode = Mode::Private;
        assert!(says(
            attempt(&place, &private, "private", &plan, None),
            PRIVATE_TARGET
        ));
    }
    Ok(())
}

#[test]
fn a_mounted_source_is_proved_again_at_the_commit() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let world = World::new()?;
    let (place, repo, mut plan) = mounted(&f, &world, Mode::Hosted)?;
    place.change("read-repo", f.grant(scope(Right::Read, "repo")), None)?;
    let state = place.state()?;
    let context = &place.context;
    let incoming = pin(&state, context, &plan, true)?;
    let preview = attempt(&place, &place, "copy", &plan, None)?;
    assert!(incoming.require_same(&state, context, &plan).is_ok());

    project_fact(&repo, "Nothing whistles.")?;
    assert!(incoming.require_same(&state, context, &plan).is_err());
    assert!(attempt(&place, &place, "copy", &plan, token(&preview)).is_err());

    place.change("refresh", mount(&repo, "1")?, None)?;
    let grant = f.grant(scope(Right::Read, "repo"));
    place.change("read-refreshed", grant, None)?;
    plan.expected_source_revision = 2;
    let state = place.state()?;
    let incoming = pin(&state, context, &plan, true)?;
    let preview = attempt(&place, &place, "copy", &plan, None)?;
    harw_home::untrust_project(&world.home, &repo)?;
    assert!(incoming.require_same(&state, context, &plan).is_err());
    assert!(attempt(&place, &place, "copy", &plan, token(&preview)).is_err());

    harw_home::trust_project(&world.home, &repo)?;
    assert!(incoming.require_same(&state, context, &plan).is_ok());
    // Now nothing proves that the project has no memory of its own.
    world.damage_registry()?;
    assert!(incoming.require_same(&state, context, &plan).is_err());
    assert!(attempt(&place, &place, "copy", &plan, token(&preview)).is_err());
    assert!(place.state()?.spaces["b"].records.is_empty());
    Ok(())
}

#[test]
fn an_own_end_stays_and_the_sensitive_mark_travels() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let hosted = Place::of(&f, Mode::Hosted)?.stock(&f, TEXT)?;
    let local = Place::of(&f, Mode::Local)?.stock(&f, "Something else.")?;
    let out = plan(Mode::Hosted, Mode::Local);
    let source = selector("a").checked()?;
    let soon = hosted
        .context
        .now
        .checked_add(jiff::SignedDuration::from_secs(300))?;
    rewrite(&f, |state| {
        assert!(
            state
                .set_terms(&source, Sensitivity::Normal, Some(soon))
                .is_ok()
        );
    })?;
    assert!(says(attempt(&hosted, &local, "copy", &out, None), OWN_END));

    rewrite(&f, |state| {
        assert!(
            state
                .set_terms(&source, Sensitivity::Sensitive, None)
                .is_ok()
        );
    })?;
    let applied = carry(&hosted, &local, "copy", &out)?;
    assert_eq!(applied["details"]["source"]["sensitive"], true);
    let mut state = local.state()?;
    // Only the hosted store knows terms.
    assert!(state.terms.is_empty());
    let origin = stored(&mut state, "b")?.transferred.as_ref();
    assert!(origin.is_some_and(|from| from.sensitive));

    local.change("read-b", f.grant(scope(Right::Read, "b")), None)?;
    let mut back = plan(Mode::Local, Mode::Hosted);
    back.from = "b:label".into();
    carry(&local, &hosted, "back", &back)?;
    let state = hosted.state()?;
    assert!(!state.automatic_allowed(&selector("b").checked()?));
    assert_eq!(state.terms.len(), 2);
    Ok(())
}

#[test]
fn the_local_store_beside_a_hosted_one_belongs_to_the_active_profile() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let hosted = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    let _local = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let plan = plan(Mode::Local, Mode::Hosted);
    let active = harw_home::active_profile_name(hosted.context.home);
    let run =
        |profile: &str, check: &dyn Fn() -> Result<(), HostError>| -> Result<Value, HostError> {
            let args = SpaceArgs {
                mode: Mode::Hosted,
                mutation_id: Some("copy".into()),
                confirm: None,
                action: Action::Transfer(plan.clone()),
            };
            with_hosted(
                &hosted.context,
                &hosted.namespace,
                profile,
                &args,
                &plan,
                digest(&"fixture")?,
                check,
            )
        };
    assert_eq!(run(&active, &|| Ok(()))?["text"], TEXT);
    assert!(run("another", &|| Ok(())).is_err());
    assert!(run(&active, &|| Err(HostError::Revoked)).is_err());
    Ok(())
}

/// The form of a value before copies existed.
#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldValue {
    digest: ContentDigest,
    sealed: SecretRecord,
    origins: Vec<Origin>,
}

#[test]
fn an_older_binary_refuses_a_copy_and_reads_everything_else() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let from = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let to = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    assert!(!serde_json::to_string(&to.state()?)?.contains("\"transferred\""));
    carry(&from, &to, "copy", &plan(Mode::Local, Mode::Hosted))?;
    let state = serde_json::to_value(to.state()?)?;
    let old = |space: &str| {
        let value = state["spaces"][space]["records"]["label"]["value"].clone();
        serde_json::from_value::<OldValue>(value).is_ok()
    };
    assert!(old("a"));
    assert!(!old("b"));
    Ok(())
}

#[test]
fn a_store_accepts_an_origin_only_on_an_own_plain_copy() -> TestResult {
    let f = Fixture::new(Mode::Hosted)?;
    let from = Place::of(&f, Mode::Local)?.stock(&f, TEXT)?;
    let to = Place::of(&f, Mode::Hosted)?.stock(&f, "Something else.")?;
    carry(&from, &to, "copy", &plan(Mode::Local, Mode::Hosted))?;
    let valid = |state: &State| state.valid(&to.namespace);
    assert!(valid(&to.state()?));

    let mut state = to.state()?;
    if let Some(origin) = &mut stored(&mut state, "b")?.transferred {
        origin.digest = ContentDigest::of(b"another text");
    }
    assert!(!valid(&state));

    let mut state = to.state()?;
    let value = stored(&mut state, "b")?;
    value.origins.push(Origin {
        selector: selector("a").checked()?,
        revision: NonZeroU64::MIN,
        digest: value.digest,
        author: to.context.identity.clone(),
        read: NonZeroU64::MIN,
        transfer: NonZeroU64::MIN,
    });
    assert!(!valid(&state));
    stored(&mut state, "b")?.transferred = None;
    assert!(valid(&state));

    let mut state = to.state()?;
    let root: mounts::Root = serde_json::from_value(json!({
        "source": {"source": "profile", "profile": "default"},
        "identity": to.context.identity, "directory": [1, 1],
    }))?;
    state.spaces.get_mut("b").ok_or("no space")?.external = Some(root);
    assert!(!valid(&state));
    stored(&mut state, "b")?.transferred = None;
    assert!(valid(&state));
    Ok(())
}
