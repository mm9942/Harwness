//! Exercise the real CLI parser, sealed filesystem, independent grant checks
//! and restart path. The fixture supplies only the already verified operator.

use std::{error::Error, fs, os::unix::fs::PermissionsExt as _};

use clap::Parser;

use super::super::{MemoryAction, storage::policy_fixture};
use super::*;
use crate::{
    cli::{Cli, Command, UiaAction},
    personal_uia_provision::open_private,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

pub(super) struct Fixture {
    _root: tempfile::TempDir,
    instance: File,
    catalog: PersonalUiaRecord,
    member: VerifiedUserMembership,
    send: PersonalUiaGrantState,
    mode: Mode,
}

impl Fixture {
    pub(super) fn new(mode: Mode) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let instance = open_private(root.path())?;
        let (catalog, member, send, _) = policy_fixture()?;
        Ok(Self {
            _root: root,
            instance,
            catalog,
            member,
            send,
            mode,
        })
    }

    pub(super) fn namespace(&self) -> Result<Namespace, HostError> {
        Namespace::new(&self.catalog, &self.member, self.mode)
    }

    pub(super) fn context(&self, discloses: bool) -> Context<'_> {
        Context {
            home: self._root.path(),
            instance: &self.instance,
            owner: MemoryOwner::Installed {
                catalog: &self.catalog,
                member: &self.member,
            },
            identity: Identity::from_member(&self.member),
            send: discloses.then_some(&self.send),
            device_grant: (self.mode == Mode::Hosted)
                .then_some((self.send.revision, self.send.expires_at)),
            processor: discloses.then_some("fixture-route"),
            source_epoch: (self.mode == Mode::Hosted).then_some(NonZeroU64::MIN),
            now: Timestamp::now(),
        }
    }

    pub(super) fn call(&self, args: &SpaceArgs, body: Option<&str>) -> Result<Value, HostError> {
        let context = self.context(
            args.action.discloses()
                || matches!(args.action, Action::Clients(clients::Command::Share { .. })),
        );
        self.call_as(&context, args, body)
    }

    pub(super) fn call_as(
        &self,
        context: &Context<'_>,
        args: &SpaceArgs,
        body: Option<&str>,
    ) -> Result<Value, HostError> {
        execute(
            context,
            &self.namespace()?,
            args,
            body,
            digest(&self.catalog)?,
            || Ok(()),
        )
    }

    pub(super) fn change(&self, id: &str, action: Action, body: Option<&str>) -> TestResult<Value> {
        let mut args = SpaceArgs {
            mode: self.mode,
            action,
            mutation_id: Some(id.into()),
            confirm: None,
        };
        let preview = self.call(&args, body)?;
        assert_eq!(preview["state"], "preview");
        args.confirm = Some(
            preview["confirmation"]
                .as_str()
                .ok_or("missing token")?
                .to_owned(),
        );
        let committed = self.call(&args, body)?;
        assert_eq!(committed["state"], "applied");
        assert_eq!(committed["receipt"], preview["receipt"]);
        Ok(committed)
    }

    pub(super) fn state(&self) -> Result<State, HostError> {
        store::Store::open(&self.instance, &self.namespace()?, false)?.read()
    }

    pub(super) fn create(&self, name: &str) -> TestResult {
        self.change(
            &format!("create-{name}"),
            Action::Create {
                space: name.to_owned(),
                shared: name == "shared",
            },
            None,
        )?;
        Ok(())
    }

    pub(super) fn select(&self, read: &[&str], write: &str, revision: u64) -> TestResult {
        self.change(
            &format!("profile-{revision}"),
            Action::Select {
                read: read.iter().map(|name| (*name).to_owned()).collect(),
                write: Some(write.to_owned()),
                expected_revision: revision,
            },
            None,
        )?;
        Ok(())
    }

    pub(super) fn grant(&self, scope: GrantScope) -> Action {
        let right = scope.right;
        Action::Grant {
            scope,
            expires_at: Some(self.send.expires_at.to_string()),
            allow_canonical_readership: matches!(
                right,
                Right::Inference | Right::Outreach | Right::Work
            ),
            allow_background: matches!(right, Right::Outreach | Right::Work),
        }
    }

    /// The device grant lasts until it is revoked, as for an Owner device.
    pub(super) fn until_revoked(mode: Mode) -> TestResult<Self> {
        let mut fixture = Self::new(mode)?;
        fixture.send.expires_at = Timestamp::MAX;
        Ok(fixture)
    }

    pub(super) fn expiring(&self, scope: GrantScope, end: Option<Timestamp>) -> Action {
        let mut action = self.grant(scope);
        if let Action::Grant { expires_at, .. } = &mut action {
            *expires_at = end.map(|time| time.to_string());
        }
        action
    }

    pub(super) fn allow(&self, id: &str, right: Right, space: &str) -> TestResult {
        self.change(id, self.grant(scope(right, space)), None)?;
        Ok(())
    }

    pub(super) fn prepare(&self, action: Action, body: Option<&str>) -> Result<Value, HostError> {
        self.call(
            &SpaceArgs {
                mode: self.mode,
                action,
                mutation_id: Some("review".into()),
                confirm: None,
            },
            body,
        )
    }

    fn authorize(
        &self,
        selectors: &str,
        right: Right,
        processor: &str,
    ) -> Result<ContentDigest, HostError> {
        let selected = RecordSelector::selection(selectors).ok_or_else(unavailable)?;
        let dest = recall::Destination {
            right,
            processor,
            send_revision: self.send.revision,
            send_expiry: self.send.expires_at,
        };
        self.state()?
            .authorize_all(&self.context(true), &dest, &selected)
            .map(|p| p.0)
    }
}

