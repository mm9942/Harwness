//! Owner of local memory on a device that hosts no assistant itself. It
//! stands on the node key of this device and on the last assistant definition
//! that a still pinned host confirmed. It has no record and no membership, so
//! nothing that needs one of them works, and it works without a connection.

use harw_types::NodeId;

use super::*;
use crate::attach_cmd::hosted::personal::{
    VerifiedDefinition, VerifiedSelection, verified_selections,
};

/// Also the typed reason that the local service recognizes.
pub(super) const NO_ASSISTANT: &str = "Auf diesem Gerät ist noch keine persönliche UIA bekannt. \
Öffne sie einmal mit bestehender Verbindung und wiederhole den Vorgang.";
const OTHER_DEVICE: &str = "Lokale Speicher gehören nur dem eigenen Gerät. \
Gib mit --device den eigenen Knotennamen an.";
const UNKNOWN: &str = "Diese persönliche UIA ist auf diesem Gerät nicht bekannt. \
Öffne sie einmal mit bestehender Verbindung.";
const AMBIGUOUS: &str = "Mehrere persönliche UIAs sind auf diesem Gerät bekannt. \
Gib ihre exakte ID oder ihre Auswahlkennung an.";
const UNVERIFIED: &str =
    "Die eigene Geräteidentität oder die gespeicherte UIA-Auswahl ist nicht prüfbar.";
const NOT_HERE: &str = "Diese Funktion braucht eine auf diesem Gerät installierte persönliche UIA.";
const NO_PERSONA: &str = "Die Persona dieser UIA liegt nur auf ihrem Host. Frage ohne Persona.";

pub(in super::super) struct DeviceOwner(VerifiedSelection);

/// Same assistant and authority. A newer check or another display name of an
/// unchanged definition does not end work that is under way.
fn same_authority(one: &VerifiedSelection, other: &VerifiedSelection) -> bool {
    let definition = |row: &VerifiedDefinition, next: &VerifiedDefinition| {
        row.instance == next.instance
            && row.host == next.host
            && row.host_key == next.host_key
            && row.definition == next.definition
    };
    one.alias == other.alias
        && one.profile == other.profile
        && one.node == other.node
        && one.key == other.key
        && one.binding == other.binding
        && definition(&one.verified, &other.verified)
}

/// Stable name of one assistant at one host key. Instance IDs alone can
/// repeat between hosts.
pub(super) fn reference(verified: &VerifiedDefinition) -> Result<String, HostError> {
    Ok(digest(&(
        "uia-device-selection/v1",
        &verified.host,
        verified.host_key,
        &verified.instance,
    ))?
    .to_string())
}

impl DeviceOwner {
    pub(in super::super) fn node(&self) -> &NodeId {
        &self.0.node
    }

    pub(in super::super) fn verified(&self) -> &VerifiedDefinition {
        &self.0.verified
    }

    /// The definition is left out on purpose. It changes with every edit at
    /// the host, and each change would leave all conversations of this device
    /// behind under a name that nobody finds. It is part of `confirmation`.
    pub(super) fn namespace(&self, mode: Mode) -> Result<Namespace, HostError> {
        if mode == Mode::Hosted {
            return Err(HostError::Revoked);
        }
        let VerifiedSelection {
            profile,
            node,
            key,
            verified,
            ..
        } = &self.0;
        Ok(Namespace {
            mode,
            id: digest(&(
                "uia-device-memory/v1",
                mode,
                profile,
                node,
                key,
                &verified.host,
                verified.host_key,
                &verified.instance,
            ))?,
            shared: false,
        })
    }

    /// Scope of every approval. One given under another definition, route or
    /// home directory is void.
    fn confirmation(&self, home: &File) -> Result<ContentDigest, HostError> {
        let VerifiedSelection {
            profile,
            node,
            key,
            binding,
            verified,
            ..
        } = &self.0;
        let meta = home.metadata()?;
        digest(&(
            "uia-device-review/v1",
            profile,
            node,
            key,
            &verified.host,
            verified.host_key,
            &verified.instance,
            &verified.definition,
            binding,
            meta.dev(),
            meta.ino(),
        ))
    }
}

/// Everything that works without a record and a membership. The match names
/// every action, so a new one needs a decision here.
fn admit(mode: Mode, action: &Action) -> Result<(), &'static str> {
    if mode == Mode::Hosted || action.discloses() {
        return Err(NOT_HERE);
    }
    let own = |scope: &GrantScope| {
        scope.destination.is_none()
            && match scope.right {
                Right::Read | Right::Write => true,
                Right::Inference
                | Right::Outreach
                | Right::Derive
                | Right::DeviceInference
                | Right::Work => false,
            }
    };
    let allowed = match action {
        Action::Status
        | Action::Inspect(_)
        | Action::Read(_)
        | Action::Search { .. }
        | Action::Select { .. }
        | Action::Forget { .. }
        | Action::Availability { .. }
        | Action::Temporary(_)
        | Action::History { .. }
        | Action::ShowTurn { .. }
        | Action::ForgetTurn { .. }
        | Action::Settings(_)
        | Action::Profile(_)
        | Action::Maintain => true,
        Action::Create { shared, .. } => !shared,
        Action::Write { derived_from, .. } => derived_from.is_none(),
        // Only from the local into the private store of this device.
        Action::Transfer(command) => command.within_device(),
        Action::Grant {
            scope,
            allow_canonical_readership,
            allow_background,
            ..
        } => own(scope) && !allow_canonical_readership && !allow_background,
        Action::Revoke(scope) => own(scope),
        Action::Ask(query) => {
            if query.persona {
                return Err(NO_PERSONA);
            }
            !query.uses_sources()
        }
        Action::Clients(_)
        | Action::Remote(_)
        | Action::Shared(_)
        | Action::Sources
        | Action::Mount(_)
        | Action::Custody(_)
        | Action::Backup(_) => false,
    };
    if allowed { Ok(()) } else { Err(NOT_HERE) }
}

