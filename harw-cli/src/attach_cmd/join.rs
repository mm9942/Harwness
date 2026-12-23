//! `harw device join`: this computer becomes a client of an existing server.
//!
//! It shows its own code, waits until the owner has added it on the server and
//! takes the server's code in return. The key stays in the AuthHub of this
//! profile. Nothing about the server is written before its whole code is
//! checked and the person has compared the key code.

use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead as _, BufReader, ErrorKind, IsTerminal as _, Read as _, Write as _},
    path::{Path, PathBuf},
};

use harw_config::UiLanguage;
use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_private_regular, open_nofollow, write_atomic,
};
use harw_infra_client::{AuthHubClient, InfraClientError, KeyProfile, KeyRef, PublicKeyBytes};
use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use harw_onion::OnionLocator;
use harw_protocol::device_access::Enrollment;
use harw_session_remote::alias::{AliasStore, HostAlias, MAX_ALIAS_LEN, validate_alias};
use harw_tui::{
    i18n::{tr_args_for, tr_for},
    terminal_choice::{TerminalChoice, ask_in_terminal},
};
use harw_types::{NodeId, PermissionTier};
use serde::{Deserialize, Serialize};

use crate::{
    admin::enroll::{self, NewDevice},
    cli::GlobalArgs,
    device_access::{WorkerLock, enrolled_key, take_worker_lock},
    device_cmd::code::{self, CodeError, MAX_TEXT_LEN, ServerCode},
    session_listener::NODE_IDENTITY_NAMESPACE,
    session_serve_remote::remote_state_dir_for_profile,
};

const RECORD: &str = "client-identity.json";
const RECORD_VERSION: u8 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024;
const KEY_PREFIX: &str = "client-";
const NODE_PREFIX: &str = "phone-";
const TTY: &str = "/dev/tty";

/// Options of `harw device join`.
#[derive(Default)]
pub(crate) struct JoinArgs {
    /// Alias for the server on this computer.
    pub(crate) name: Option<String>,
    /// Name of this computer in the server's list of devices.
    pub(crate) label: Option<String>,
    /// File with the code or the JSON profile of the server.
    pub(crate) file: Option<PathBuf>,
}

/// The command itself. It only asks and never prints JSON.
pub(crate) fn run(g: &GlobalArgs, home: &Path, args: JoinArgs) -> Result<(), String> {
    if g.json {
        return Err(Words::of(home).needs_terminal());
    }
    join(home, args).map(|_| ())
}

/// The alias of the server that this computer can use now, or `None` if the
/// person stopped. Running it again continues where it stopped.
pub(crate) fn join(home: &Path, args: JoinArgs) -> Result<Option<String>, String> {
    let words = Words::of(home);
    // Before anything is written.
    if !can_ask() {
        return Err(words.needs_terminal());
    }
    if let Some(name) = &args.name {
        validate_alias(name).map_err(|_| {
            words.text(
                "device_access.join_bad_name",
                "This name cannot be used. Allowed are 1 to 64 characters: a-z, 0-9, - and _. The first one is a letter or a digit.",
            )
        })?;
    }
    let profile = harw_home::active_profile_name(home);
    let dir = remote_state_dir_for_profile(home, &profile).map_err(|_| words.storage())?;
    let label = code::own_name(args.label.as_deref().unwrap_or("computer"));
    let own = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| words.no_key())?
        .block_on(own_identity(words, home, &profile, &dir, &label))?;

    let screen = Terminal(words);
    show_own_code(words, &screen, &own)?;
    let Some(server) = server_code(words, &screen, args.file.as_deref())? else {
        screen.say(&words.text(
            "device_access.join_resume",
            "Stopped. Run harw device join again to see the same code.",
        ));
        return Ok(None);
    };
    let store = super::alias_store().map_err(|_| words.storage())?;
    Import {
        words,
        ask: &screen,
        home,
        dir: &dir,
        store: &store,
        own: &own,
    }
    .run(&server, args.name.as_deref())
}

// ── The identity of this computer ───────────────────────────────────────

/// Which AuthHub key belongs to this client. The server accepts only a node ID
/// that is derived from the key, but the key needs a name before it exists.
/// So the name is stored first and the node ID as soon as the key is known.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    version: u8,
    key_id: String,
    node_id: Option<String>,
}

/// This computer as the server will know it.
struct Own {
    enrollment: Enrollment,
    key: Vec<u8>,
    tenant: String,
}

