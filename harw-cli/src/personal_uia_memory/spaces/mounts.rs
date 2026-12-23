//! Explicit reference-only activation of existing profile and trusted project
//! facts. Resolve a project key through the local trust store on every use.
//! No request can supply a path, create a legacy store or edit its source.

use std::{
    collections::BTreeSet,
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::PathBuf,
    time::Instant,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
    same_file_at,
};
use harw_home::{
    ProjectMemoryState, TrustStatus, project_key, project_trust_status, trust::TrustStore,
};
use harw_memory::{FactScope, FactStore, learning_gate::looks_like_instruction};

use super::{
    super::{MAX_STDIN_BYTES, custody, valid_fact_body},
    model::{Record, Space, ValueRecord},
    mutations::Outcome,
    *,
};

const MAX_DISK: u64 = 16 * 1024;
const MAX_SCAN: usize = 64;

#[derive(Debug, Args, Serialize)]
pub(super) struct Mount {
    #[command(flatten)]
    selector: Selector,
    /// Bestehender Projektschlüssel aus sources. Keine Pfadangabe.
    #[arg(
        long,
        required_unless_present = "profile_source",
        conflicts_with = "profile_source"
    )]
    project_key: Option<String>,
    /// Fakt des zurzeit aktiven lokalen Harw-Profils auswählen.
    #[arg(long)]
    profile_source: bool,
    /// Revisionsstand der lokalen Referenz, beim ersten Mal 0.
    #[arg(long)]
    expected_revision: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Project { project: String, trust: String },
    Profile { profile: String },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Root {
    source: Source,
    identity: Identity,
    directory: (u64, u64),
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revision {
    root: Root,
    source_digest: ContentDigest,
    body_digest: ContentDigest,
    source_identity: (u64, u64, i64, i64),
    updated: Timestamp,
}

/// Whether the project keeps its facts in its own folder. A project with a
/// separate, locked or unverifiable memory is no source. With a damaged
/// registry that applies to every project.
fn ordinary(home: &Path, root: &Path) -> bool {
    crate::runtime_entry::profile_memory_context(home, root)
        .is_ok_and(|context| context.memory.state() == ProjectMemoryState::Ordinary)
}

/// The keys of all projects that can be mounted now.
fn trusted_projects(home: &Path) -> Result<Vec<String>, HostError> {
    Ok(TrustStore::load(home)
        .map_err(|_| unavailable())?
        .records()
        .iter()
        .filter(|record| {
            project_trust_status(home, &record.canonical_root).ok() == Some(TrustStatus::Trusted)
                && ordinary(home, &record.canonical_root)
        })
        .map(|record| project_key(&record.canonical_root))
        .collect())
}

pub(super) fn sources(context: &Context<'_>, mode: Mode) -> Result<Value, HostError> {
    if mode == Mode::Private {
        return Err(unavailable());
    }
    let projects = trusted_projects(context.home)?;
    Ok(
        json!({"trusted_projects":projects,"profile":harw_home::active_profile_name(context.home),
        "enabled_automatically":false, "source_writes":false}),
    )
}

fn project(home: &Path, key: &str) -> Result<(PathBuf, Source), HostError> {
    let store = TrustStore::load(home).map_err(|_| unavailable())?;
    let mut matching = store
        .records()
        .iter()
        .filter(|row| project_key(&row.canonical_root) == key);
    let row = matching.next().ok_or_else(unavailable)?;
    if matching.next().is_some()
        || project_trust_status(home, &row.canonical_root).ok() != Some(TrustStatus::Trusted)
        || !ordinary(home, &row.canonical_root)
    {
        return Err(unavailable());
    }
    Ok((
        row.canonical_root.join(".harw").join("memories"),
        Source::Project {
            project: key.to_owned(),
            trust: row.digest.clone(),
        },
    ))
}

fn root(context: &Context<'_>, project_key: Option<&str>) -> Result<(Root, File), HostError> {
    let (path, source) = if let Some(key) = project_key {
        project(context.home, key)?
    } else {
        let profile = harw_home::active_profile_name(context.home);
        (
            harw_home::profile_dir(context.home, &profile)
                .map_err(|_| unavailable())?
                .join("memories"),
            Source::Profile { profile },
        )
    };
    let path = path.join("facts");
    let relative = path.strip_prefix("/").map_err(|_| unavailable())?;
    let anchor = open_dir_nofollow(Path::new("/")).map_err(|_| unavailable())?;
    let dir =
        open_beneath(anchor.as_fd(), relative, OpenMode::read_only()).map_err(|_| unavailable())?;
    ensure_owned_directory(&dir).map_err(|_| unavailable())?;
    let meta = dir.metadata().map_err(|_| unavailable())?;
    if !meta.is_dir() || meta.mode() & 0o022 != 0 {
        return Err(unavailable());
    }
    Ok((
        Root {
            source,
            identity: context.identity.clone(),
            directory: (meta.dev(), meta.ino()),
        },
        dir,
    ))
}

impl Root {
    pub(super) fn owned_by(&self, context: &Context<'_>) -> bool {
        context.identity == self.identity
    }

    pub(super) fn scope(&self) -> FactScope {
        match self.source {
            Source::Project { .. } => FactScope::Project,
            Source::Profile { .. } => FactScope::Global,
        }
    }

    pub(super) fn label(&self) -> Value {
        match &self.source {
            Source::Project { project, .. } => json!({"kind":"project","project_key":project}),
            Source::Profile { profile } => json!({"kind":"profile","profile":profile}),
        }
    }

    pub(super) fn key(&self) -> Option<&str> {
        match &self.source {
            Source::Project { project, .. } => Some(project),
            Source::Profile { .. } => None,
        }
    }

    /// Pin the current trust-store generation and every directory from the
    /// trusted project root through the mounted facts directory. No fact
    /// bytes are read here. Replacing an ancestor while retaining the same
    /// facts directory must invalidate a reviewed device projection.
    pub(super) fn project_placement(
        &self,
        context: &Context<'_>,
        name: &str,
    ) -> Result<ContentDigest, HostError> {
        let key = self.key().ok_or_else(unavailable)?;
        if !self.owned_by(context) || !valid_fact_name(name) {
            return Err(HostError::Revoked);
        }
        let home = File::from(open_dir_nofollow(context.home).map_err(|_| unavailable())?);
        ensure_owned_directory(&home).map_err(|_| unavailable())?;
        let home_meta = home.metadata().map_err(|_| unavailable())?;
        if home_meta.mode() & 0o022 != 0 {
            return Err(HostError::Revoked);
        }
        let trust_path = Path::new(harw_home::trust::TRUST_STORE_FILE);
        let trust = open_beneath(home.as_fd(), trust_path, OpenMode::read_only())
            .map_err(|_| unavailable())?;
        let fingerprint = |file: &File| {
            ensure_private_regular(file).map_err(|_| unavailable())?;
            let meta = file.metadata().map_err(|_| unavailable())?;
            (meta.nlink() == 1)
                .then_some((
                    meta.dev(),
                    meta.ino(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                    meta.len(),
                ))
                .ok_or(HostError::Revoked)
        };
        let generation = fingerprint(&trust)?;
        let (memories, source) = project(context.home, key)?;
        if self.source != source {
            return Err(HostError::Revoked);
        }
        let path = memories
            .parent()
            .and_then(Path::parent)
            .and_then(|path| path.strip_prefix("/").ok())
            .ok_or_else(unavailable)?;
        let project_path = ContentDigest::of(path.as_os_str().as_encoded_bytes());
        let mut directory =
            File::from(open_dir_nofollow(Path::new("/")).map_err(|_| unavailable())?);
        let mut placement = vec![(home_meta.dev(), home_meta.ino())];
        for component in [
            path,
            Path::new(".harw"),
            Path::new("memories"),
            Path::new("facts"),
        ] {
            directory = open_beneath(directory.as_fd(), component, OpenMode::read_only())
                .map_err(|_| unavailable())?;
            ensure_owned_directory(&directory).map_err(|_| unavailable())?;
            let meta = directory.metadata().map_err(|_| unavailable())?;
            if !meta.is_dir() || meta.mode() & 0o022 != 0 {
                return Err(HostError::Revoked);
            }
            placement.push((meta.dev(), meta.ino()));
        }
        if placement.last() != Some(&self.directory) {
            return Err(HostError::Revoked);
        }
        let file_name = format!("{name}.md");
        let path = Path::new(&file_name);
        let file = open_beneath(directory.as_fd(), path, OpenMode::read_only())
            .map_err(|_| unavailable())?;
        let file_generation = fingerprint(&file)?;
        if !(1..=MAX_DISK).contains(&file_generation.4)
            || !same_file_at(directory.as_fd(), path, &file).map_err(|_| unavailable())?
            || !same_file_at(home.as_fd(), trust_path, &trust).map_err(|_| unavailable())?
            || fingerprint(&trust)? != generation
        {
            return Err(HostError::Revoked);
        }
        digest(&(
            "uia-client-project-placement/v1",
            self,
            project_path,
            placement,
            file_generation,
            generation,
        ))
    }

    fn read(
        &self,
        context: &Context<'_>,
        name: &str,
    ) -> Result<(Revision, Zeroizing<String>), HostError> {
        if !self.owned_by(context) || !valid_fact_name(name) {
            return Err(unavailable());
        }
        let (mounted, directory) = root(context, self.key())?;
        if mounted != *self {
            return Err(HostError::Revoked);
        }
        let file_name = format!("{name}.md");
        let path = Path::new(&file_name);
        let file = open_beneath(directory.as_fd(), path, OpenMode::read_only())
            .map_err(|_| unavailable())?;
        ensure_private_regular(&file).map_err(|_| unavailable())?;
        let before = file.metadata().map_err(|_| unavailable())?;
        if before.nlink() != 1 || !(1..=MAX_DISK).contains(&before.len()) {
            return Err(unavailable());
        }
        let mut bytes = Zeroizing::new(Vec::new());
        (&file)
            .take(MAX_DISK + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        let after = file.metadata().map_err(|_| unavailable())?;
        if bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || after.nlink() != 1
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
            || !same_file_at(directory.as_fd(), path, &file).map_err(|_| unavailable())?
            || root(context, self.key())?.0 != *self
        {
            return Err(HostError::Revoked);
        }
        let fact = FactStore::decode_mounted(self.scope(), name, &bytes).ok_or_else(unavailable)?;
        let text = Zeroizing::new(fact.body);
        if !valid_fact_body(&text)
            || text.len() > MAX_STDIN_BYTES
            || looks_like_instruction(&text)
            || text.chars().any(|ch| {
                matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
            })
        {
            return Err(unavailable());
        }
        let revision = Revision {
            root: self.clone(),
            source_digest: ContentDigest::of(&bytes),
            body_digest: ContentDigest::of(text.as_bytes()),
            source_identity: (after.dev(), after.ino(), after.ctime(), after.ctime_nsec()),
            updated: Timestamp::from_nanosecond(fact.updated.unix_timestamp_nanos())
                .map_err(|_| unavailable())?,
        };
        Ok((revision, text))
    }

    pub(super) fn current_body(
        &self,
        context: &Context<'_>,
        name: &str,
        reference: &[u8],
        digest: ContentDigest,
    ) -> Result<Zeroizing<String>, HostError> {
        let approved: Revision = serde_json::from_slice(reference).map_err(|_| unavailable())?;
        if approved.root != *self || approved.body_digest != digest {
            return Err(HostError::Revoked);
        }
        let (current, body) = self.read(context, name)?;
        if current != approved {
            return Err(HostError::Revoked);
        }
        Ok(body)
    }
}

/// One matching record. No `Debug`, because its names are private.
pub(super) struct Hit<'a> {
    pub score: usize,
    pub record: &'a Record,
    pub selector: RecordSelector,
    pub expires: Timestamp,
}

impl Mount {
    pub(super) fn probe(&self, context: &Context<'_>, mode: Mode) -> Result<Revision, HostError> {
        if mode == Mode::Private || self.project_key.is_some() == self.profile_source {
            return Err(unavailable());
        }
        let selector = self.selector.checked()?;
        let (source, _) = root(context, self.project_key.as_deref())?;
        source
            .read(context, &selector.fact)
            .map(|(revision, _)| revision)
    }
}

impl State {
    pub(super) fn mount(
        &mut self,
        context: &Context<'_>,
        action: &Mount,
        source: &Revision,
        commit: bool,
    ) -> Result<Outcome, HostError> {
        let selector = action.selector.checked()?;
        let current = self.spaces.get(&selector.space);
        if self.namespace.mode == Mode::Private
            || !source.root.owned_by(context)
            || (current.is_none() && self.spaces.len() >= model::MAX_SPACES)
            || current.is_some_and(|s| !s.online || s.external.as_ref() != Some(&source.root))
        {
            return Err(unavailable());
        }
        let previous = current.and_then(|s| s.records.get(&selector.fact));
        if previous.map_or(0, |row| row.revision.get()) != action.expected_revision
            || (previous.is_none()
                && self.spaces.values().map(|s| s.records.len()).sum::<usize>()
                    >= model::MAX_RECORDS)
        {
            return Err(HostError::Busy(
                "Referenzversion oder Speicherkontingent geändert.".into(),
            ));
        }
        let revision = action
            .expected_revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(unavailable)?;
        if commit {
            let scope = self.namespace.record_scope(&selector, revision)?;
            let bytes = serde_json::to_vec(source).map_err(|_| unavailable())?;
            let sealed = custody::seal(
                context.instance,
                &self.namespace.purpose(),
                scope.as_bytes(),
                &bytes,
            )?;
            let reference = ValueRecord {
                digest: source.body_digest,
                sealed: serde_json::from_slice(&sealed).map_err(|_| unavailable())?,
                origins: Vec::new(),
                transferred: None,
            };
            self.clear_record_grants(&selector);
            let space = self.spaces.entry(selector.space).or_insert_with(|| Space {
                external: Some(source.root.clone()),
                shared: false,
                online: true,
                records: Default::default(),
            });
            space.records.insert(
                selector.fact,
                Record {
                    revision,
                    updated: source.updated,
                    value: Some(reference),
                    author: None,
                },
            );
        }
        Ok(Outcome {
            record_revision: Some(revision),
            deadline: Timestamp::MAX,
            details: json!({"source":source.root.label(),"source_digest":source.source_digest,
                "updated":source.updated,"source_writes":false,"body_copied":false,"requires_new_read_grants":true}),
        })
    }

    /// Matching records of these spaces, best first, and whether something
    /// could not be searched. `admit` decides before a body is opened. A record
    /// that it refuses has no presence signal, count or effect on the cutoff.
    pub(super) fn scan(
        &self,
        context: &Context<'_>,
        read: &[String],
        until: Option<Instant>,
        admit: impl Fn(&RecordSelector) -> Option<Timestamp>,
        score: impl Fn(&RecordSelector, &str) -> usize,
    ) -> (Vec<Hit<'_>>, bool) {
        let mut partial = false;
        let mut scanned = 0;
        let mut hits = Vec::new();
        'mounts: for name in read {
            let Ok(space) = self.online(name) else {
                partial = true;
                continue;
            };
            for (fact, record) in &space.records {
                let selector = RecordSelector {
                    space: name.clone(),
                    fact: fact.clone(),
                };
                let Some(expires) = admit(&selector) else {
                    continue;
                };
                if scanned >= MAX_SCAN || until.is_some_and(|end| Instant::now() >= end) {
                    partial = true;
                    break 'mounts;
                }
                scanned += 1;
                let Ok(body) = self.open_body(context, &selector) else {
                    partial = true;
                    continue;
                };
                let score = score(&selector, &body);
                if score > 0 {
                    hits.push(Hit {
                        score,
                        record,
                        selector,
                        expires,
                    });
                }
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.record.updated.cmp(&a.record.updated))
                .then_with(|| a.selector.cmp(&b.selector))
        });
        (hits, partial)
    }

    /// The operator's own search. It needs the read right alone.
    pub(super) fn search(
        &self,
        context: &Context<'_>,
        query: &str,
        limit: u8,
    ) -> Result<Value, HostError> {
        let terms: BTreeSet<_> = query.split_whitespace().map(str::to_lowercase).collect();
        if !(1..=8).contains(&limit)
            || !(1..=12).contains(&terms.len())
            || terms.iter().any(|term| term.len() > 80)
        {
            return Err(unavailable());
        }
        let profile = self.profile(&context.identity)?;
        let (hits, partial) = self.scan(
            context,
            &profile.read,
            None,
            |selector| {
                self.read_right(context, selector)
                    .ok()
                    .map(|(.., expires)| expires)
            },
            |_, body| {
                let folded = Zeroizing::new(body.to_lowercase());
                terms
                    .iter()
                    .filter(|word| folded.contains(word.as_str()))
                    .count()
            },
        );
        let deadline = hits
            .iter()
            .fold(Timestamp::MAX, |until, hit| until.min(hit.expires));
        let more = hits.len() > usize::from(limit);
        let mut results = Vec::new();
        for hit in hits.into_iter().take(usize::from(limit)) {
            let Hit {
                score,
                record,
                selector,
                ..
            } = hit;
            let _current = self.read_right(context, &selector)?;
            let body = self.open_body(context, &selector)?;
            let space = self.online(&selector.space)?;
            results.push(
                json!({"source":selector,"revision":record.revision,"updated":record.updated,
                "matched_terms":score,"text":body.as_str(),
                "mount":space.external.as_ref().map(Root::label)}),
            );
        }
        if Timestamp::now() >= deadline {
            return Err(HostError::Revoked);
        }
        Ok(
            json!({"matches":results,"coverage":if partial {"partial"} else {"selected_authorized"},
            "more":more,"query_saved":false,"embedding_provider":false}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_entry::memory_fixture::World;

    #[test]
    fn only_a_verified_ordinary_project_is_listed_and_mounted()
    -> Result<(), Box<dyn std::error::Error>> {
        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("canary-closed")?;
        for folder in [&open, &closed] {
            std::fs::create_dir_all(folder.join(".harw/memories/facts"))?;
            harw_home::trust_project(&world.home, folder)?;
        }
        let home = world.home.as_path();
        assert_eq!(trusted_projects(home)?, [project_key(&open)]);
        let (memories, _) = project(home, &project_key(&open))?;
        assert_eq!(memories, open.join(".harw/memories"));
        let Err(error) = project(home, &project_key(&closed)) else {
            return Err("the project was not refused".into());
        };
        assert!(!error.to_string().contains("canary"));

        // Without the registry nothing proves that a project is ordinary.
        world.damage_registry()?;
        assert!(trusted_projects(home)?.is_empty());
        for folder in [&open, &closed] {
            assert!(project(home, &project_key(folder)).is_err());
        }
        Ok(())
    }
}