pub(super) fn selector(space: &str) -> Selector {
    Selector {
        space: space.to_owned(),
        fact: "label".into(),
    }
}

pub(super) fn write(space: &str, current: u64, derived: Option<&str>) -> Action {
    Action::Write {
        selector: selector(space),
        expected_revision: current,
        derived_from: derived.map(str::to_owned),
    }
}

pub(super) fn scope(right: Right, space: &str) -> GrantScope {
    GrantScope {
        right,
        space: space.into(),
        fact: (right != Right::Write).then(|| "label".into()),
        destination: (right == Right::Derive).then(|| "c".into()),
    }
}

#[test]
fn cli_space_selection_keeps_global_session_mode_separate() -> TestResult {
    let parse = |tail: &[&str]| {
        let base = ["harw", "uia", "memory", "--device", "device-a", "spaces"];
        Cli::try_parse_from([base.as_slice(), tail].concat())
    };
    let cli = parse(&[
        "select",
        "--read",
        "a,b",
        "--write",
        "c",
        "--expected-revision",
        "0",
        "--memory-mode",
        "private",
        "--mutation-id",
        "select-1",
    ])?;
    let Some(Command::Uia {
        action: UiaAction::Memory(args),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    let MemoryAction::Spaces(spaces) = args.action else {
        return Err("wrong memory action".into());
    };
    assert!(matches!(spaces.mode, Mode::Private));
    assert!(matches!(spaces.action, Action::Select { read, write, .. }
        if read == ["a", "b"] && write.as_deref() == Some("c")));
    assert!(parse(&["write", "--space", "a", "--fact", "f"]).is_err());
    assert!(parse(&["clients", "status"]).is_ok());
    assert!(
        parse(&[
            "clients",
            "share",
            "--spaces",
            "a,b",
            "--view",
            "--save",
            "--forget",
            "--select",
            "--revoke",
            "--expires-at",
            "2027-01-02T03:04:05Z",
            "--mutation-id",
            "share-a"
        ])
        .is_ok()
    );
    assert!(parse(&["clients", "share", "--view"]).is_err());
    // A right between assistants needs a recipient and never a date.
    let access = [
        "shared",
        "grant",
        "--space",
        "family",
        "--assistant",
        "second-uia",
        "--right",
        "read",
    ];
    assert!(parse(&access).is_ok());
    assert!(parse(&[access.as_slice(), &["--purpose", "lessons"]].concat()).is_ok());
    assert!(parse(&["shared", "grant", "--space", "family", "--right", "read"]).is_err());
    assert!(parse(&["shared", "revoke", "--space", "family", "--right", "read"]).is_err());
    assert!(parse(&["shared", "list"]).is_ok());
    // The end is optional here. `space_expiry` and `share_expiry` decide.
    assert!(parse(&["clients", "share", "--spaces", "a", "--view"]).is_ok());
    let grant = ["grant", "--right", "write", "--space", "a"];
    assert!(parse(&grant).is_ok());
    assert!(parse(&[grant.as_slice(), &["--expires-at", "2027-01-02T03:04:05Z"]].concat()).is_ok());
    // One question to a processor keeps its own mandatory limit.
    let ask = [
        "ask",
        "--thread",
        "art",
        "--provider-id",
        "local-gguf",
        "--model-id",
        "model",
    ];
    assert!(parse(&ask).is_err());
    assert!(parse(&[ask.as_slice(), &["--expires-at", "2027-01-02T03:04:05Z"]].concat()).is_ok());
    let project = [
        "clients",
        "share",
        "--project-records",
        "repo:label",
        "--expires-at",
        "2027-01-02T03:04:05Z",
    ];
    assert!(parse(&project).is_err());
    assert!(parse(&[project.as_slice(), &["--view"]].concat()).is_ok());
    assert!(parse(&["clients", "unproject", "--space", "repo", "--fact", "label"]).is_ok());
    assert!(
        parse(&[
            "availability",
            "--space",
            "a",
            "--online",
            "false",
            "--mutation-id",
            "m"
        ])
        .is_ok()
    );
    Ok(())
}

#[test]
fn local_offline_write_cas_ack_recovery_key_loss_and_rollback() -> TestResult {
    let fixture = Fixture::new(Mode::Local)?;
    let create = || Action::Create {
        space: "a".into(),
        shared: false,
    };
    fixture.prepare(create(), None)?;
    assert_eq!(fs::read_dir(fixture._root.path())?.count(), 0);
    fixture.create("a")?;
    fixture.select(&["a"], "a", 0)?;
    fixture.allow("local-write", Right::Write, "a")?;
    let text = "durable local test marker\n";
    let args = || SpaceArgs {
        mode: Mode::Local,
        mutation_id: Some("offline-ack".into()),
        confirm: None,
        action: write("a", 0, None),
    };
    let mut request = args();
    let preview = fixture.call(&request, Some(text))?;
    assert!(!preview.to_string().contains("durable local"));
    request.confirm = Some(
        preview["confirmation"]
            .as_str()
            .ok_or("missing token")?
            .to_owned(),
    );
    assert!(fixture.call(&request, Some("different")).is_err());
    let committed = fixture.call(&request, Some(text))?;
    assert_eq!(committed["record_revision"], 1);
    let replayed = fixture.call(&request, Some(text))?;
    assert_eq!(replayed["state"], "replayed");
    assert_eq!(replayed["receipt"], committed["receipt"]);
    assert!(fixture.call(&request, Some("other")).is_err());
    assert!(
        fixture
            .prepare(write("a", 0, None), Some("conflict"))
            .is_err()
    );
    assert!(fixture.prepare(Action::Read(selector("a")), None).is_err());
    fixture.allow("local-read", Right::Read, "a")?;
    assert_eq!(
        fixture.prepare(Action::Read(selector("a")), None)?["text"],
        text
    );
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Inference, "a")), None)
            .is_err()
    );

    let namespace = fixture.namespace()?;
    let path = fixture
        ._root
        .path()
        .join(format!("memory-spaces-{}", namespace.id))
        .join("state.v1");
    let previous = fs::read(&path)?;
    assert!(
        !previous
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    );
    let locked = store::Store::open(&fixture.instance, &namespace, false)?;
    assert!(store::Store::open(&fixture.instance, &namespace, true).is_err());
    drop(locked);
    fixture.change(
        "forget",
        Action::Forget {
            selector: selector("a"),
            expected_revision: 1,
        },
        None,
    )?;
    let state = fixture.state()?;
    let tombstone = &state.spaces["a"].records["label"];
    assert_eq!(tombstone.revision.get(), 2);
    assert!(tombstone.value.is_none());
    assert_eq!(fixture.call(&request, Some(text))?["state"], "replayed");
    assert!(fixture.prepare(Action::Read(selector("a")), None).is_err());
    let after = fs::read(&path)?;
    fs::write(&path, &previous)?;
    assert!(fixture.state().is_err());
    fs::write(&path, after)?;
    assert!(fixture.state().is_ok());
    fs::remove_file(
        fixture
            ._root
            .path()
            .join(format!(".uia-key-{}/kek", namespace.purpose())),
    )?;
    assert!(fixture.state().is_err());
    Ok(())
}