/// The node of a joined client and the name of its key, or `None` if this
/// profile never joined a server.
///
/// # Errors
/// An unfinished, damaged or not private record. It never counts as absent.
pub(super) fn identity(home: &Path, profile: &str) -> Result<Option<(NodeId, String)>, String> {
    let words = Words::of(home);
    let dir = remote_state_dir_for_profile(home, profile)?;
    let Some(record) = read_identity(words, &dir)? else {
        return Ok(None);
    };
    let node = record.node_id.ok_or_else(|| {
        words.text(
            "device_access.join_identity_incomplete",
            "This computer has not finished joining a server. Run harw device join again.",
        )
    })?;
    let node = NodeId::try_from_str(node).map_err(|_| words.damaged())?;
    Ok(Some((node, record.key_id)))
}

fn read_identity(words: Words, dir: &Path) -> Result<Option<Identity>, String> {
    let file = match open_nofollow(&dir.join(RECORD), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(words.damaged()),
    };
    ensure_private_regular(&file).map_err(|_| words.damaged())?;
    let bytes = bounded(file, MAX_RECORD_BYTES).map_err(|_| words.damaged())?;
    let record: Identity = serde_json::from_slice(&bytes).map_err(|_| words.damaged())?;
    let named = |text: &str, prefix: &str| {
        text.strip_prefix(prefix).is_some_and(|hex| {
            hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };
    if record.version != RECORD_VERSION
        || !named(&record.key_id, KEY_PREFIX)
        || record
            .node_id
            .as_deref()
            .is_some_and(|node| !named(node, NODE_PREFIX))
    {
        return Err(words.damaged());
    }
    Ok(Some(record))
}

fn write_identity(words: Words, dir: &Path, record: &Identity) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|_| words.storage())?;
    write_atomic(&dir.join(RECORD), &bytes, AtomicWriteOptions::private())
        .map_err(|_| words.storage())
}

/// The one key of this client. An interrupted run continues with the same key.
async fn own_identity(
    words: Words,
    home: &Path,
    profile: &str,
    dir: &Path,
    label: &str,
) -> Result<Own, String> {
    let profile_dir = harw_home::profile_dir(home, profile).map_err(|_| words.storage())?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile_dir])
        .map_err(|_| words.storage())?;
    let no_hub = || {
        words.text(
            "device_access.join_no_hub",
            "This profile has no usable key service. Set auth_socket under [infrastructure] in its config.toml and run harw device join again.",
        )
    };
    let infrastructure = config.infrastructure.as_ref().ok_or_else(no_hub)?;
    let hub = crate::secret_store::authhub_client(infrastructure).map_err(|_| no_hub())?;
    let own = |key: Vec<u8>| -> Result<Own, String> {
        Ok(Own {
            enrollment: own_enrollment(label, &key).ok_or_else(|| words.no_key())?,
            key,
            tenant: config.harness.admin.tenant.clone(),
        })
    };

    // A configured node stays authoritative. It can join only if a server
    // would accept its ID; every other one is the identity of a server.
    if let Some(node) = config.harness.session_listener.node_id.as_deref() {
        let key = hub_key(&hub, node, false)
            .await
            .ok_or_else(|| words.no_key())?;
        let own = own(key)?;
        if own.enrollment.node.as_str() != node {
            return Err(words.text(
                "device_access.join_server_profile",
                "This profile already belongs to a server. Use another profile or another directory with --home.",
            ));
        }
        exclusive(words, dir)?;
        return Ok(own);
    }

    let _worker = exclusive(words, dir)?;
    let mut record = match read_identity(words, dir)? {
        Some(record) => record,
        None => {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(|_| words.storage())?;
            let record = Identity {
                version: RECORD_VERSION,
                key_id: format!("{KEY_PREFIX}{}", data_encoding::HEXLOWER.encode(&random)),
                node_id: None,
            };
            write_identity(words, dir, &record)?;
            record
        }
    };
    // A key that was seen once is never replaced by a new one.
    let key = hub_key(&hub, &record.key_id, record.node_id.is_none())
        .await
        .ok_or_else(|| words.no_key())?;
    let own = own(key)?;
    let node = own.enrollment.node.as_str();
    match record.node_id.as_deref() {
        Some(known) if known == node => {}
        Some(_) => {
            return Err(words.text(
                "device_access.join_identity_changed",
                "The key of this computer is not the one that it used before. Nothing was changed.",
            ));
        }
        None => {
            record.node_id = Some(node.to_owned());
            write_identity(words, dir, &record)?;
        }
    }
    Ok(own)
}

/// Reads a key and creates it at most once. The hub hides a forbidden key as
/// missing, and a creation may have an unknown outcome. Either way only the
/// key itself, read back, counts.
async fn hub_key(hub: &AuthHubClient, key_id: &str, may_create: bool) -> Option<Vec<u8>> {
    let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, key_id).ok()?;
    match hub.public_key(&key).await {
        Ok(found) => return Some(found.into_vec()),
        Err(InfraClientError::NotFound) if may_create => {}
        Err(_) => return None,
    }
    let _ = hub.generate_key(&key, KeyProfile::MlDsa65).await;
    hub.public_key(&key)
        .await
        .ok()
        .map(PublicKeyBytes::into_vec)
}

