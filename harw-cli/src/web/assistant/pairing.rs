//! The operator pairs one browser to one enrolled SDK device. A replacement
//! login revokes the preceding generation, including outstanding reviews.
//! The private file contains code digests and optional encrypted, lookup-only
//! receipts. It never contains browser cookies or messages.

mod context;
pub(super) mod recovery;
pub(super) use context::ContextBinding;

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_web::assistant::{SESSION_SECONDS, valid_origin};
use serde::{Deserialize, Serialize};

use crate::{attach_cmd::hosted::discovery, cli::GlobalArgs, output::Printer};

const DIR: &str = "web-assistant";
const FILE: &str = "pairing.json";
// Preserve the original pairing metadata allowance and bound every
// independently sealed lookup by the profile capacity.
const MAX_BYTES: u64 = 32 * 1024 + recovery::MAX_PENDING_BYTES as u64;
const TTL: u64 = 180;
const INVALID: &str = "Die Gerätebindung oder die Bestätigung ist ungültig oder abgelaufen. Rufe die Ansicht erneut auf.";

pub(super) fn token() -> Result<String, ()> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| ())?;
    Ok(blake3::Hash::from(bytes).to_hex().to_string())
}

fn digest(code: &str) -> String {
    blake3::hash(code.as_bytes()).to_hex().to_string()
}

fn time() -> Result<u64, ()> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| ())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    pub id: String,
    pub summary: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Challenge {
    hash: String,
    issued: u64,
    review: Option<String>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub alias: String,
    pub origin: String,
    pub enrollment: String,
    generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextBinding>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    binding: Binding,
    challenge: Option<Challenge>,
    activated: Option<u64>,
    reviews: Vec<Review>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<recovery::Pending>,
}

impl State {
    fn active(&self, binding: &Binding, now: u64) -> bool {
        self.version == 1
            && self.binding == *binding
            && binding
                .context
                .as_ref()
                .is_none_or(|context| context.live(now))
            && self
                .activated
                .is_some_and(|at| now >= at && now - at < SESSION_SECONDS)
    }

    fn consume(&mut self, code: &str, review: Option<&str>, now: u64) -> Result<(), ()> {
        let challenge = self.challenge.as_ref().ok_or(())?;
        if self.version != 1
            || now < challenge.issued
            || self
                .binding
                .context
                .as_ref()
                .is_some_and(|context| !context.live(now) || review.is_some())
            || now - challenge.issued >= TTL
            || challenge.hash != digest(code)
            || challenge.review.as_deref() != review
            || self.activated.is_some() != review.is_some()
            || review.is_some_and(|id| {
                !self.active(&self.binding, now) || !self.reviews.iter().any(|r| r.id == id)
            })
        {
            return Err(());
        }
        if review.is_none() {
            self.activated = Some(now);
        }
        self.reviews.clear();
        self.challenge = None;
        Ok(())
    }
}

/// Never hold this lock while dialing the coordinator.
struct Store {
    dir: File,
    _lock: File,
}

impl Store {
    fn open(home: &Path, create: bool) -> Result<Self, ()> {
        let root = File::from(open_dir_nofollow(home).map_err(|_| ())?);
        ensure_owned_directory(&root).map_err(|_| ())?;
        if create {
            mkdir_at(root.as_fd(), Path::new(DIR), 0o700).map_err(|_| ())?;
        }
        let dir = open_dir_at(root.as_fd(), Path::new(DIR)).map_err(|_| ())?;
        ensure_owned_directory(&dir).map_err(|_| ())?;
        if dir.metadata().map_err(|_| ())?.mode() & 0o077 != 0 {
            return Err(());
        }
        let name = Path::new(".lock");
        let lock = open_beneath(
            dir.as_fd(),
            name,
            OpenMode {
                create,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| ())?;
        ensure_private_regular(&lock).map_err(|_| ())?;
        lock.try_lock().map_err(|_| ())?;
        if lock.metadata().map_err(|_| ())?.nlink() != 1
            || !same_file_at(dir.as_fd(), name, &lock).map_err(|_| ())?
        {
            return Err(());
        }
        Ok(Self { dir, _lock: lock })
    }

    fn load(&self) -> Result<State, ()> {
        self.load_if_present()?.ok_or(())
    }

    fn load_if_present(&self) -> Result<Option<State>, ()> {
        let name = Path::new(FILE);
        let file = match open_beneath(self.dir.as_fd(), name, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        ensure_private_regular(&file).map_err(|_| ())?;
        let meta = file.metadata().map_err(|_| ())?;
        if meta.nlink() != 1 || meta.len() > MAX_BYTES {
            return Err(());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ())?;
        let after = file.metadata().map_err(|_| ())?;
        if after.nlink() != 1
            || bytes.len() as u64 != meta.len()
            || meta.len() != after.len()
            || (meta.ctime(), meta.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !same_file_at(self.dir.as_fd(), name, &file).map_err(|_| ())?
        {
            return Err(());
        }
        let row: State = serde_json::from_slice(&bytes).map_err(|_| ())?;
        if row.version != 1 || !recovery::valid(&row.pending) {
            return Err(());
        }
        Ok(Some(row))
    }

    fn save(&self, row: &State) -> Result<(), ()> {
        if row.version != 1 || !recovery::valid(&row.pending) {
            return Err(());
        }
        let bytes = serde_json::to_vec(row).map_err(|_| ())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(());
        }
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| ())?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(()),
        }
    }
}