#[test]
fn mixed_evidence_requires_every_source_and_only_the_selected_destination() -> TestResult {
    let mut fixture = Fixture::new(Mode::Hosted)?;
    for space in ["a", "shared", "c"] {
        fixture.create(space)?;
        fixture.allow(&format!("allow-{space}"), Right::Write, space)?;
    }
    for (revision, space) in ["a", "shared"].into_iter().enumerate() {
        fixture.select(&["a", "shared"], space, revision as u64)?;
        fixture.change(
            &format!("seed-{space}"),
            write(space, 0, None),
            Some("reviewed body\n"),
        )?;
        fixture.allow(&format!("read-{space}"), Right::Read, space)?;
    }
    fixture.select(&["a", "shared"], "c", 2)?;
    let reads = "a:label,shared:label";
    let infer = Right::Inference;
    let route = "fixture-route";
    assert!(fixture.authorize(reads, infer, route).is_err());
    fixture.allow("processor-a", infer, "a")?;
    assert!(fixture.authorize(reads, infer, route).is_err());
    fixture.allow("processor-b", infer, "shared")?;
    let proof = fixture.authorize(reads, infer, route)?;
    assert!(fixture.authorize(reads, infer, "other-processor").is_err());
    assert!(fixture.authorize(reads, Right::Outreach, route).is_err());
    fixture.allow("outreach-a", Right::Outreach, "a")?;
    assert!(fixture.authorize("a:label", Right::Outreach, route).is_ok());
    // Background work needs its own right for the exact processor.
    let work = |processor: &str| fixture.authorize("a:label", Right::Work, processor);
    assert!(work(route).is_err());
    fixture.allow("work-a", Right::Work, "a")?;
    assert!(work(route).is_ok());
    assert!(work("other-processor").is_err());
    fixture.member.key_fingerprint = [9; 32];
    assert!(fixture.authorize(reads, infer, route).is_err());
    fixture.member.key_fingerprint = [2; 32];
    assert!(fixture.authorize(reads, infer, route)? == proof);

    assert!(
        fixture
            .prepare(write("a", 1, None), Some("wrong destination"))
            .is_err()
    );
    fixture.allow("derive-a", Right::Derive, "a")?;
    assert!(
        fixture
            .prepare(write("c", 0, Some(reads)), Some("mixed"))
            .is_err()
    );
    fixture.allow("derive-b", Right::Derive, "shared")?;
    fixture.change(
        "suspend-c",
        Action::Availability {
            space: "c".into(),
            online: false,
        },
        None,
    )?;
    assert!(
        fixture
            .prepare(write("c", 0, Some(reads)), Some("mixed"))
            .is_err()
    );
    assert!(fixture.state()?.spaces["c"].records.is_empty());
    fixture.change(
        "resume-c",
        Action::Availability {
            space: "c".into(),
            online: true,
        },
        None,
    )?;
    fixture.change("derive-c", write("c", 0, Some(reads)), Some("mixed\n"))?;
    fixture.allow("read-c", Right::Read, "c")?;
    assert!(fixture.prepare(Action::Read(selector("c")), None).is_err());
    fixture.select(&["a", "shared", "c"], "c", 3)?;
    fixture.allow("processor-c", infer, "c")?;
    assert!(fixture.authorize("c:label", infer, route).is_ok());
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Outreach, "c")), None)
            .is_err()
    );
    let inspection = fixture.prepare(Action::Inspect(selector("c")), None)?;
    assert_eq!(inspection["origins"].as_array().ok_or("origins")?.len(), 2);
    fixture.change("revoke-b", Action::Revoke(scope(infer, "shared")), None)?;
    assert!(fixture.authorize("c:label", infer, route).is_err());
    assert!(fixture.authorize(reads, infer, route).is_err());
    assert!(fixture.authorize("a:label", infer, route).is_ok());
    fixture.change(
        "forget-b",
        Action::Forget {
            selector: selector("shared"),
            expected_revision: 1,
        },
        None,
    )?;
    let state = fixture.state()?;
    assert!(state.spaces["c"].records["label"].value.is_none());
    assert!(state.spaces["a"].records["label"].value.is_some());
    assert!(state.spaces["shared"].records["label"].value.is_none());
    Ok(())
}