fn own_enrollment(label: &str, key: &[u8]) -> Option<Enrollment> {
    if key.len() != ML_DSA_65_PUBLIC_KEY_LEN {
        return None;
    }
    let hash = blake3::hash(key).to_hex();
    let enrollment = Enrollment {
        label: label.to_owned(),
        node: NodeId::try_from_str(format!("{NODE_PREFIX}{}", hash.as_str().get(..32)?)).ok()?,
        public_key_hex: data_encoding::HEXLOWER.encode(key),
    };
    // The same check that the server makes.
    enrolled_key(&enrollment).ok()?;
    Some(enrollment)
}

/// The private directory of this profile, while no gateway works in it. Hold
/// the lock during no question.
fn exclusive(words: Words, dir: &Path) -> Result<WorkerLock, String> {
    crate::session_serve::private_dir(dir).map_err(|_| words.storage())?;
    take_worker_lock(dir)
        .map_err(|_| words.storage())?
        .ok_or_else(|| {
            words.text(
                "device_access.join_running",
                "The server of this profile is running. Stop it, or use another profile or another directory with --home.",
            )
        })
}

// ── The two codes ───────────────────────────────────────────────────────

fn show_own_code(words: Words, ask: &dyn Ask, own: &Own) -> Result<(), String> {
    let text = code::encode_enrollment(&own.enrollment).ok_or_else(|| words.no_key())?;
    ask.say(&words.title());
    ask.say(&words.text(
        "device_access.join_show_code",
        "Run harw device add on the server and paste this code there:",
    ));
    ask.say(&text);
    ask.say(&words.with(
        "device_access.join_own_key",
        "Key code of this computer: {value}",
        &[("value", &enroll::fingerprint(&own.key))],
    ));
    Ok(())
}

/// The completely checked code of the server, or `None` if nothing was
/// entered.
fn server_code(
    words: Words,
    ask: &dyn Ask,
    file: Option<&Path>,
) -> Result<Option<ServerCode>, String> {
    if let Some(path) = file {
        return from_file(words, path).map(Some);
    }
    let typed = ask
        .line(&words.text(
            "device_access.join_enter_code",
            "Once the server has added this computer, paste the code of the server here or enter the path of its file. An empty line stops:",
        ))?
        .filter(|line| !line.trim().is_empty());
    let Some(typed) = typed else {
        return Ok(None);
    };
    let server = if typed.starts_with("HARW:") || typed.trim_start().starts_with('{') {
        code::decode_profile_file(typed.as_bytes()).map_err(|error| refused(words, error))?
    } else {
        from_file(words, Path::new(typed.trim()))?
    };
    Ok(Some(server))
}

fn from_file(words: Words, path: &Path) -> Result<ServerCode, String> {
    let read = || -> io::Result<Vec<u8>> {
        // A pipe or a device could block or never end.
        if !std::fs::metadata(path)?.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        bounded(File::open(path)?, MAX_FILE_BYTES)
    };
    let bytes = read().map_err(|_| {
        words.text(
            "device_access.add_file_unreadable",
            "The file could not be read. Nothing was added.",
        )
    })?;
    code::decode_profile_file(&bytes).map_err(|error| refused(words, error))
}

fn bounded(file: File, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).is_ok_and(|length| length <= limit) {
        Ok(bytes)
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

fn refused(words: Words, error: CodeError) -> String {
    match error {
        CodeError::TooLong => words.with(
            "device_access.add_code_too_long",
            "This code is too long. At most {count} characters are allowed.",
            &[("count", &MAX_TEXT_LEN.to_string())],
        ),
        CodeError::Foreign => words.with(
            "device_access.join_code_foreign",
            "This is not the code of a server. Such a code starts with {prefix}",
            &[("prefix", "HARW:PROFILE:")],
        ),
        CodeError::Invalid => words.text(
            "device_access.add_code_invalid",
            "This code is damaged or incomplete. Nothing was added.",
        ),
    }
}

// ── The server ──────────────────────────────────────────────────────────

/// Takes one checked server code into this client profile.
struct Import<'a> {
    words: Words,
    ask: &'a dyn Ask,
    home: &'a Path,
    dir: &'a Path,
    store: &'a AliasStore,
    own: &'a Own,
}

