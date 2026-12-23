//! Hosts without a network: each one answers in this process over the same
//! sealed connection as this machine itself.

use std::error::Error;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use harw_cloud_files::HostPeer;
use harw_protocol::cloud_files_v2::{ChangeOp, Expected, HostReply, HostRequest};
use harw_protocol::operator_command::Receipt;
use harw_sealed_files::store::CommandRecord;
use harw_sealed_files::transfer::{DownloadFile, FailReason, LocalRule, NewDownload, TransferView};

use super::own_machine::{Answer, answered_host, sender_scope};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(30);

/// `HostFail` is no error type.
fn plain<T>(result: Result<T, HostFail>) -> TestResult<T> {
    result.map_err(|fail| format!("{fail:?}").into())
}

/// The refusal of a call that must not succeed.
fn refused<T>(result: Result<T, HostFail>) -> TestResult<HostFail> {
    match result {
        Ok(_) => Err("the call must fail".into()),
        Err(fail) => Ok(fail),
    }
}

fn text_of(fail: &HostFail) -> &str {
    match fail {
        HostFail::Notice(text) => text,
        _ => "",
    }
}

/// What a host does and what it was asked.
struct Server {
    writable: AtomicBool,
    /// Whether the enrolment, or the right of the sender, still counts.
    current: Arc<AtomicBool>,
    /// The answer to each change. `None` accepts it.
    change: Mutex<Option<HostRefusal>>,
    /// The answer to a download. `None` breaks the connection.
    download: Mutex<Option<HostRefusal>>,
    asked: Mutex<Vec<&'static str>>,
}

impl Server {
    fn new(writable: bool) -> Arc<Self> {
        Arc::new(Self {
            writable: AtomicBool::new(writable),
            current: Arc::new(AtomicBool::new(true)),
            change: Mutex::default(),
            download: Mutex::default(),
            asked: Mutex::default(),
        })
    }

    fn times(&self, name: &str) -> usize {
        lock(&self.asked)
            .iter()
            .filter(|asked| **asked == name)
            .count()
    }

    fn answer(&self, request: HostRequest) -> Option<HostReply> {
        let (name, reply) = match request {
            HostRequest::Exports => {
                let export = HostExport {
                    id: "docs".to_owned(),
                    label: "Docs".to_owned(),
                    absolute_path: None,
                    writable: self.writable.load(Ordering::SeqCst),
                    may_allow_writing: true,
                };
                let exports = vec![export];
                ("exports", Some(HostReply::Exports { exports }))
            }
            HostRequest::RunProfiles => {
                let profiles = Vec::new();
                ("profiles", Some(HostReply::RunProfiles { profiles }))
            }
            HostRequest::Change(change) => {
                let result = ChangeResult {
                    change_id: change.change_id,
                    origin: Some(change.origin),
                    revision: Some("r2".to_owned()),
                    digest: None,
                    trash_id: None,
                };
                let refusal = *lock(&self.change);
                let reply = refusal.map_or(HostReply::Changed { result }, HostReply::from);
                ("change", Some(reply))
            }
            HostRequest::BeginDownload { .. } => {
                let refusal = *lock(&self.download);
                ("download", refusal.map(HostReply::from))
            }
            _ => ("other", Some(HostRefusal::Unsupported.into())),
        };
        lock(&self.asked).push(name);
        reply
    }

    fn host(self: &Arc<Self>, node: &str, peer: &HostPeer) -> TestResult<Host> {
        let server = Arc::clone(self);
        let answer: Answer = Arc::new(move |request| server.answer(request));
        let current = Arc::clone(&self.current);
        let check: Check = Arc::new(move || current.load(Ordering::SeqCst));
        let end = FileEnd {
            node: NodeId::try_from_str(node)?,
            fingerprint: [9; 32],
        };
        Ok(answered_host(
            end,
            format!("My {node}"),
            peer,
            check,
            answer,
        ))
    }

    /// An enrolled host: its key is the node id and a failed check means that
    /// the pin or alias has changed.
    fn enrolled(self: &Arc<Self>, node: &str) -> TestResult<Arc<Host>> {
        let mut host = self.host(node, &peer("server")?)?;
        host.key = host.id.clone();
        host.denied = HostError::IdentityChanged;
        host.writing.device = None;
        Ok(Arc::new(host))
    }