#[test]
fn private_namespace_has_no_hosted_fallback_or_provider_right() -> TestResult {
    let mut fixture = Fixture::new(Mode::Private)?;
    fixture.create("a")?;
    fixture.select(&["a"], "a", 0)?;
    fixture.allow("allow-a", Right::Write, "a")?;
    fixture.change("write-a", write("a", 0, None), Some("canary\n"))?;
    fixture.allow("read-a", Right::Read, "a")?;
    assert_eq!(
        fixture.prepare(Action::Read(selector("a")), None)?["text"],
        "canary\n"
    );
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Outreach, "a")), None)
            .is_err()
    );
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Inference, "a")), None)
            .is_err()
    );
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Work, "a")), None)
            .is_err()
    );
    fixture.mode = Mode::Hosted;
    assert!(fixture.state()?.spaces.is_empty());
    assert!(
        fixture
            .authorize("a:label", Right::Inference, "fixture-route")
            .is_err()
    );
    fixture.mode = Mode::Private;
    fixture.member.issued_revision += 1;
    assert!(fixture.state()?.spaces.is_empty());
    Ok(())
}

#[test]
fn project_mount_rechecks_trust_and_live_version_and_keeps_source_unmodified() -> TestResult {
    use harw_memory::{Fact, FactScope, FactStore, FactType};
    let fixture = Fixture::new(Mode::Hosted)?;
    let home = fixture._root.path();
    let repo = home.join("fixture-repository");
    let memories = repo.join(".harw").join("memories");
    let source = FactStore::open(&memories, FactScope::Project)?;
    let now = time::OffsetDateTime::now_utc();
    let mut fact = Fact {
        name: "label".into(),
        description: "project fixture".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: now,
        updated: now,
        confidence: 1.0,
        sources: Vec::new(),
        tags: Vec::new(),
        body: "Synthetic cobalt beacon.".into(),
    };
    source.write(&fact)?;
    let project = harw_home::project_key(&repo);
    let mount = |version: &str| -> TestResult<Action> {
        let cli = Cli::try_parse_from([
            "harw",
            "uia",
            "memory",
            "--device",
            "device-a",
            "spaces",
            "mount",
            "--project-key",
            &project,
            "--space",
            "repo",
            "--fact",
            "label",
            "--expected-revision",
            version,
        ])?;
        let Some(Command::Uia {
            action: UiaAction::Memory(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        let MemoryAction::Spaces(spaces) = args.action else {
            return Err("wrong memory operation".into());
        };
        Ok(spaces.action)
    };
    assert!(fixture.prepare(mount("0")?, None).is_err());
    harw_home::trust_project(home, &repo)?;
    let mut review = SpaceArgs {
        mode: Mode::Hosted,
        mutation_id: Some("mount-one".into()),
        confirm: None,
        action: mount("0")?,
    };
    let preview = fixture.call(&review, None)?;
    assert!(!preview.to_string().contains("cobalt"));
    review.confirm = Some(
        preview["confirmation"]
            .as_str()
            .ok_or("no mount token")?
            .to_owned(),
    );
    fact.body = "Changed cobalt beacon.".into();
    source.write(&fact)?;
    assert!(fixture.call(&review, None).is_err());
    fixture.change("mount-two", mount("0")?, None)?;
    fixture.create("notes")?;
    fixture.select(&["repo", "notes"], "notes", 0)?;
    assert!(
        fixture
            .prepare(fixture.grant(scope(Right::Write, "repo")), None)
            .is_err()
    );
    let matches = |words| fixture.prepare(Action::Search { limit: 3 }, Some(words));
    assert_eq!(matches("cobalt")?["matches"], json!([]));
    fixture.allow("project-read", Right::Read, "repo")?;
    assert_eq!(matches("cobalt")?["matches"][0]["source"]["space"], "repo");
    assert_eq!(matches("cobalt")?["matches"][0]["mount"]["kind"], "project");
    assert!(
        fixture
            .authorize("repo:label", Right::Inference, "fixture-route")
            .is_err()
    );
    fixture.allow("project-inference", Right::Inference, "repo")?;
    assert!(
        fixture
            .authorize("repo:label", Right::Inference, "fixture-route")
            .is_ok()
    );
    harw_home::untrust_project(home, &repo)?;
    assert!(
        fixture
            .prepare(Action::Read(selector("repo")), None)
            .is_err()
    );
    assert_eq!(matches("cobalt")?["coverage"], "partial");
    assert_eq!(matches("cobalt")?["matches"], json!([]));
    harw_home::trust_project(home, &repo)?;
    fact.body = "Second source revision.".into();
    source.write(&fact)?;
    assert!(
        fixture
            .prepare(Action::Read(selector("repo")), None)
            .is_err()
    );
    fixture.change("refresh-one", mount("1")?, None)?;
    assert!(
        fixture
            .prepare(Action::Read(selector("repo")), None)
            .is_err()
    );
    fixture.allow("project-read-again", Right::Read, "repo")?;
    assert!(
        fixture.prepare(Action::Read(selector("repo")), None)?["text"]
            .as_str()
            .is_some_and(|text| text.contains("Second source"))
    );
    fixture.change(
        "forget-reference",
        Action::Forget {
            selector: selector("repo"),
            expected_revision: 2,
        },
        None,
    )?;
    assert!(source.read("label")?.is_some());
    Ok(())
}

#[test]
fn private_spaces_never_activate_profile_facts_and_denied_hits_cannot_displace_authorized_ones()
-> TestResult {
    let owner = Fixture::new(Mode::Private)?;
    let cli = Cli::try_parse_from([
        "harw",
        "uia",
        "memory",
        "--device",
        "device-a",
        "spaces",
        "mount",
        "--profile-source",
        "--space",
        "profile",
        "--fact",
        "label",
        "--expected-revision",
        "0",
    ])?;
    let Some(Command::Uia {
        action: UiaAction::Memory(memory),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    let MemoryAction::Spaces(args) = memory.action else {
        return Err("wrong action".into());
    };
    assert!(owner.prepare(args.action, None).is_err());
    for name in ["a", "b"] {
        owner.create(name)?;
    }
    owner.select(&["a", "b"], "a", 0)?;
    owner.allow("write-a", Right::Write, "a")?;
    owner.change("a-fact", write("a", 0, None), Some("Beacon cobalt navy\n"))?;
    owner.select(&["a", "b"], "b", 1)?;
    owner.allow("write-b", Right::Write, "b")?;
    owner.change("b-fact", write("b", 0, None), Some("Beacon\n"))?;
    owner.allow("read-b", Right::Read, "b")?;
    let found = owner.prepare(Action::Search { limit: 1 }, Some("beacon cobalt navy"))?;
    assert_eq!(found["matches"][0]["source"]["space"], "b");
    assert_eq!(found["matches"][0]["matched_terms"], 1);
    assert_eq!(found["more"], false);
    assert!(!found.to_string().contains("navy"));
    Ok(())
}

fn receipt(revision: u64) -> TestResult<(String, model::Receipt)> {
    let request = digest(&("receipt", revision))?;
    Ok((
        request.to_string(),
        model::Receipt {
            request,
            confirmation: request.to_string(),
            revision: NonZeroU64::new(revision).ok_or("zero revision")?,
            record_revision: None,
        },
    ))
}

fn journal(namespace: &Namespace, count: u64) -> TestResult<State> {
    let mut state = State::new(namespace);
    for revision in 1..=count {
        let (key, row) = receipt(revision)?;
        state.receipts.insert(key, row);
    }
    state.revision = count;
    Ok(state)
}

#[test]
fn full_receipt_journal_retires_only_its_oldest_prefix() -> TestResult {
    let namespace = Fixture::new(Mode::Hosted)?.namespace()?;
    let full = model::MAX_RECEIPTS as u64;
    let mut state = journal(&namespace, full)?;
    assert!(state.valid(&namespace));
    assert!(!state.has_room(1, false));
    assert!(state.make_room(1, false));
    assert!(state.valid(&namespace));
    // One slot for the mutation and one that always stays free for cleanup.
    assert_eq!(state.retired, 2);
    assert_eq!(state.revision, full);
    assert!(!state.receipts.contains_key(&receipt(1)?.0));
    assert!(!state.receipts.contains_key(&receipt(2)?.0));
    assert!(state.receipts.contains_key(&receipt(3)?.0));
    assert!(state.receipts.contains_key(&receipt(full)?.0));
    let kept = state.receipts.len();
    assert!(state.make_room(1, false));
    assert_eq!((state.retired, state.receipts.len()), (2, kept));

    // Cleanup needs no reserve and must fit even into a full journal.
    let mut state = journal(&namespace, full)?;
    assert!(state.make_room(1, true));
    assert_eq!(state.retired, 1);
    assert!(state.valid(&namespace));
    Ok(())
}

#[test]
fn retired_receipts_keep_old_files_readable_and_revisions_exact() -> TestResult {
    let namespace = Fixture::new(Mode::Hosted)?.namespace()?;
    let encoded = serde_json::to_string(&journal(&namespace, 3)?)?;
    let plain: Value = serde_json::from_str(&encoded)?;
    assert!(plain.get("retired").is_none());
    let reloaded: State = serde_json::from_str(&encoded)?;
    assert_eq!(reloaded.retired, 0);
    assert!(reloaded.valid(&namespace));

    let mut state = journal(&namespace, model::MAX_RECEIPTS as u64)?;
    assert!(state.make_room(1, false));
    let encoded = serde_json::to_string(&state)?;
    let plain: Value = serde_json::from_str(&encoded)?;
    assert_eq!(plain["retired"], 2);
    let mut reloaded: State = serde_json::from_str(&encoded)?;
    assert!(reloaded.valid(&namespace));
    reloaded.retired += 1;
    assert!(!reloaded.valid(&namespace));
    // A matching sum is not enough, every receipt must be past the prefix.
    reloaded.revision += 1;
    assert!(!reloaded.valid(&namespace));
    Ok(())
}

#[test]
fn newest_receipts_are_never_retired_for_a_large_reserve() -> TestResult {
    let namespace = Fixture::new(Mode::Hosted)?.namespace()?;
    let mut state = journal(&namespace, model::MAX_RECEIPTS as u64)?;
    assert!(!state.make_room(model::MAX_RECEIPTS, false));
    assert_eq!(state.retired, 0);
    assert_eq!(state.receipts.len(), model::MAX_RECEIPTS);
    assert!(state.valid(&namespace));
    Ok(())
}

#[test]
fn retired_mutation_id_cannot_repeat_its_effect() -> TestResult {
    let fixture = Fixture::new(Mode::Local)?;
    let namespace = fixture.namespace()?;
    let mut args = SpaceArgs {
        mode: Mode::Local,
        mutation_id: Some("create-once".into()),
        confirm: None,
        action: Action::Create {
            space: "a".into(),
            shared: false,
        },
    };
    let preview = fixture.call(&args, None)?;
    args.confirm = Some(
        preview["confirmation"]
            .as_str()
            .ok_or("missing token")?
            .to_owned(),
    );
    assert_eq!(fixture.call(&args, None)?["state"], "applied");
    assert_eq!(fixture.call(&args, None)?["state"], "replayed");
    {
        // Publish the successor that a full journal would have produced.
        let mut store = store::Store::open(&fixture.instance, &namespace, true)?;
        let mut state = store.read()?;
        state.receipts.clear();
        state.retired = state.revision;
        state.revision += 1;
        state.previous = store.head();
        let (key, row) = receipt(state.revision)?;
        state.receipts.insert(key, row);
        store.commit(&state, Timestamp::MAX, || Ok(()))?;
    }
    assert!(matches!(
        fixture.call(&args, None),
        Err(HostError::Denied(text)) if text == INVALID_CONFIRMATION
    ));
    args.confirm = None;
    assert!(fixture.call(&args, None).is_err());
    // The store stays writable and carries the retired prefix forward.
    fixture.create("b")?;
    let state = fixture.state()?;
    assert_eq!((state.retired, state.revision), (1, 3));
    assert_eq!(state.spaces.len(), 2);
    Ok(())
}

/// One undated grant per right on `a`, and a writable destination `c`.
fn undated_fixture() -> TestResult<Fixture> {
    let fixture = Fixture::until_revoked(Mode::Hosted)?;
    for space in ["a", "c"] {
        fixture.create(space)?;
        let grant = fixture.expiring(scope(Right::Write, space), None);
        fixture.change(&format!("write-{space}"), grant, None)?;
    }
    fixture.select(&["a", "c"], "a", 0)?;
    fixture.change("fact", write("a", 0, None), Some("reviewed body\n"))?;
    for (id, right) in [
        ("read", Right::Read),
        ("derive", Right::Derive),
        ("inference", Right::Inference),
        ("outreach", Right::Outreach),
    ] {
        let grant = fixture.expiring(scope(right, "a"), None);
        let applied = fixture.change(id, grant, None)?;
        assert!(applied["details"]["expires_at"].is_null());
        assert_eq!(applied["details"]["until_revoked"], true);
        assert_eq!(applied["details"]["device_grant_revision"], 1);
    }
    fixture.select(&["a", "c"], "c", 1)?;
    Ok(fixture)
}

#[test]
fn undated_grants_work_only_with_the_device_grant_they_were_approved_with() -> TestResult {
    let mut fixture = undated_fixture()?;
    let route = "fixture-route";
    let source = selector("a").checked()?;
    let state = fixture.state()?;
    assert_eq!(state.grants.len(), 6);
    assert!(state.grants.values().all(|grant| {
        grant.expires_at == Timestamp::MAX && grant.device_grant == Some(fixture.send.revision)
    }));
    assert!(
        fixture
            .authorize("a:label", Right::Inference, route)
            .is_ok()
    );
    assert!(fixture.authorize("a:label", Right::Outreach, route).is_ok());
    let derived = || write("c", 0, Some("a:label"));
    assert!(fixture.prepare(derived(), Some("derived\n")).is_ok());
    let inspected = fixture.prepare(Action::Inspect(selector("a")), None)?;
    assert!(
        inspected["grants"]
            .as_array()
            .ok_or("grants")?
            .iter()
            .all(|grant| grant["until_revoked"] == true && grant["device_grant_revision"] == 1)
    );

    // A withdrawn device grant and a renewed one refuse every bound right,
    // including one whose disclosure is not checked here.
    let renewed = NonZeroU64::new(2).map(|revision| (revision, Timestamp::MAX));
    let review = |action| SpaceArgs {
        mode: Mode::Hosted,
        action,
        mutation_id: Some("review".into()),
        confirm: None,
    };
    let query = |action| SpaceArgs {
        mode: Mode::Hosted,
        action,
        mutation_id: None,
        confirm: None,
    };
    for device_grant in [None, renewed] {
        let context = Context {
            device_grant,
            ..fixture.context(true)
        };
        assert!(state.read_right(&context, &source).is_err());
        for right in [
            Right::Read,
            Right::Write,
            Right::Derive,
            Right::Inference,
            Right::Outreach,
        ] {
            assert!(state.grant(&context, &scope(right, "a")).is_err());
        }
        for (action, body) in [(derived(), "derived\n"), (write("c", 0, None), "direct\n")] {
            assert!(
                fixture
                    .call_as(&context, &review(action), Some(body))
                    .is_err()
            );
        }
        let read = query(Action::Read(selector("a")));
        assert!(fixture.call_as(&context, &read, None).is_err());
        let found = fixture.call_as(
            &context,
            &query(Action::Search { limit: 1 }),
            Some("reviewed"),
        )?;
        assert_eq!(found["matches"], json!([]));
    }

    // Withdrawal needs no device grant.
    let context = Context {
        device_grant: None,
        ..fixture.context(false)
    };
    let mut revoke = SpaceArgs {
        mode: Mode::Hosted,
        action: Action::Revoke(scope(Right::Read, "a")),
        mutation_id: Some("withdraw".into()),
        confirm: None,
    };
    let preview = fixture.call_as(&context, &revoke, None)?;
    revoke.confirm = preview["confirmation"].as_str().map(str::to_owned);
    let applied = fixture.call_as(&context, &revoke, None)?;
    assert_eq!(applied["state"], "applied");

    fixture.send.revision = NonZeroU64::new(2).ok_or("revision")?;
    assert!(
        fixture
            .prepare(write("c", 0, None), Some("direct\n"))
            .is_err()
    );
    let again = fixture.expiring(scope(Right::Write, "c"), None);
    fixture.change("write-again", again, None)?;
    assert!(
        fixture
            .prepare(write("c", 0, None), Some("direct\n"))
            .is_ok()
    );
    Ok(())
}

#[test]
fn only_a_date_within_a_day_stands_without_a_device_grant() -> TestResult {
    let fixture = Fixture::until_revoked(Mode::Hosted)?;
    let live = fixture.context(false);
    let day = jiff::SignedDuration::from_secs(24 * 60 * 60);
    let now = live.now;
    let short = now.checked_add(day)?;
    let long = short.checked_add(day)?;
    let resolve = |context: &Context<'_>, mode, end: Option<Timestamp>| {
        let end = end.map(|time| time.to_string());
        mutations::space_expiry(context, mode, end.as_deref())
    };
    let revision = fixture.send.revision;
    assert!(resolve(&live, Mode::Hosted, Some(short))? == (short, None));
    assert!(resolve(&live, Mode::Hosted, Some(long))? == (long, Some(revision)));
    assert!(resolve(&live, Mode::Hosted, None)? == (Timestamp::MAX, Some(revision)));
    assert!(resolve(&live, Mode::Hosted, Some(now)).is_err());
    assert!(mutations::space_expiry(&live, Mode::Hosted, Some("tomorrow")).is_err());

    let bare = Context {
        device_grant: None,
        now,
        ..fixture.context(false)
    };
    assert!(resolve(&bare, Mode::Hosted, Some(short))? == (short, None));
    for end in [None, Some(long)] {
        assert!(resolve(&bare, Mode::Hosted, end).is_err());
        for mode in [Mode::Local, Mode::Private] {
            assert!(resolve(&live, mode, end).is_err());
        }
    }

    // A timed device grant also limits what is bound to it.
    let timed = Context {
        device_grant: Some((revision, long)),
        now,
        ..fixture.context(false)
    };
    assert!(resolve(&timed, Mode::Hosted, None)? == (long, Some(revision)));
    assert!(resolve(&timed, Mode::Hosted, Some(long.checked_add(day)?)).is_err());

    for mode in [Mode::Local, Mode::Private] {
        let device = Fixture::until_revoked(mode)?;
        device.create("a")?;
        let undated = device.expiring(scope(Right::Write, "a"), None);
        assert!(device.prepare(undated, None).is_err());
    }
    Ok(())
}

#[test]
fn dated_grants_keep_their_stored_form_and_their_independence() -> TestResult {
    let fixture = Fixture::until_revoked(Mode::Hosted)?;
    let soon = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(600))?;
    fixture.create("a")?;
    fixture.select(&["a"], "a", 0)?;
    for right in [Right::Write, Right::Read] {
        if right == Right::Read {
            fixture.change("fact", write("a", 0, None), Some("reviewed body\n"))?;
        }
        let grant = fixture.expiring(scope(right, "a"), Some(soon));
        let applied = fixture.change(&format!("{right:?}").to_lowercase(), grant, None)?;
        assert_eq!(applied["details"]["expires_at"], soon.to_string());
        assert!(applied["details"].get("until_revoked").is_none());
    }
    let state = fixture.state()?;
    for grant in state.grants.values() {
        let row = serde_json::to_value(grant)?;
        assert!(row.get("device_grant").is_none());
        let loaded: model::Grant = serde_json::from_value(row)?;
        assert!(loaded.device_grant.is_none());
    }
    let context = Context {
        device_grant: None,
        ..fixture.context(false)
    };
    assert!(
        state
            .read_right(&context, &selector("a").checked()?)
            .is_ok()
    );
    let dated = json!(fixture.expiring(scope(Right::Read, "a"), Some(soon)));
    assert_eq!(dated["expires_at"], soon.to_string());

    // An undated disclosure is refused rather than shortened to its read grant.
    let undated = fixture.expiring(scope(Right::Inference, "a"), None);
    assert!(matches!(
        fixture.prepare(undated, None),
        Err(HostError::Denied(text)) if text == mutations::READ_ENDS_FIRST
    ));
    // A device-local store can never hold a row bound to a device grant.
    let mut foreign = undated_fixture()?.state()?;
    assert!(foreign.valid(&foreign.namespace.clone()));
    foreign.namespace.mode = Mode::Local;
    assert!(!foreign.valid(&foreign.namespace.clone()));
    Ok(())
}

#[test]
fn an_undated_review_does_not_depend_on_the_clock_but_on_the_device_grant() -> TestResult {
    let mut fixture = Fixture::until_revoked(Mode::Hosted)?;
    fixture.create("a")?;
    let token = |fixture: &Fixture, end, later: i64| -> TestResult<Value> {
        let context = Context {
            now: Timestamp::now().checked_add(jiff::SignedDuration::from_secs(later))?,
            ..fixture.context(false)
        };
        let args = SpaceArgs {
            mode: Mode::Hosted,
            action: fixture.expiring(scope(Right::Write, "a"), end),
            mutation_id: Some("review".into()),
            confirm: None,
        };
        Ok(fixture.call_as(&context, &args, None)?["confirmation"].clone())
    };
    let soon = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(600))?;
    let undated = token(&fixture, None, 0)?;
    let dated = token(&fixture, Some(soon), 0)?;
    assert!(undated.is_string() && undated == token(&fixture, None, 90)?);
    fixture.send.revision = NonZeroU64::new(2).ok_or("revision")?;
    assert_ne!(undated, token(&fixture, None, 0)?);
    assert_eq!(dated, token(&fixture, Some(soon), 0)?);
    Ok(())
}
