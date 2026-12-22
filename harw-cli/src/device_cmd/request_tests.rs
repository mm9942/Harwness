//! The device commands against real policy files. A held worker lock stands for
//! the running gateway.

use std::{
    cell::RefCell,
    collections::VecDeque,
    fs,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use harw_config::UiLanguage;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_protocol::device_access::{
    DecidedBy, Decision, Enrollment, Kind, Reply, Row, State, Term,
};
use harw_tui::terminal_choice::TerminalChoice;
use harw_types::{NodeId, PermissionTier};

use super::{
    add::{self, OWNER_WORD},
    code::tests::{PHONE, node_of},
    gate::{Gate, Screen},
    menu, requests,
    words::{DAY, Words},
};
use crate::{
    cli::GlobalArgs,
    device_access::{LocalOwner, WorkerLock, take_worker_lock},
    session_listener::PEERS_FILE,
    session_serve::private_dir,
    session_serve_remote::remote_state_dir,
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GATEWAY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [9; ML_DSA_65_PUBLIC_KEY_LEN];
const BOSS: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [1; ML_DSA_65_PUBLIC_KEY_LEN];
const SAME: &str = "Both are the same";
const OWNER: &str = "Owner";
const WEEK: Term = Term::Seconds(7 * DAY);

/// Chooses each option by the start of its text. Every question is kept.
#[derive(Default)]
struct Script {
    answers: RefCell<VecDeque<&'static str>>,
    lines: RefCell<VecDeque<&'static str>>,
    asked: RefCell<Vec<TerminalChoice>>,
    said: RefCell<Vec<String>>,
}

impl Script {
    fn new(answers: &[&'static str], lines: &[&'static str]) -> Self {
        Self {
            answers: RefCell::new(answers.iter().copied().collect()),
            lines: RefCell::new(lines.iter().copied().collect()),
            ..Self::default()
        }
    }

    fn done(&self) -> bool {
        self.answers.borrow().is_empty() && self.lines.borrow().is_empty()
    }
}

impl Screen for Script {
    fn say(&self, text: &str) {
        self.said.borrow_mut().push(text.to_owned());
    }

    fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String> {
        self.asked.borrow_mut().push(choice.clone());
        let Some(answer) = self.answers.borrow_mut().pop_front() else {
            return Ok(None);
        };
        choice
            .options
            .iter()
            .position(|option| option.starts_with(answer))
            .map(Some)
            .ok_or_else(|| format!("no option {answer} in {:?}", choice.options))
    }

    fn line(&self, _prompt: &str) -> Result<Option<String>, String> {
        Ok(self.lines.borrow_mut().pop_front().map(str::to_owned))
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    remote: PathBuf,
}

fn write(path: &Path, text: &str) -> Test {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

fn phone() -> Test<Enrollment> {
    Ok(Enrollment {
        label: "Phone".into(),
        node: NodeId::try_from_str(node_of(&PHONE))?,
        public_key_hex: data_encoding::HEXLOWER.encode(&PHONE),
    })
}

impl Fixture {
    /// A configured server that has never run.
    fn bare() -> Test<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?.join("home");
        private_dir(&home)?;
        write(
            &home.join("config.toml"),
            "[session_listener]\nnode_id = \"gateway\"\n[admin]\ntenant = \"tenant\"\n",
        )?;
        let remote = remote_state_dir(&home)?;
        Ok(Self {
            _temp: temp,
            home,
            remote,
        })
    }

    /// One owner device.
    fn new() -> Test<Self> {
        let f = Self::bare()?;
        private_dir(&f.remote)?;
        write(
            &f.remote.join(PEERS_FILE),
            &format!("boss-node|{}\n", data_encoding::HEXLOWER.encode(&BOSS)),
        )?;
        write(
            DeviceRegistry::new(&f.remote).path(),
            "boss-node|boss|tenant|owner|active|Boss|approve\n",
        )?;
        Ok(f)
    }

    fn gateway(&self) -> Test<WorkerLock> {
        Ok(take_worker_lock(&self.remote)?.ok_or("worker lock")?)
    }

    fn with<T>(&self, script: &Script, call: impl FnOnce(&Gate<'_>) -> T) -> T {
        let key = || node_key_fingerprint(&GATEWAY);
        let words = Words(UiLanguage::English);
        call(&Gate::new(&self.home, &self.remote, words, script, &key).impatient())
    }

    fn add(&self, script: &Script) -> Test<Result<String, String>> {
        let phone = phone()?;
        Ok(self.with(script, |gate| add::add(gate, &phone)))
    }

    fn device(&self) -> Test<Option<DeviceRecord>> {
        let node = node_of(&PHONE);
        let scan = DeviceRegistry::new(&self.remote).scan()?;
        Ok(scan
            .records
            .into_iter()
            .find(|record| record.node_id.as_str() == node))
    }

    fn joins(&self) -> Test<Vec<Row>> {
        let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
        let Reply::Page(page) = owner.page(None, 20)? else {
            return Err("page".into());
        };
        Ok(page
            .rows
            .into_iter()
            .filter(|row| row.kind == Kind::Join)
            .collect())
    }

    /// The only join request with its state and decision.
    fn join(&self) -> Test<(State, Option<Decision>)> {
        match <[Row; 1]>::try_from(self.joins()?) {
            Ok([row]) => Ok((row.state, row.decision)),
            Err(rows) => Err(format!("{} join requests", rows.len()).into()),
        }
    }

    /// An open request of the phone, while a gateway runs.
    fn proposed(&self) -> Test<String> {
        let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
        let Reply::Row { row, .. } = owner.propose(phone()?)? else {
            return Err("proposed request".into());
        };
        Ok(row.id.as_str().to_owned())
    }
}

#[test]
fn the_first_owner_device_is_added_while_no_gateway_runs() -> Test {
    let f = Fixture::bare()?;
    let script = Script::new(&[SAME, OWNER], &[OWNER_WORD]);
    let done = f.add(&script)??;
    assert_eq!(done, "Phone is now an owner device.");
    assert!(script.done());
    assert!(
        script
            .said
            .borrow()
            .iter()
            .any(|text| text.contains("first owner device"))
    );
    let device = f.device()?.ok_or("device")?;
    assert_eq!(
        (device.tier, device.approve_optin, device.revoked),
        (PermissionTier::Owner, true, false)
    );
    // Permanent until revoked.
    assert_eq!(
        DeviceRegistry::new(&f.remote).role_end(&device.device)?,
        None
    );
    assert_eq!(f.join()?.0, State::Applied);
    Ok(())
}

#[test]
fn a_running_gateway_applies_the_first_step_and_a_second_run_finishes() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    let stopped = f
        .add(&Script::new(&[SAME, OWNER], &[OWNER_WORD]))?
        .err()
        .ok_or("the gateway has not applied it")?;
    assert!(stopped.contains("harw device requests"), "{stopped}");
    assert!(f.device()?.is_none());
    let (state, decision) = f.join()?;
    assert_eq!(state, State::Applying);
    assert!(decision.is_some());

    drop(gateway);
    let done = f.add(&Script::new(&[SAME, OWNER], &[OWNER_WORD]))??;
    assert_eq!(done, "Phone is now an owner device.");
    // The recorded decision was continued, not made again.
    assert_eq!(f.join()?, (State::Applied, decision));
    assert_eq!(f.device()?.ok_or("device")?.tier, PermissionTier::Owner);
    Ok(())
}

#[test]
fn a_stop_between_both_owner_steps_names_the_open_command() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    assert!(f.add(&Script::new(&[SAME, OWNER], &[OWNER_WORD]))?.is_err());
    let row = f.joins()?.pop().ok_or("join")?;
    drop(gateway);
    f.with(&Script::default(), |gate| gate.settle(row));
    let before = f.join()?;
    assert_eq!(before.0, State::Applied);

    let text = f.add(&Script::new(&[SAME, OWNER], &[]))??;
    let command = format!("harw device set-tier {} owner --yes-owner", node_of(&PHONE));
    assert!(text.contains(&command), "{text}");
    assert_eq!(
        f.device()?.ok_or("device")?.tier,
        PermissionTier::Maintainer
    );
    assert_eq!(f.join()?, before);
    Ok(())
}

#[test]
fn only_the_exact_word_starts_an_owner_device() -> Test {
    for word in ["", "yes", "YES-OWNER", " yes-owner", "yes-owner "] {
        let f = Fixture::bare()?;
        let script = Script::new(&[SAME, OWNER], &[word]);
        assert_eq!(
            f.add(&script)?,
            Err("Cancelled. Nothing was changed.".into())
        );
        assert!(!f.remote.exists(), "{word}");
    }
    // Codes that differ stop before every other question.
    let f = Fixture::bare()?;
    let script = Script::new(&["They differ"], &[]);
    assert!(f.add(&script)?.is_err());
    assert_eq!(script.asked.borrow().len(), 1);
    assert!(!f.remote.exists());
    Ok(())
}

#[test]
fn a_device_gets_its_role_only_after_the_second_question() -> Test {
    let f = Fixture::new()?;
    let answers = [SAME, "Operator", "7 days", "Back"];
    let left = f.add(&Script::new(&answers, &[]))?;
    assert!(left.is_err_and(|text| text.contains("nothing has been decided yet")));
    assert_eq!(f.join()?, (State::Open, None));
    assert!(f.device()?.is_none());

    let answers = [SAME, "Operator", "7 days", "Approve now: 7 days"];
    let script = Script::new(&answers, &[]);
    f.add(&script)??;
    let device = f.device()?.ok_or("device")?;
    assert_eq!(
        (device.tier, device.approve_optin),
        (PermissionTier::Operator, false)
    );
    assert!(
        DeviceRegistry::new(&f.remote)
            .role_end(&device.device)?
            .is_some()
    );
    // The harmless answer always comes first.
    let first: Vec<_> = script
        .asked
        .borrow()
        .iter()
        .filter_map(|asked| asked.options.first().cloned())
        .collect();
    assert_eq!(
        first,
        [
            "They differ, stop here",
            "Observer (reads only)",
            "30 days",
            "Back"
        ]
    );
    Ok(())
}

#[test]
fn an_expired_request_does_not_block_a_new_start_without_a_gateway() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    f.proposed()?;
    drop(gateway);
    // Nobody closed it, because no gateway ran since.
    let path = f.remote.join("device-access-v1.json");
    let mut book: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    book["open"][0]["row"]["created_unix"] = serde_json::json!(1);
    book["open"][0]["row"]["closes_unix"] = serde_json::json!(2);
    write(&path, &book.to_string())?;

    let done = f.add(&Script::new(&[SAME, OWNER], &[OWNER_WORD]))??;
    assert_eq!(done, "Phone is now an owner device.");
    let states: Vec<_> = f.joins()?.into_iter().map(|row| row.state).collect();
    assert_eq!(states.len(), 2);
    assert!(states.contains(&State::Applied) && states.contains(&State::Lapsed));
    Ok(())
}

#[test]
fn a_revoked_device_is_not_added_again() -> Test {
    let f = Fixture::new()?;
    f.add(&Script::new(
        &[SAME, "Observer", "1 day", "Approve now"],
        &[],
    ))??;
    let device = f.device()?.ok_or("device")?.device;
    super::revoke(&f.remote, device.as_str())?;
    let again = f.add(&Script::new(&[SAME, OWNER], &[OWNER_WORD]))?;
    assert!(again.is_err());
    assert!(f.device()?.ok_or("device")?.revoked);
    Ok(())
}

#[test]
fn a_script_approves_only_what_its_preview_showed() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let id = f.proposed()?;
    let approve = |term, confirm: Option<&str>| {
        f.with(&Script::default(), |gate| {
            requests::approve_one(gate, &id, term, confirm)
        })
    };
    assert!(approve(None, None).is_err());
    let preview = approve(Some(WEEK), None)?;
    let digest = preview.confirm.clone().ok_or("digest")?;
    assert_eq!(preview.json()["changed"], serde_json::json!(false));
    assert_eq!(f.join()?, (State::Open, None));

    // Another digest or another duration decides nothing.
    for (term, confirm) in [
        (WEEK, "00"),
        (Term::Seconds(8 * DAY), digest.as_str()),
        (Term::UntilRevoked, digest.as_str()),
    ] {
        let stale = approve(Some(term), Some(confirm)).err().ok_or("stale")?;
        assert!(stale.contains("changed since the preview"), "{stale}");
        assert_eq!(f.join()?, (State::Open, None));
    }

    let done = approve(Some(WEEK), Some(&digest))?;
    assert_eq!(done.row.state, State::Applying);
    let decided = f.join()?;
    assert!(decided.1.is_some());
    assert!(approve(Some(WEEK), Some(&digest)).is_err());
    assert_eq!(f.join()?, decided);
    Ok(())
}