impl Import<'_> {
    fn run(&self, server: &ServerCode, name: Option<&str>) -> Result<Option<String>, String> {
        let words = self.words;
        if server.node == self.own.enrollment.node || server.public_key == self.own.key {
            return Err(words.text(
                "device_access.join_own_code",
                "This code belongs to this computer itself. Nothing was changed.",
            ));
        }
        let device = NewDevice {
            node_id: server.node.as_str(),
            public_key: &server.public_key,
            label: &server.label,
        };
        // Another key for a known server is never a question.
        enroll::preflight_approval(
            self.dir,
            &self.own.tenant,
            device,
            PermissionTier::Observer,
            false,
        )
        .map_err(|_| {
            words.text(
                "device_access.join_pin_conflict",
                "This profile already knows this server in another way or with a different key, or its list of keys is damaged. Nothing was changed.",
            )
        })?;

        let alias = name.map_or_else(|| alias_of(&server.label), str::to_owned);
        let record = HostAlias {
            endpoint: endpoint(server).ok_or_else(|| words.bad_address())?,
            alias,
            expected_node: Some(server.node.as_str().to_owned()),
        };
        super::target_from_record(&record).map_err(|_| words.bad_address())?;
        super::require_unmanaged_alias(self.home, &record.alias).map_err(|_| {
            words.with(
                "device_access.join_alias_managed",
                "The name {name} belongs to a managed connection. Choose another one with --name. Nothing was changed.",
                &[("name", &record.alias)],
            )
        })?;
        let previous = self.store.get(&record.alias).map_err(|_| words.storage())?;

        if server.onion.is_none() && !self.direct()? {
            self.ask.say(&words.cancelled());
            return Ok(None);
        }
        if previous
            .as_ref()
            .is_some_and(|previous| *previous != record)
            && !self.replace(&record.alias)?
        {
            self.ask.say(&words.text(
                "device_access.join_kept",
                "Nothing was changed. Choose another name with --name.",
            ));
            return Ok(None);
        }
        if !self.same_key(server, &record.alias)? {
            self.ask.say(&words.cancelled());
            return Ok(None);
        }

        self.write(device, previous.as_ref(), &record)?;
        self.ask.say(&words.with(
            "device_access.join_done",
            "This computer can now use the server. Connect with: harw attach --host {name}",
            &[("name", &record.alias)],
        ));
        Ok(Some(record.alias))
    }

    /// The pin first: an alias without its pin would be a dead name.
    fn write(
        &self,
        device: NewDevice<'_>,
        previous: Option<&HostAlias>,
        record: &HostAlias,
    ) -> Result<(), String> {
        let words = self.words;
        let _worker = exclusive(words, self.dir)?;
        // The record is only the argument of the pin. This client never gives
        // the server a role in its own list of devices.
        let server =
            enroll::approved_record(&self.own.tenant, device, PermissionTier::Observer, false)
                .map_err(|_| words.storage())?;
        enroll::add_pin(self.dir, &server, device).map_err(|_| words.storage())?;
        self.store.put_if_unchanged(previous, record).map_err(|_| {
            words.text(
                "device_access.join_alias_failed",
                "The key of the server was saved, but not its name. Run harw device join again to finish.",
            )
        })
    }

    fn direct(&self) -> Result<bool, String> {
        let words = self.words;
        self.yes(
            words.text(
                "device_access.join_ask_direct",
                "This server has no Onion address. Connect to it directly?",
            ),
            vec![words.text(
                "device_access.join_direct_detail",
                "With a direct connection the networks in between can see both computers. The key of the server is checked in any case.",
            )],
            words.text("device_access.join_direct_no", "Do not connect"),
            words.text("device_access.join_direct_yes", "Connect directly"),
        )
    }

    fn replace(&self, alias: &str) -> Result<bool, String> {
        let words = self.words;
        self.yes(
            words.with(
                "device_access.join_ask_replace",
                "The name {name} already stands for another server or another address.",
                &[("name", alias)],
            ),
            Vec::new(),
            words.text("device_access.join_keep", "Keep the present one"),
            words.text(
                "device_access.join_replace",
                "Replace it with the new server",
            ),
        )
    }

    fn same_key(&self, server: &ServerCode, alias: &str) -> Result<bool, String> {
        let words = self.words;
        let details = vec![
            words.with(
                "device_access.join_server",
                "Server: {value}",
                &[("value", &server.label)],
            ),
            words.with(
                "device_access.join_saved_as",
                "Name on this computer: {value}",
                &[("value", alias)],
            ),
        ];
        self.yes(
            words.with(
                "device_access.join_compare",
                "Compare this key code with the one shown on the server: {value}",
                &[("value", &enroll::fingerprint(&server.public_key))],
            ),
            details,
            words.text(
                "device_access.add_compare_different",
                "They differ, stop here",
            ),
            words.text("device_access.add_compare_same", "Both are the same"),
        )
    }

    /// Only the explicit second answer is a yes. The harmless one is
    /// preselected.
    fn yes(
        &self,
        question: String,
        details: Vec<String>,
        no: String,
        yes: String,
    ) -> Result<bool, String> {
        let answer = self.ask.choose(&TerminalChoice {
            title: self.words.title(),
            question: Some(question),
            details,
            options: vec![no, yes],
            hint: self.words.text(
                "device_access.keys_step",
                "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc back",
            ),
        })?;
        Ok(answer == Some(1))
    }
}