    /// This machine itself for the device `device`.
    fn own(self: &Arc<Self>, device: &str) -> TestResult<Arc<Host>> {
        let mut host = self.host("own-node", &peer(device)?)?;
        host.writing.state_dir = Some("/srv/my files/cloud-files-v1".to_owned());
        host.writing.owner_root = true;
        host.commands = false;
        Ok(Arc::new(host))
    }
}

fn peer(device: &str) -> TestResult<HostPeer> {
    Ok(HostPeer {
        tenant: "home".to_owned(),
        device: device.to_owned(),
        end: FileEnd {
            node: NodeId::try_from_str(device)?,
            fingerprint: [7; 32],
        },
    })
}

struct Listed(Vec<Arc<Host>>);

impl Directory for Listed {
    fn load<'a>(
        &'a self,
        _keys: &'a Arc<SealedFilesHome>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Arc<Host>>, HostFail>> + Send + 'a>> {
        let hosts = self.0.clone();
        Box::pin(async move { Ok(hosts) })
    }

    fn current(&self) -> bool {
        true
    }
}

fn hub(dir: &Path, hosts: Vec<Arc<Host>>) -> Arc<Hub> {
    Arc::new(Hub::new(dir.join(DIRECTORY), Arc::new(Listed(hosts))))
}

fn for_device(hub: &Arc<Hub>, own: Arc<Host>, device: &str) -> TestResult<Files> {
    Ok(Files {
        hub: Arc::clone(hub),
        scope: sender_scope(&peer(device)?),
        own: Some(own),
        attached: None,
    })
}

fn new_file() -> Change {
    Change {
        change_id: "c1".to_owned(),
        origin: FileOrigin {
            export: "docs".to_owned(),
            path: "notes/a.txt".to_owned(),
        },
        expected: Expected::Absent,
        op: ChangeOp::CreateFile {
            text: "one".to_owned(),
        },
    }
}