#[test]
fn a_refusal_needs_no_confirmation_and_gives_nothing() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let id = f.proposed()?;
    let refuse = |id: &str| f.with(&Script::default(), |gate| requests::refuse_one(gate, id));
    assert_eq!(refuse(&id)?.row.state, State::Refused);
    assert_eq!(f.join()?.0, State::Refused);
    assert!(f.device()?.is_none());
    for unknown in ["x", "00000000000000000000000000000000"] {
        let error = refuse(unknown).err().ok_or("unknown request")?;
        assert_eq!(error, "There is no request with this ID.");
    }
    Ok(())
}

#[test]
fn the_list_decides_only_at_its_second_question() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    f.proposed()?;
    let answers = [
        "New device: Phone",
        "Approve: 30 days",
        "Back",
        "Later",
        "Back",
    ];
    let script = Script::new(&answers, &[]);
    f.with(&script, menu::run)?;
    assert!(script.done());
    assert_eq!(f.join()?, (State::Open, None));

    let answers = [
        "New device: Phone",
        "Change role",
        "[ ] Operator",
        "Continue",
        "Refuse",
        "Refuse now",
        "Back",
    ];
    let script = Script::new(&answers, &[]);
    f.with(&script, menu::run)?;
    assert!(script.done());
    assert_eq!(f.join()?.0, State::Refused);
    Ok(())
}