/// Pick by exact instance ID or by `reference`. Never guess between several.
fn select(
    found: Vec<VerifiedSelection>,
    device: &DeviceId,
    requested: Option<&str>,
) -> Result<VerifiedSelection, String> {
    if found.is_empty() {
        return Err(NO_ASSISTANT.into());
    }
    let mut picked: Option<(String, VerifiedSelection)> = None;
    let mut own = false;
    for row in found {
        if row.node.as_str() != device.as_str() {
            continue;
        }
        own = true;
        let name = reference(&row.verified).map_err(|err| err.to_string())?;
        if requested.is_some_and(|wanted| {
            wanted != name && wanted != row.verified.instance.instance_id.as_str()
        }) {
            continue;
        }
        // Several aliases of one host lead to the same store.
        let order = |row: &VerifiedSelection| {
            (
                row.verified.last_verified_unix,
                std::cmp::Reverse(row.alias.clone()),
            )
        };
        match &picked {
            Some((other, _)) if *other != name => return Err(AMBIGUOUS.into()),
            Some((_, best)) if order(best) >= order(&row) => {}
            _ => picked = Some((name, row)),
        }
    }
    match picked {
        Some((_, row)) => Ok(row),
        None if own => Err(UNKNOWN.into()),
        None => Err(OTHER_DEVICE.into()),
    }
}

/// Asks the own key service. For that the node configuration of the active
/// profile is read in every mode, so a broken one also stops a private
/// conversation on a device. No provider is looked up.
///
/// An admission check can run on a worker of a runtime, which must not be
/// blocked by another one, so this has its own thread.
fn known(home: &Path) -> Result<Vec<VerifiedSelection>, String> {
    #[cfg(test)]
    if let Some(rows) = tests::known(home) {
        return Ok(rows);
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| UNVERIFIED.to_owned())?
                    .block_on(verified_selections(home))
            })
            .map_err(|_| UNVERIFIED)?
            .join()
            .map_err(|_| UNVERIFIED)?
    })
}

/// One assistant that this device can hold local memory for.
pub(super) struct Known {
    pub(super) node: NodeId,
    pub(super) reference: String,
    pub(super) verified: VerifiedDefinition,
}

pub(super) fn assistants(home: &Path) -> Result<Vec<Known>, String> {
    let mut rows: Vec<Known> = Vec::new();
    for row in known(home)? {
        let reference = reference(&row.verified).map_err(|err| err.to_string())?;
        match rows.iter_mut().find(|other| other.reference == reference) {
            Some(other) if other.verified.last_verified_unix < row.verified.last_verified_unix => {
                other.verified = row.verified;
            }
            Some(_) => {}
            None => rows.push(Known {
                node: row.node,
                reference,
                verified: row.verified,
            }),
        }
    }
    Ok(rows)
}

/// The opened directories of the active profile.
pub(super) struct Place<'a> {
    pub(super) home: &'a Path,
    pub(super) profile: &'a str,
    pub(super) path: &'a Path,
    pub(super) remote: &'a File,
}

impl Place<'_> {
    /// Whether nothing that the operation stands on has changed since.
    fn current(&self, owner: &DeviceOwner, directory: &File) -> Result<(), HostError> {
        if harw_home::active_profile_name(self.home) != self.profile
            || !same_identity(&open_private(self.home)?, directory)?
            || !same_identity(&open_private(self.path)?, self.remote)?
            || load_profile(self.remote)?.entries().next().is_some()
            || !known(self.home)
                .map_err(|_| HostError::Revoked)?
                .iter()
                .any(|row| same_authority(row, &owner.0))
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(super) fn with_live<T>(
    place: &Place<'_>,
    device: &DeviceId,
    requested: Option<&str>,
    mode: Mode,
    action: &Action,
    run: impl FnOnce(
        &Context<'_>,
        &Namespace,
        ContentDigest,
        &dyn Fn() -> Result<(), HostError>,
    ) -> Result<T, HostError>,
) -> Result<T, String> {
    admit(mode, action)?;
    let selected = select(known(place.home)?, device, requested)?;
    if selected.profile != place.profile {
        return Err(UNVERIFIED.into());
    }
    let owner = DeviceOwner(selected);
    // Never loosened here: a home that others can read holds no such store.
    let directory = open_private(place.home).map_err(|_| STORAGE_ERROR)?;
    let work = || {
        let namespace = owner.namespace(mode)?;
        let confirmation = owner.confirmation(&directory)?;
        let context = Context {
            home: place.home,
            instance: &directory,
            owner: MemoryOwner::Device(&owner),
            identity: Identity::of_device(device.clone(), owner.0.node.clone(), owner.0.key),
            send: None,
            device_grant: None,
            processor: None,
            source_epoch: None,
            now: Timestamp::now(),
        };
        run(&context, &namespace, confirmation, &|| {
            place.current(&owner, &directory)
        })
    };
    work().map_err(|err: HostError| err.to_string())
}

#[cfg(test)]
pub(super) mod tests;