fn command(number: u8) -> CommandRecord {
    CommandRecord {
        host: "gone".to_owned(),
        receipt: Receipt {
            request_id: format!("{number:032x}"),
            digest: [1; 32],
        },
        profile: "tools".to_owned(),
        folder: "work".to_owned(),
        started_ms: 1,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn all_enrolled_hosts_are_listed_and_this_machine_only_for_a_sender() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (one, two, own) = (Server::new(true), Server::new(false), Server::new(true));
    let hosts = vec![one.enrolled("node-1")?, two.enrolled("node-2")?];
    let hub = hub(dir.path(), hosts);

    let entries = plain(Files::local(Arc::clone(&hub)).entries().await)?;
    let ids: Vec<_> = entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, ["node-1", "node-2"]);
    assert_eq!(entries[0].name, "My node-1");
    assert_eq!(entries[0].online, Some(true));
    let writable = |entry: &HostEntry| Some(entry.exports.as_ref()?.first()?.writable);
    assert_eq!(writable(&entries[0]), Some(true));
    assert_eq!(writable(&entries[1]), Some(false));

    let files = for_device(&hub, own.own("phone")?, "phone")?;
    let entries = plain(files.entries().await)?;
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].id, "own-node");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_host_the_way_to_add_one_is_named() -> TestResult {
    let dir = tempfile::tempdir()?;
    let files = Files::local(hub(dir.path(), Vec::new()));
    let fail = refused(files.entries().await)?;
    assert_eq!(text_of(&fail), NO_HOST);
    let fail = refused(files.change("node-1", &new_file()).await)?;
    assert_eq!(text_of(&fail), HOST_GONE);
    // Without a pinned host the tools are not mounted at all.
    assert!(contributor(dir.path()).is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_an_answer_has_unknown_values() -> TestResult {
    let dir = tempfile::tempdir()?;
    let server = Server::new(true);
    server.current.store(false, Ordering::SeqCst);
    let files = Files::local(hub(dir.path(), vec![server.enrolled("node-1")?]));
    let entries = plain(files.entries().await)?;
    assert!(entries[0].online.is_none());
    assert!(entries[0].exports.is_none());
    assert!(entries[0].profiles.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_names_the_exact_command_and_changes_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, remote) = (Server::new(false), Server::new(false));
    let hub = hub(dir.path(), vec![remote.enrolled("node-1")?]);
    let files = for_device(&hub, server.own("phone")?, "phone")?;
    let command = format!(
        "harw-cloud-files --state-dir '/srv/my files/cloud-files-v1' --source own-node \
         --owner-root allow-write --export docs --tenant home --recipient phone={}",
        "07".repeat(32)
    );

    // The host refuses it.
    *lock(&server.change) = Some(HostRefusal::NotWritable);
    let fail = refused(files.change("own-node", &new_file()).await)?;
    let text = text_of(&fail);
    assert!(text.starts_with("This export is read-only for this device. Nothing was changed."));
    assert!(text.contains(&command), "{text}");
    assert!(text.contains("`--confirm`"));
    assert_eq!(server.times("change"), 1);

    // It is known already, so nothing is sent.
    plain(files.entries().await)?;
    let fail = refused(files.change("own-node", &new_file()).await)?;
    assert!(text_of(&fail).contains(&command));
    assert_eq!(server.times("change"), 1);

    // How another host calls this computer is not known here.
    let fail = refused(files.change("node-1", &new_file()).await)?;
    let text = text_of(&fail);
    assert!(text.contains("--source node-1 allow-write --export docs"));
    assert!(text.contains(&format!("--recipient <DEVICE>={}", "07".repeat(32))));
    assert!(text.contains("<DIR>/cloud-files-v1"));
    assert_eq!(remote.times("change"), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_with_the_right_of_the_sender_is_made_once() -> TestResult {
    let dir = tempfile::tempdir()?;
    let server = Server::new(true);
    let files = for_device(&hub(dir.path(), Vec::new()), server.own("phone")?, "phone")?;
    let result = plain(files.change("own-node", &new_file()).await)?;
    assert_eq!(result.change_id, "c1");
    assert_eq!(server.times("change"), 1);

    // The file is another one than the person saw.
    *lock(&server.change) = Some(HostRefusal::Changed);
    let fail = refused(files.change("own-node", &new_file()).await)?;
    assert!(fail == HostFail::from(HostError::Refused(HostRefusal::Changed)));
    assert_eq!(server.times("change"), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_withdrawal_or_a_changed_pin_nothing_is_sent() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, remote) = (Server::new(true), Server::new(true));
    let hub = hub(dir.path(), vec![remote.enrolled("node-1")?]);
    let files = for_device(&hub, server.own("phone")?, "phone")?;
    plain(files.entries().await)?;

    server.current.store(false, Ordering::SeqCst);
    let fail = refused(files.change("own-node", &new_file()).await)?;
    assert!(fail == HostFail::from(HostError::Revoked));
    remote.current.store(false, Ordering::SeqCst);
    let fail = refused(files.change("node-1", &new_file()).await)?;
    assert!(fail == HostFail::from(HostError::IdentityChanged));
    assert_eq!(server.times("change") + remote.times("change"), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_was_opened_before_ends_with_the_right_of_the_sender() -> TestResult {
    let server = Server::new(true);
    let host = server.own("phone")?;
    let client = plain(host.client().await)?;
    client.open().await?;
    server.current.store(false, Ordering::SeqCst);
    let refusal = client.change(&new_file()).await.err();
    assert_eq!(refusal, Some(HostError::Refused(HostRefusal::Revoked)));
    assert_eq!(server.times("change"), 0);
    Ok(())
}

#[test]
fn a_second_process_only_reads_until_the_first_one_ends() -> TestResult {
    let dir = tempfile::tempdir()?;
    let first = plain(Disk::open(dir.path(), Arc::default()))?;
    let second = plain(Disk::open(dir.path(), Arc::default()))?;
    assert!(first.work().store.is_writer());
    assert!(!second.work().store.is_writer());
    let fail = refused(second.reopen())?;
    assert_eq!(text_of(&fail), OTHER_PROCESS);
    drop(first);
    let work = plain(second.reopen())?;
    assert!(work.store.is_writer());
    assert!(Arc::ptr_eq(&work.engine, &second.work().engine));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_keeps_the_id_and_jobs_belong_to_who_started_them() -> TestResult {
    let dir = tempfile::tempdir()?;
    let hub = hub(dir.path(), Vec::new());
    let (disk, work) = plain(hub.writer().await)?;
    let files = Files::local(Arc::clone(&hub));

    let lost = async { Err(HostError::Unanswered) };
    let id = plain(jobs::launch(&disk, &work, LOCAL_SCOPE, command(1), lost).await)?;
    assert_eq!(id, command(1).receipt.request_id);
    // The same receipt can never be sent a second time.
    let sent = AtomicBool::new(false);
    let again = async {
        sent.store(true, Ordering::SeqCst);
        Err(HostError::Unanswered)
    };
    let fail = refused(jobs::launch(&disk, &work, LOCAL_SCOPE, command(1), again).await)?;
    assert_eq!(text_of(&fail), STORE_LOST);
    assert!(!sent.load(Ordering::SeqCst));
    // The command may have run, so it does not vanish with its host.
    let fail = refused(files.jobs(Some(&id), 0, 0).await)?;
    assert_eq!(text_of(&fail), HOST_GONE);
    let fail = refused(files.jobs(None, 0, 0).await)?;
    assert!(text_of(&fail).contains(&id));

    // Certainly not started.
    let busy = async { Err(HostError::Busy) };
    let fail = refused(jobs::launch(&disk, &work, LOCAL_SCOPE, command(2), busy).await)?;
    assert!(fail == HostFail::from(HostError::Busy));
    assert_eq!(work.store.commands()?.len(), 1);

    let phone = for_device(&hub, Server::new(true).own("phone")?, "phone")?;
    let fail = refused(phone.jobs(Some(&id), 0, 0).await)?;
    assert!(fail == HostFail::UnknownJob);
    assert!(plain(phone.jobs(None, 0, 0).await)?.is_empty());
    Ok(())
}

fn download(host: &str, root: &Path, name: &str) -> TestResult<NewDownload> {
    Ok(NewDownload {
        host: host.to_owned(),
        name: name.to_owned(),
        folders: Vec::new(),
        files: vec![DownloadFile {
            origin: new_file().origin,
            revision: "r1".to_owned(),
            size: Some(3),
            place: workspace::place_text(root, Path::new(name))?,
            rule: LocalRule::NewOnly,
        }],
    })
}

async fn transfer(engine: &Arc<TransferEngine>, id: &str) -> TestResult<TransferView> {
    jobs::transfers(engine)
        .await
        .and_then(|views| views.into_iter().find(|view| view.id == id))
        .ok_or_else(|| "the transfer is not known".into())
}

async fn failed(engine: &Arc<TransferEngine>, id: &str) -> TestResult<FailReason> {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let TransferState::Failed(reason) = transfer(engine, id).await?.state {
            return Ok(reason);
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err("the transfer did not go on".into())
}

/// A program of its own: its tasks end with it.
fn process<T>(run: impl Future<Output = TestResult<T>>) -> TestResult<T> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(run)
}

#[test]
fn unfinished_transfers_go_on_after_a_restart_but_not_with_a_forgotten_sender() -> TestResult {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace)?;
    let before = Server::new(true);
    let own = before.own("phone")?;
    let (remote, local) = process(async {
        let hub = hub(dir.path(), vec![before.enrolled("node-1")?]);
        let (_, work) = plain(hub.writer().await)?;
        plain(hub.connect(&own).await)?;
        let new = download("node-1", &workspace, "a.txt")?;
        let remote = work.engine.enqueue_download(new).await?;
        let new = download(&own.key, &workspace, "b.txt")?;
        let local = work.engine.enqueue_download(new).await?;
        hub.run_transfers();
        let deadline = Instant::now() + WAIT;
        while before.times("download") < 2 && Instant::now() < deadline {
            sleep(Duration::from_millis(50)).await;
        }
        Ok((remote, local))
    })?;
    assert!(before.times("download") >= 2);

    let after = Server::new(true);
    *lock(&after.download) = Some(HostRefusal::NotShared);
    process(async {
        let hub = hub(dir.path(), vec![after.enrolled("node-1")?]);
        hub.resume();
        let engine = plain(hub.disk().await)?.work().engine;
        assert_eq!(failed(&engine, &remote).await?, FailReason::NotShared);
        assert_eq!(failed(&engine, &local).await?, FailReason::HostGone);
        Ok(())
    })?;
    assert!(after.times("download") >= 1);
    assert_eq!(fs::read_dir(&workspace)?.count(), 0);
    Ok(())
}

#[test]
fn values_of_a_command_are_single_words() {
    assert_eq!(quoted("/srv/files-1"), "/srv/files-1");
    assert_eq!(quoted("a b"), "'a b'");
    assert_eq!(quoted("it's $(x)"), r"'it'\''s $(x)'");
    assert_eq!(quoted(""), "''");
}