#[test]
fn without_a_terminal_nothing_is_read_or_written() -> Test {
    let f = Fixture::bare()?;
    let global = GlobalArgs {
        home: Some(f.home.clone()),
        json: true,
        ..GlobalArgs::default()
    };
    let missing = f.home.join("no such file");
    let error = add::run(&global, &f.home, &f.remote, Some(&missing))
        .err()
        .ok_or("no terminal")?;
    assert!(error.contains("needs a terminal"), "{error}");
    let error = requests::approve(&global, &f.home, &f.remote, None, None, None)
        .err()
        .ok_or("no terminal")?;
    assert!(
        error.contains("harw device approve ID --for 30d"),
        "{error}"
    );
    assert!(!f.remote.exists());
    Ok(())
}

#[test]
fn a_server_that_never_ran_has_an_empty_list_and_a_broken_one_an_error() -> Test {
    let f = Fixture::bare()?;
    let list = |f: &Fixture| {
        f.with(&Script::default(), |gate| {
            gate.list().map(|listing| requests::list_json(&listing))
        })
    };
    let empty = list(&f).map_err(|trouble| format!("{trouble:?}"))?;
    assert_eq!(
        empty,
        serde_json::json!({ "revision": 0, "defaults": [], "requests": [] })
    );
    assert!(!f.remote.exists());

    let f = Fixture::new()?;
    write(&f.remote.join("device-access-v1.json"), "{")?;
    assert!(list(&f).is_err());
    Ok(())
}

#[test]
fn a_file_gives_the_same_device_and_has_a_limit() -> Test {
    let f = Fixture::bare()?;
    let words = Words(UiLanguage::English);
    let phone = phone()?;
    let path = f.home.join("phone.json");
    let export = serde_json::json!({
        "version": 1, "label": phone.label, "node_id": phone.node.as_str(),
        "public_key_hex": phone.public_key_hex,
    });
    write(&path, &export.to_string())?;
    assert_eq!(add::from_file(words, &path)?, phone);
    write(&path, &" ".repeat(64 * 1024 + 1))?;
    for unreadable in [path.as_path(), f.home.as_path(), Path::new("/nonexistent")] {
        let error = add::from_file(words, unreadable)
            .err()
            .ok_or("unreadable")?;
        assert!(error.contains("could not be read"), "{error}");
    }
    Ok(())
}