pub(crate) fn issue(
    global: &GlobalArgs,
    host: &str,
    origin: &str,
    step_up: Option<String>,
    context_session: Option<String>,
) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    if !valid_origin(origin)
        || (step_up.is_some() && context_session.is_some())
        || global
            .profile
            .as_ref()
            .is_some_and(|name| name != &harw_home::active_profile_name(&home))
    {
        return Err("Verwende das aktive Profil und den genauen HTTPS-Ursprung ohne Pfad.".into());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| INVALID)?;
    let (source, enrollment) = runtime.block_on(discovery::web_source(&home, host))?;
    let context = match context_session {
        Some(id) => Some(runtime.block_on(async {
            let client = discovery::client(&source).await?;
            let context = ContextBinding::pin(&client, &id).await.map_err(|_| {
                "Die Kontextfreigabe für diese Sitzung und dieses Erstellergerät fehlt oder ist abgelaufen.".to_owned()
            })?;
            discovery::verify(&source).await?;
            Ok::<_, String>(context)
        })?),
        None => None,
    };
    let code = token().map_err(|_| INVALID)?;
    let store = Store::open(&home, step_up.is_none()).map_err(|_| INVALID)?;
    let now = time().map_err(|_| INVALID)?;
    let (mut row, purpose) = if let Some(id) = &step_up {
        let row = store.load().map_err(|_| INVALID)?;
        if !row.active(&row.binding, now)
            || row.binding.context.is_some()
            || row.binding.alias != host
            || row.binding.origin != origin
            || row.binding.enrollment != enrollment
        {
            return Err(INVALID.into());
        }
        let review = row.reviews.iter().find(|r| &r.id == id).ok_or(INVALID)?;
        let text = review.summary.escape_default().to_string();
        (row, text)
    } else {
        let previous = store.load_if_present().map_err(|_| INVALID)?;
        let pending = recovery::carry(previous, host, origin, &enrollment, now);
        let purpose = context.as_ref().map_or_else(
            || "Anmeldung".to_owned(),
            |binding| format!("Nur Kontextzähler der Sitzung {}", binding.session),
        );
        (
            State {
                version: 1,
                pending,
                binding: Binding {
                    alias: host.into(),
                    origin: origin.into(),
                    enrollment,
                    generation: token().map_err(|_| INVALID)?,
                    context,
                },
                challenge: None,
                activated: None,
                reviews: Vec::new(),
            },
            purpose,
        )
    };
    let lifetime = row
        .binding
        .context
        .as_ref()
        .map_or(TTL, |binding| binding.remaining(now).min(TTL));
    if lifetime == 0 {
        return Err(INVALID.into());
    }
    row.challenge = Some(Challenge {
        hash: digest(&code),
        issued: now,
        review: step_up,
    });
    store.save(&row).map_err(|_| INVALID)?;
    drop(store);
    Printer::new(global.output()).value(
        &format!("{purpose} bei {origin}\nEinmalcode für höchstens {lifetime} Sekunden. Nur dort eingeben.\n{code}"),
        serde_json::json!({"origin":origin, "purpose":purpose, "expires_in":lifetime, "code":code}),
    )
}

pub(super) fn login(home: &Path, origin: &str, code: &str) -> Result<Binding, ()> {
    let store = Store::open(home, false)?;
    let mut row = store.load()?;
    if row.binding.origin != origin {
        return Err(());
    }
    row.consume(code, None, time()?)?;
    store.save(&row)?;
    Ok(row.binding)
}

impl Binding {
    pub(super) fn current(&self, home: &Path) -> bool {
        Store::open(home, false)
            .and_then(|store| store.load())
            .is_ok_and(|row| time().is_ok_and(|now| row.active(self, now)))
    }

    pub(super) fn reviews(&self, home: &Path, reviews: Vec<Review>) -> Result<(), ()> {
        let store = Store::open(home, false)?;
        let mut row = store.load()?;
        if !row.active(self, time()?) {
            return Err(());
        }
        row.challenge = None;
        row.reviews = reviews;
        store.save(&row)
    }

    pub(super) fn authorize(&self, home: &Path, id: &str, code: &str) -> Result<(), ()> {
        let store = Store::open(home, false)?;
        let mut row = store.load()?;
        let now = time()?;
        if !row.active(self, now) {
            return Err(());
        }
        row.consume(code, Some(id), now)?;
        store.save(&row)
    }

    pub(super) fn logout(&self, home: &Path) -> Result<(), ()> {
        let store = Store::open(home, false)?;
        let mut row = store.load()?;
        if row.binding != *self {
            // A replacement login, even on the same origin, owns its own
            // state. This expired browser can no longer erase it.
            return Ok(());
        }
        row.activated = None;
        row.challenge = None;
        row.reviews.clear();
        if self.context.is_none() {
            row.pending.clear();
        }
        store.save(&row)
    }
}

#[cfg(test)]
mod tests;
