//! The complete backup and restore commands of one assistant, through the real
//! parser and without Tor or a model.

use clap::Parser as _;
use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob};
use harw_session_host::{
    approvals::MemoryApprovals,
    replay::MemoryTranscripts,
    uia_catalog::{PersonalUiaLifecycle, PersonalUiaState},
};
use harw_session_store::JobStore;
use harw_types::{WorkId, WorkspaceId};

use super::*;
use crate::{
    personal_uia_grant::Target,
    personal_uia_lifecycle::retirement::unfinished_jobs,
    personal_uia_memory::custody::RecoveryKey,
    personal_uia_provision::{INVALID_CONFIRMATION, provision_fixture},
    session_serve_remote::personal_uia::mount_services,
};

const FIRST: &[u8] = b"first\n";
const LATER: &[u8] = b"first\nlater\n";
const RETIRED: &str = "--previous-coordinator-retired";
const FOREIGN: &str = "anderen Eigentümer oder Coordinator";
const UNFINISHED: &str = "Eine Wiederherstellung ist nicht abgeschlossen";

/// Every file with its bytes and every directory. Sockets are left out.
type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn tree(root: &Path) -> TestResult<Tree> {
    let mut found = Tree::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                found.insert(path.clone(), None);
                open.push(path);
            } else if kind.is_file() {
                let bytes = fs::read(&path)?;
                found.insert(path, Some(bytes));
            }
        }
    }
    Ok(found)
}