/// An unusable Onion address never falls back to the direct one.
fn endpoint(server: &ServerCode) -> Option<String> {
    match &server.onion {
        Some(onion) => Some(format!("node:{}", onion.parse::<OnionLocator>().ok()?)),
        None => Some(format!("node-direct:{}", server.endpoint)),
    }
}

/// A usable alias from the name of a server.
fn alias_of(label: &str) -> String {
    let mut alias = String::new();
    for c in label.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
            alias.push(c);
        } else if !alias.is_empty() && !alias.ends_with('-') {
            alias.push('-');
        }
    }
    alias.truncate(MAX_ALIAS_LEN);
    let alias = alias.trim_matches('-');
    if validate_alias(alias).is_ok() {
        alias.to_owned()
    } else {
        "server".to_owned()
    }
}

// ── Words and terminal ──────────────────────────────────────────────────

/// The texts in the language of the setup.
#[derive(Clone, Copy)]
struct Words(UiLanguage);

impl Words {
    /// An unreadable setting falls back to English.
    fn of(home: &Path) -> Self {
        Self(crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English))
    }

    fn text(self, key: &str, english: &'static str) -> String {
        tr_for(self.0, key, english).to_owned()
    }

    fn with(self, key: &str, english: &'static str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.0, key, english, args)
    }

    fn title(self) -> String {
        self.text(
            "device_access.join_title",
            "Connect this computer to a server",
        )
    }

    fn needs_terminal(self) -> String {
        self.text(
            "device_access.add_needs_terminal",
            "This command asks questions and needs a terminal. Nothing was changed.",
        )
    }

    fn cancelled(self) -> String {
        self.text("device_access.cancelled", "Cancelled. Nothing was changed.")
    }

    fn storage(self) -> String {
        self.text(
            "device_access.join_storage",
            "The directory of this profile could not be read or written safely. Check its files and permissions and run harw device join again.",
        )
    }

    fn no_key(self) -> String {
        self.text(
            "device_access.join_no_key",
            "The key service did not create or show a usable key for this computer. Check that this profile may use it and run harw device join again.",
        )
    }

    fn damaged(self) -> String {
        self.text(
            "device_access.join_identity_damaged",
            "The saved identity of this computer is damaged or not private. Nothing was changed.",
        )
    }

    fn bad_address(self) -> String {
        self.text(
            "device_access.join_address",
            "The address in this code cannot be used. Nothing was changed.",
        )
    }
}

/// What the command shows and asks.
trait Ask {
    fn say(&self, text: &str);
    fn line(&self, prompt: &str) -> Result<Option<String>, String>;
    fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String>;
}

struct Terminal(Words);

impl Ask for Terminal {
    fn say(&self, text: &str) {
        // A closed output does not change what was decided.
        let _ = writeln!(io::stdout(), "{text}");
    }

    fn line(&self, prompt: &str) -> Result<Option<String>, String> {
        read_line(prompt).map_err(|_| self.0.needs_terminal())
    }

    fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String> {
        ask_in_terminal(choice).map_err(|_| self.0.needs_terminal())
    }
}