/// The command builds a runtime of its own, so it never runs on a worker.
async fn lifecycle(home: &Path, args: &[&str]) -> TestResult<Value> {
    let argv: Vec<String> = [
        "harw",
        "--home",
        home.to_str().ok_or("test home path is not UTF-8")?,
        "uia",
        "lifecycle",
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(str::to_owned)
    .collect();
    tokio::task::spawn_blocking(move || -> TestResult<Value> {
        let cli = crate::cli::Cli::try_parse_from(argv)?;
        let Some(crate::cli::Command::Uia {
            action: crate::cli::UiaAction::Lifecycle(args),
        }) = cli.command
        else {
            return Err("test command did not resolve to a lifecycle change".into());
        };
        Ok(crate::personal_uia_lifecycle::run_json(&cli.global, args)?)
    })
    .await?
}

fn refused(result: TestResult<Value>, text: &str) -> TestResult {
    let Err(error) = result else {
        return Err("the command was not refused".into());
    };
    assert!(error.to_string().contains(text), "{error}");
    Ok(())
}

fn number(value: &Value) -> TestResult<u64> {
    Ok(value.as_u64().ok_or("missing number")?)
}

fn ready_job(id: &WorkId) -> TestResult<StoredJob> {
    let now = Timestamp::now();
    let mut job = Job::new(
        id.clone(),
        JobKind::Dream,
        Budget {
            max_tokens: None,
            max_wall: None,
            max_tool_calls: None,
        },
        RetryPolicy::try_new(
            1,
            SignedDuration::from_secs(1),
            2.0,
            SignedDuration::from_secs(5),
        )?,
        now,
    );
    job.mark_ready(now)?;
    Ok(StoredJob {
        job,
        scope: JobScope::new(
            TenantId::try_from_str("tenant")?,
            WorkspaceId::from_str("fixture"),
            ApprovalActor::Operator { id: "owner".into() },
        ),
        input: json!({}),
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    })
}

/// One paused assistant with a conversation, a device right and waiting work.
struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    remote: PathBuf,
    file: PathBuf,
    transcript: PathBuf,
    gateway: TestNode,
    phone: DeviceId,
    outsider: DeviceId,
    instance: AssistantInstanceKey,
    _socket: AbortModelOnDrop,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        for name in ["home", "keys", "backups"] {
            private_dir(&root.path().join(name))?;
        }
        let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
        if profile != home.join("profiles/default") {
            return Err("backup fixture requires the default profile".into());
        }
        // Nothing connects to this model.
        write_model_profile(&home, &profile, "127.0.0.1:39101".parse()?)?;
        let gateway = wrapped_node("backup-gateway", 40)?;
        let first = wrapped_node("backup-phone", 41)?;
        let second = wrapped_node("backup-outsider", 42)?;
        let phone = DeviceId::try_from_str(first.id.as_str())?;
        let outsider = DeviceId::try_from_str(second.id.as_str())?;
        let remote = profile
            .join(crate::session_serve::STATE_DIR_NAME)
            .join("remote");
        private_dir(&remote)?;
        enroll_devices(
            &remote,
            &TenantId::try_from_str("backup-tenant")?,
            &[
                (&first, phone.clone(), OWNER, 1),
                (&second, outsider.clone(), OTHER_OWNER, 2),
            ],
        )?;
        let socket = persona::owner_socket(&home, &gateway)?;
        let record = provision_fixture(&home, &phone, DEFINITION).await?;
        // Every command reads the epoch of the last gateway start.
        RecordStore::new(&remote.join("host")).next_epoch()?;

        let state = remote.join(STORE);
        let transcript = TranscriptStore::new(&state.join("transcripts"))
            .transcript_path(&record.canonical_session)?;
        fixture_key(&transcript, FIRST)?;
        JobStore::new(&state).admit(&ready_job(&WorkId::try_from_str("waiting")?)?)?;
        RecoveryKey::create(&open_private(&root.path().join("keys"))?, Path::new("key"))?;
        let fixture = Self {
            file: root.path().join("backups/uia.harwbackup"),
            root,
            home,
            remote,
            transcript,
            gateway,
            phone,
            outsider,
            instance: record.instance,
            _socket: socket,
        };
        let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
        fixture
            .target()
            .await?
            .apply_fixture_grant(expiry, &[AssistantCapability::Discover])?;
        lifecycle(&fixture.home, &["receiver", "--create"]).await?;
        fixture.confirmed("pause", &[]).await?;
        assert_eq!(fixture.live_grants().await?, 1);
        assert_eq!(unfinished_jobs(&fixture.instance_dir())?.len(), 1);
        Ok(fixture)
    }

    /// The first assistant of a profile lives in the shared directory.
    fn instance_dir(&self) -> PathBuf {
        self.remote.join(STORE)
    }

    fn catalog(&self) -> TestResult<PersonalUiaCatalog> {
        Ok(PersonalUiaCatalog::open(
            &self.instance_dir().join("catalog"),
        )?)
    }

    fn record(&self) -> TestResult<PersonalUiaRecord> {
        Ok(self
            .catalog()?
            .read(&self.instance)?
            .ok_or("missing catalog record")?)
    }

    async fn target(&self) -> TestResult<Target> {
        let instance = self.instance.instance_id.as_str();
        Ok(Target::open_for_lifecycle(&self.home, &self.phone, Some(instance)).await?)
    }

    async fn live_grants(&self) -> TestResult<usize> {
        let grants = self.target().await?.device_grants()?;
        Ok(grants.iter().filter(|(_, grant)| !grant.revoked).count())
    }

    async fn command_as(
        &self,
        device: &DeviceId,
        action: &str,
        file: &Path,
        extra: &[&str],
    ) -> TestResult<Value> {
        let key = self.root.path().join("keys/key");
        let mut args = vec![
            action,
            "--device",
            device.as_str(),
            "--instance",
            self.instance.instance_id.as_str(),
        ];
        if matches!(action, "backup" | "restore") {
            args.extend([
                "--file",
                file.to_str().ok_or("test file path is not UTF-8")?,
                "--key-file",
                key.to_str().ok_or("test key path is not UTF-8")?,
            ]);
        }
        args.extend_from_slice(extra);
        lifecycle(&self.home, &args).await
    }

    async fn command(&self, action: &str, extra: &[&str]) -> TestResult<Value> {
        self.command_as(&self.phone, action, &self.file, extra)
            .await
    }

    /// Repeat a previewed command with its exact confirmation.
    async fn confirm(&self, action: &str, extra: &[&str], preview: &Value) -> TestResult<Value> {
        assert_eq!(preview["state"], "preview");
        let token = preview["confirmation"]
            .as_str()
            .ok_or("missing lifecycle confirmation")?;
        let applied = self
            .command(action, &[extra, &["--confirm", token]].concat())
            .await?;
        assert_eq!(applied["state"], "applied");
        Ok(applied)
    }

    async fn confirmed(&self, action: &str, extra: &[&str]) -> TestResult<Value> {
        let preview = self.command(action, extra).await?;
        self.confirm(action, extra, &preview).await
    }

    fn tree(&self) -> TestResult<Tree> {
        tree(self.root.path())
    }

    /// Names only the paths, because the keys are among the files.
    fn assert_unchanged(&self, before: &Tree) -> TestResult {
        let after = self.tree()?;
        let changed: Vec<_> = before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .collect();
        assert!(changed.is_empty(), "{changed:?}");
        Ok(())
    }

    /// The assistant is missing here, but the host and its devices stay.
    fn remove_assistant(&self) -> TestResult {
        fs::remove_dir_all(self.instance_dir())?;
        fs::remove_file(self.remote.join(CONFIG_FILE))?;
        Ok(())
    }

    /// Whether a gateway start mounts the assistant.
    fn mounts(&self) -> TestResult<bool> {
        let host = SessionHost::open(
            HostConfig::new(self.remote.join("host")),
            Arc::new(NoopDriver),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?;
        let registry = Arc::new(Registry::open(self.remote.clone())?);
        host.install_user_memberships(registry.clone())?;
        let services = mount_services(
            &host,
            &self.remote,
            &self.home,
            &self.gateway.id,
            &self.gateway.identity.public_key,
            registry,
            None,
        )?;
        Ok(services.is_some())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_and_restore_previews_write_nothing() -> TestResult {
    let f = Fixture::new().await?;
    let wrong = ContentDigest::of(b"another review").to_string();
    let wrong = ["--confirm", wrong.as_str()];

    let before = f.tree()?;
    let preview = f.command("backup", &[]).await?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["rights_included"], false);
    assert_eq!(preview["credentials_included"], false);
    assert!(
        preview["not_included"]
            .as_array()
            .is_some_and(|names| names.contains(&json!("device_grants")))
    );
    assert_eq!(preview["open_work"][0]["work"], "waiting");
    f.assert_unchanged(&before)?;
    refused(f.command("backup", &wrong).await, INVALID_CONFIRMATION)?;
    f.assert_unchanged(&before)?;
    assert!(!f.file.exists());

    let backup = f.confirm("backup", &[], &preview).await?;
    assert!(backup["bundle_digest"].is_string());
    assert!(f.file.is_file());

    let before = f.tree()?;
    let preview = f.command("restore", &[]).await?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["mode"], "replace");
    assert_eq!(preview["bundle_digest"], backup["bundle_digest"]);
    assert_eq!(preview["next_lifecycle"], json!(PersonalUiaState::Paused));
    assert_eq!(preview["rights_restored"], false);
    assert_eq!(preview["new_device_grants_required"], true);
    assert_eq!(preview["gateway_restart_required"], true);
    assert_eq!(preview["open_work"][0]["work"], "waiting");
    assert_eq!(preview["open_work"][0]["outcome"], "outcome_unknown");
    f.assert_unchanged(&before)?;
    refused(f.command("restore", &wrong).await, INVALID_CONFIRMATION)?;
    f.assert_unchanged(&before)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_ends_paused_with_a_higher_revision_and_without_rights_or_work() -> TestResult
{
    let f = Fixture::new().await?;
    let backup = f.confirmed("backup", &[]).await?;
    fs::write(&f.transcript, LATER)?;
    let paused = f.record()?;

    let preview = f.command("restore", &[]).await?;
    let applied = f.confirm("restore", &[], &preview).await?;
    assert_eq!(applied["mode"], "replace");
    assert_eq!(applied["lifecycle"], json!(PersonalUiaState::Paused));
    assert_eq!(applied["revision"], preview["next_revision"]);
    assert!(number(&applied["revision"])? > paused.config_revision.get());
    assert!(number(&applied["minimum_epoch"])? > number(&backup["epoch"])?);
    assert_eq!(applied["work"][0]["work"], "waiting");
    assert_eq!(applied["work"][0]["outcome"], "cancelled");
    assert_eq!(applied["cleanup_pending"], false);

    let instance = f.instance_dir();
    assert_eq!(fs::read(&f.transcript)?, FIRST);
    let previous = applied["previous_data"]
        .as_str()
        .ok_or("missing name of the replaced data")?;
    let replaced = instance
        .join(previous)
        .join(f.transcript.strip_prefix(&instance)?);
    assert_eq!(fs::read(replaced)?, LATER);
    assert!(!instance.join(".restore-v1").exists());

    // The next gateway start has not reached the required epoch yet.
    let target = f.target().await?;
    assert_eq!(target.record().lifecycle.state, PersonalUiaState::Paused);
    assert_eq!(json!(target.record().config_revision), applied["revision"]);
    let grants = target.device_grants()?;
    assert!(!grants.is_empty() && grants.iter().all(|(_, grant)| grant.revoked));
    assert!(unfinished_jobs(&instance)?.is_empty());
    let status = f.command("status", &[]).await?;
    assert_eq!(status["restore_pending"], false);

    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing used confirmation")?;
    let before = f.tree()?;
    assert!(f.command("restore", &["--confirm", token]).await.is_err());
    f.assert_unchanged(&before)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_owner_or_coordinator_cannot_back_up_or_restore() -> TestResult {
    let f = Fixture::new().await?;
    f.confirmed("backup", &[]).await?;

    // On the occupied place the refusal comes before the backup is read.
    let before = f.tree()?;
    let other = f.root.path().join("backups/other.harwbackup");
    for (action, file) in [("backup", &other), ("restore", &f.file)] {
        let result = f.command_as(&f.outsider, action, file, &[]).await;
        assert!(result.is_err(), "{action}");
        f.assert_unchanged(&before)?;
    }

    f.remove_assistant()?;
    let before = f.tree()?;
    let result = f
        .command_as(&f.outsider, "restore", &f.file, &[RETIRED])
        .await;
    refused(result, FOREIGN)?;
    f.assert_unchanged(&before)?;

    // The same owner behind another gateway key is another coordinator.
    let gateway = wrapped_node("backup-other-gateway", 43)?;
    fs::remove_file(f.home.join("fixture-auth.sock"))?;
    let _socket = persona::owner_socket(&f.home, &gateway)?;
    let before = f.tree()?;
    refused(f.command("restore", &[RETIRED]).await, FOREIGN)?;
    f.assert_unchanged(&before)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_needs_the_flag_and_gets_a_new_epoch() -> TestResult {
    let f = Fixture::new().await?;
    let backup = f.confirmed("backup", &[]).await?;
    f.remove_assistant()?;

    let before = f.tree()?;
    refused(f.command("restore", &[]).await, RETIRED)?;
    f.assert_unchanged(&before)?;
    let preview = f.command("restore", &[RETIRED]).await?;
    assert_eq!(preview["mode"], "import");
    f.assert_unchanged(&before)?;

    let applied = f.confirm("restore", &[RETIRED], &preview).await?;
    assert_eq!(applied["mode"], "import");
    assert_eq!(applied["lifecycle"], json!(PersonalUiaState::Paused));
    assert!(number(&applied["revision"])? > number(&backup["revision"])?);
    assert!(number(&applied["minimum_epoch"])? > number(&backup["epoch"])?);
    assert_eq!(applied.get("previous_data"), Some(&Value::Null));
    assert_eq!(fs::read(&f.transcript)?, FIRST);
    assert_eq!(f.live_grants().await?, 0);
    assert!(unfinished_jobs(&f.instance_dir())?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_restore_blocks_changes_and_is_not_mounted() -> TestResult {
    let f = Fixture::new().await?;
    f.confirmed("backup", &[]).await?;
    let paused = f.record()?;
    let receiver = lifecycle(&f.home, &["receiver"]).await?;
    let host = receiver["receiver_id"]
        .as_str()
        .ok_or("missing receiver")?
        .parse::<ContentDigest>()?;
    let epoch = RecordStore::new(&f.remote.join("host")).durable_epoch()?;
    let next = PersonalUiaRecord {
        config_revision: paused.config_revision.checked_add(1).ok_or("revision")?,
        lifecycle: PersonalUiaLifecycle {
            state: PersonalUiaState::Paused,
            host: Some(host),
            minimum_epoch: Some(epoch.checked_add(1).ok_or("epoch")?),
        },
        ..paused.clone()
    };
    let id = ContentDigest::of(b"unfinished");
    let catalog = f.catalog()?;
    catalog.begin_restore(Some(&paused), &next, id)?;
    let status = f.command("status", &[]).await?;
    assert_eq!(status["restore_pending"], true);

    let before = f.tree()?;
    let other = f.root.path().join("backups/other.harwbackup");
    for (action, file) in [
        ("resume", &f.file),
        ("pause-work", &f.file),
        ("retire", &f.file),
        ("backup", &other),
        ("restore", &f.file),
    ] {
        let result = f.command_as(&f.phone, action, file, &[]).await;
        refused(result, UNFINISHED)?;
        f.assert_unchanged(&before)?;
    }
    assert!(!f.mounts()?);

    // Without the fence the same paused assistant is mounted again.
    catalog.abandon_restore(&paused, id)?;
    let status = f.command("status", &[]).await?;
    assert_eq!(status["restore_pending"], false);
    assert!(f.mounts()?);
    Ok(())
}