fn read_line(prompt: &str) -> io::Result<Option<String>> {
    let mut tty = OpenOptions::new().read(true).write(true).open(TTY)?;
    writeln!(tty, "{prompt}")?;
    tty.flush()?;
    let limit = u64::try_from(MAX_TEXT_LEN + 2).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    BufReader::new(tty.take(limit)).read_until(b'\n', &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Questions need a visible screen and the keyboard.
fn can_ask() -> bool {
    io::stdout().is_terminal() && OpenOptions::new().read(true).write(true).open(TTY).is_ok()
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque, os::unix::fs::PermissionsExt as _};

    use tokio::{
        io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _},
        net::UnixListener,
    };

    use super::*;
    use crate::{
        attach_cmd::NodeCustodyConfig,
        session_listener::PEERS_FILE,
        test_support::{TestError, TestResult, ctx, some_or},
    };

    const OWN_KEY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [7; ML_DSA_65_PUBLIC_KEY_LEN];
    const SERVER_KEY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [9; ML_DSA_65_PUBLIC_KEY_LEN];
    const ENDPOINT: &str = "192.0.2.1:4433";
    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    /// Answers in order and remembers everything that was shown.
    #[derive(Default)]
    struct Script {
        lines: RefCell<VecDeque<String>>,
        choices: RefCell<VecDeque<usize>>,
        shown: RefCell<String>,
    }

    impl Script {
        fn choosing(choices: &[usize]) -> Self {
            Self {
                choices: RefCell::new(choices.iter().copied().collect()),
                ..Self::default()
            }
        }

        /// Neither an address nor a whole key may ever be shown.
        fn shows_nothing_private(&self) -> bool {
            let shown = self.shown.borrow();
            let key = data_encoding::HEXLOWER.encode(&SERVER_KEY);
            !shown.contains("192.0.2.1") && !shown.contains(".onion:") && !shown.contains(&key)
        }
    }

    impl Ask for Script {
        fn say(&self, text: &str) {
            self.shown.borrow_mut().push_str(text);
        }

        fn line(&self, prompt: &str) -> Result<Option<String>, String> {
            self.say(prompt);
            Ok(self.lines.borrow_mut().pop_front())
        }

        fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String> {
            self.say(&format!(
                "{} {:?} {:?} {:?}",
                choice.title, choice.question, choice.details, choice.options
            ));
            self.choices
                .borrow_mut()
                .pop_front()
                .map(Some)
                .ok_or_else(|| "a question too many".to_owned())
        }
    }

    struct Client {
        _root: tempfile::TempDir,
        home: PathBuf,
        dir: PathBuf,
        store: AliasStore,
        own: Own,
    }

    impl Client {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir().map_err(ctx("tempdir"))?;
            let home = root.path().join("home");
            let dir = remote_state_dir_for_profile(&home, "default").map_err(ctx("dir"))?;
            Ok(Self {
                home,
                dir,
                store: AliasStore::new(&root.path().join("state")),
                own: Own {
                    enrollment: some_or(own_enrollment("Desk", &OWN_KEY), "enrollment")?,
                    key: OWN_KEY.to_vec(),
                    tenant: "default".to_owned(),
                },
                _root: root,
            })
        }

        fn import(&self, ask: &Script, server: &ServerCode) -> Result<Option<String>, String> {
            Import {
                words: Words(UiLanguage::English),
                ask,
                home: &self.home,
                dir: &self.dir,
                store: &self.store,
                own: &self.own,
            }
            .run(server, None)
        }

        fn alias(&self, name: &str) -> TestResult<Option<HostAlias>> {
            self.store.get(name).map_err(ctx("alias"))
        }

        fn pins(&self) -> Option<String> {
            std::fs::read_to_string(self.dir.join(PEERS_FILE)).ok()
        }
    }

    fn server(onion: Option<&str>) -> TestResult<ServerCode> {
        Ok(ServerCode {
            label: "Harw gateway".to_owned(),
            node: NodeId::try_from_str("gateway").map_err(ctx("node"))?,
            endpoint: ENDPOINT.to_owned(),
            onion: onion.map(str::to_owned),
            public_key: SERVER_KEY.to_vec(),
        })
    }

    #[test]
    fn an_alias_is_derived_from_the_name_of_the_server() {
        for (label, alias) in [
            ("Harw gateway", "harw-gateway"),
            ("  Büro -- Nord!", "b-ro-nord"),
            ("_x", "server"),
            ("\u{30b5}\u{30fc}\u{30d0}", "server"),
        ] {
            assert_eq!(alias_of(label), alias);
        }
        assert_eq!(alias_of(&"a".repeat(80)).len(), MAX_ALIAS_LEN);
    }

    #[test]
    fn an_onion_server_gets_its_pin_and_its_alias() -> TestResult {
        let client = Client::new()?;
        let ask = Script::choosing(&[1]);
        let done = client.import(&ask, &server(Some(ONION))?);
        assert_eq!(done, Ok(Some("harw-gateway".to_owned())));
        let alias = some_or(client.alias("harw-gateway")?, "alias")?;
        assert_eq!(alias.endpoint, format!("node:{ONION}"));
        assert_eq!(alias.expected_node.as_deref(), Some("gateway"));
        let pins = some_or(client.pins(), "pins")?;
        let key = data_encoding::HEXLOWER.encode(&SERVER_KEY);
        assert!(pins.contains(&format!("gateway|{key}")));
        // The server is no device of this client.
        assert!(!client.dir.join("node-devices.conf").exists());
        assert!(ask.shows_nothing_private());

        // Running it again changes nothing.
        let again = client.import(&Script::choosing(&[1]), &server(Some(ONION))?);
        assert_eq!(again, Ok(Some("harw-gateway".to_owned())));
        assert_eq!(client.pins(), Some(pins));
        Ok(())
    }

    #[test]
    fn a_direct_address_needs_its_own_yes() -> TestResult {
        let client = Client::new()?;
        assert_eq!(
            client.import(&Script::choosing(&[0]), &server(None)?),
            Ok(None)
        );
        // A different key code stops as well.
        assert_eq!(
            client.import(&Script::choosing(&[1, 0]), &server(None)?),
            Ok(None)
        );
        assert_eq!(client.alias("harw-gateway")?, None);
        assert_eq!(client.pins(), None);

        // An unusable Onion address does not become a direct connection.
        let broken = "a".repeat(56) + ".onion:443";
        let ask = Script::default();
        assert!(client.import(&ask, &server(Some(&broken))?).is_err());
        assert!(ask.shown.borrow().is_empty());

        let ask = Script::choosing(&[1, 1]);
        assert_eq!(
            client.import(&ask, &server(None)?),
            Ok(Some("harw-gateway".to_owned()))
        );
        let alias = some_or(client.alias("harw-gateway")?, "alias")?;
        assert_eq!(alias.endpoint, format!("node-direct:{ENDPOINT}"));
        assert!(ask.shows_nothing_private());
        Ok(())
    }

    #[test]
    fn a_present_alias_stays_unless_the_person_replaces_it() -> TestResult {
        let client = Client::new()?;
        let present = HostAlias {
            alias: "harw-gateway".to_owned(),
            endpoint: "node-direct:192.0.2.9:4433".to_owned(),
            expected_node: Some("other".to_owned()),
        };
        client.store.put(&present).map_err(ctx("put"))?;
        assert_eq!(
            client.import(&Script::choosing(&[0]), &server(Some(ONION))?),
            Ok(None)
        );
        assert_eq!(client.alias("harw-gateway")?, Some(present));
        assert_eq!(client.pins(), None);

        assert_eq!(
            client.import(&Script::choosing(&[1, 1]), &server(Some(ONION))?),
            Ok(Some("harw-gateway".to_owned()))
        );
        let alias = some_or(client.alias("harw-gateway")?, "alias")?;
        assert_eq!(alias.expected_node.as_deref(), Some("gateway"));
        Ok(())
    }

    #[test]
    fn another_key_for_a_known_server_is_refused_without_a_question() -> TestResult {
        let client = Client::new()?;
        crate::session_serve::private_dir(&client.dir).map_err(ctx("dir"))?;
        let other = data_encoding::HEXLOWER.encode(&[8; ML_DSA_65_PUBLIC_KEY_LEN]);
        let pins = format!("gateway|{other}\n");
        write_atomic(
            &client.dir.join(PEERS_FILE),
            pins.as_bytes(),
            AtomicWriteOptions::private(),
        )
        .map_err(ctx("pins"))?;
        let ask = Script::default();
        assert!(client.import(&ask, &server(Some(ONION))?).is_err());
        assert!(ask.shown.borrow().is_empty());
        assert_eq!(client.pins(), Some(pins));
        assert_eq!(client.alias("harw-gateway")?, None);

        let mut own = server(Some(ONION))?;
        own.public_key = OWN_KEY.to_vec();
        assert!(client.import(&ask, &own).is_err());
        Ok(())
    }

    #[test]
    fn a_damaged_code_ends_before_anything_is_written() -> TestResult {
        let words = Words(UiLanguage::English);
        let ask = Script::default();
        assert_eq!(server_code(words, &ask, None), Ok(None));
        for bad in ["HARW:PROFILE:1:BB8", "HARW:ENROLL:1:BB8", "{\"version\":1}"] {
            ask.lines.borrow_mut().push_back(bad.to_owned());
            assert!(server_code(words, &ask, None).is_err(), "{bad}");
        }
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        // Not a regular file.
        assert!(from_file(words, dir.path()).is_err());
        let file = dir.path().join("server.json");
        let profile = serde_json::json!({
            "version": 1, "label": "Harw gateway", "endpoint": ENDPOINT,
            "server_node_id": "gateway", "onion": ONION,
            "server_public_key_hex": data_encoding::HEXLOWER.encode(&SERVER_KEY),
        });
        std::fs::write(&file, profile.to_string()).map_err(ctx("file"))?;
        assert_eq!(
            from_file(words, &file),
            server(Some(ONION)).map_err(|_| String::new())
        );
        Ok(())
    }

    #[test]
    fn only_a_finished_private_record_gives_the_identity() -> TestResult {
        let client = Client::new()?;
        let words = Words(UiLanguage::English);
        assert_eq!(identity(&client.home, "default"), Ok(None));
        crate::session_serve::private_dir(&client.dir).map_err(ctx("dir"))?;
        std::fs::write(
            client.home.join("config.toml"),
            "[infrastructure]\nauth_socket = \"/trusted/auth.sock\"\n",
        )
        .map_err(ctx("config"))?;
        assert!(NodeCustodyConfig::load(&client.home, "default").is_err());

        let node = client.own.enrollment.node.clone();
        let mut record = Identity {
            version: RECORD_VERSION,
            key_id: format!("{KEY_PREFIX}{}", "a".repeat(32)),
            node_id: None,
        };
        write_identity(words, &client.dir, &record).map_err(ctx("write"))?;
        assert!(identity(&client.home, "default").is_err());

        record.node_id = Some(node.as_str().to_owned());
        write_identity(words, &client.dir, &record).map_err(ctx("write"))?;
        assert_eq!(
            identity(&client.home, "default"),
            Ok(Some((node.clone(), record.key_id.clone())))
        );
        let custody = NodeCustodyConfig::load(&client.home, "default").map_err(ctx("custody"))?;
        assert_eq!(custody.node, node);
        assert_eq!(custody.key_id(), record.key_id);

        let path = client.dir.join(RECORD);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
            .map_err(ctx("mode"))?;
        assert!(identity(&client.home, "default").is_err());

        record.key_id = "gateway".to_owned();
        write_identity(words, &client.dir, &record).map_err(ctx("write"))?;
        assert!(identity(&client.home, "default").is_err());

        // A configured node wins, even over a damaged record.
        std::fs::write(
            client.home.join("config.toml"),
            "[session_listener]\nnode_id = \"gateway\"\n[infrastructure]\nauth_socket = \"/trusted/auth.sock\"\n",
        )
        .map_err(ctx("config"))?;
        let custody = NodeCustodyConfig::load(&client.home, "default").map_err(ctx("custody"))?;
        assert_eq!(custody.node.as_str(), "gateway");
        assert_eq!(custody.key_id(), "gateway");
        Ok(())
    }

    /// A key service that has no key at first and never confirms its creation.
    async fn hub(listener: &UnixListener, seen: &RefCell<Vec<String>>) -> io::Result<()> {
        loop {
            let (socket, _) = listener.accept().await?;
            let mut socket = tokio::io::BufReader::new(socket);
            let (mut method, mut length) = (String::new(), 0usize);
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await?;
                if method.is_empty() {
                    method = line.split(' ').next().unwrap_or_default().to_owned();
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or_default();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await?;
            let created = seen.borrow().iter().any(|method| method == "POST");
            let (status, body) = match (method.as_str(), created) {
                ("POST", _) => ("500 Internal Server Error", b"".as_slice()),
                (_, true) => ("200 OK", &OWN_KEY[..]),
                (_, false) => ("404 Not Found", b"".as_slice()),
            };
            seen.borrow_mut().push(method);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await?;
            socket.write_all(body).await?;
        }
    }

    #[tokio::test]
    async fn the_key_is_created_once_and_then_only_read() -> TestResult {
        let client = Client::new()?;
        std::fs::create_dir_all(&client.home).map_err(ctx("home"))?;
        let socket = client.home.join("auth.sock");
        std::fs::write(
            client.home.join("config.toml"),
            format!("[infrastructure]\nauth_socket = \"{}\"\n", socket.display()),
        )
        .map_err(ctx("config"))?;
        let listener = UnixListener::bind(&socket).map_err(ctx("socket"))?;
        let seen = RefCell::new(Vec::new());
        let words = Words(UiLanguage::English);
        let mut joined = Vec::new();
        for _ in 0..2 {
            let own = tokio::select! {
                own = own_identity(words, &client.home, "default", &client.dir, "Desk") => own,
                end = hub(&listener, &seen) => {
                    return Err(TestError::Unexpected(format!("{end:?}")));
                }
            }
            .map_err(ctx("identity"))?;
            joined.push(own.enrollment);
        }
        assert_eq!(joined[0], client.own.enrollment);
        assert_eq!(joined[1], client.own.enrollment);
        assert_eq!(*seen.borrow(), ["GET", "POST", "GET", "GET"]);

        // While a gateway works in this profile, nothing starts.
        let _worker = some_or(take_worker_lock(&client.dir).map_err(ctx("lock"))?, "lock")?;
        let busy = own_identity(words, &client.home, "default", &client.dir, "Desk").await;
        assert!(busy.is_err());
        assert_eq!(seen.borrow().len(), 4);
        Ok(())
    }
}
