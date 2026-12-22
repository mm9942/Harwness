use super::*;
use harw_node_listener::RegistryIdentityMapper;
use harw_node_transport::node_key_fingerprint;
use harw_types::NodeId;

const ROSTER: &str = "required-recipients-v1.json";
const CHANGED: &str = "required rollover recipients differ from the locally approved roster";
const DENIED: &str = "rollover recipient membership, pin or policy changed";

/// Kept separately from the editable controller configuration. A stale
/// single-recipient configuration cannot silently drop required participants.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Roster {
    version: u16,
    primary: Digest,
    pub(super) revision: u64,
    remote: PathBuf,
    principals: Vec<Digest>,
    required: Vec<Digest>,
}

pub(in crate::onion_rollover) struct Authorization {
    roster: Roster,
    scopes: Vec<RouteScope>,
    controller: PrivateDirectory,
    remote: PrivateDirectory,
}

impl Authorization {
    pub(super) fn restore(
        primary: &Journal,
        config: &[Participant],
        verifier: &dyn NodeVerifier,
    ) -> Result<Option<Self>> {
        let directory = primary.directory();
        let roster = roster(directory)?;
        if config.is_empty() {
            if roster.is_some() || directory.file(wal::NAME)?.is_some() {
                return Err(CHANGED);
            }
            return Ok(None);
        }
        let roster = roster.ok_or(CHANGED)?;
        let pins = verifier.sealed_peer_verifier().ok_or(DENIED)?;
        for role in config {
            let node = NodeId::try_from_str(&role.scope.recipient_node).map_err(|_| DENIED)?;
            let key = crate::session_listener::decode_hex(&role.recipient_public_key_hex)
                .ok_or(DENIED)?;
            if node_key_fingerprint(&key) != Some(role.scope.recipient_fingerprint)
                || !pins.matches_pin(&node, &key)
            {
                return Err(DENIED);
            }
        }
        validate_roles(primary.scope(), primary.anchor()?, config, &roster)?;
        let result = Self {
            scopes: scopes(primary.scope(), config),
            controller: directory.duplicate()?,
            remote: PrivateDirectory::open(&roster.remote)?,
            roster,
        };
        let _guard = result.current()?;
        Ok(Some(result))
    }

    pub(super) fn require_remote(&self, path: &Path) -> Result<()> {
        self.remote.still_owned()?;
        if path != self.roster.remote {
            return Err(CHANGED);
        }
        Ok(())
    }

    pub(super) fn revision(&self) -> u64 {
        self.roster.revision
    }

    pub(super) fn current(&self) -> Result<(File, File)> {
        self.controller.still_owned()?;
        self.remote.still_owned()?;
        let (locks, revision, principals) = policy(&self.remote, &self.scopes)?;
        if self.controller.file("controller-v1.withdrawn")?.is_some()
            || roster(&self.controller)?.as_ref() != Some(&self.roster)
            || revision != self.roster.revision
            || principals != self.roster.principals
        {
            return Err(DENIED);
        }
        Ok(locks)
    }
}

fn scopes(primary: &RouteScope, config: &[Participant]) -> Vec<RouteScope> {
    std::iter::once(primary.clone())
        .chain(config.iter().map(|role| role.scope.clone()))
        .collect()
}

fn validate_roles(
    primary: &RouteScope,
    anchor: Digest,
    config: &[Participant],
    roster: &Roster,
) -> Result<()> {
    if config.is_empty()
        || config.len() > LIMIT
        || roster.version != VERSION
        || roster.primary != anchor
        || config.len() != roster.required.len()
        || roster.principals.len() != config.len() + 1
        || roster.revision < primary.policy_revision
    {
        return Err(CHANGED);
    }
    let mut previous = vec![primary];
    for (role, approved) in config.iter().zip(&roster.required) {
        let scope = &role.scope;
        if scope.deployment != primary.deployment
            || scope.node != primary.node
            || scope.service != CLIENT_ONION_SERVICE
            || scope.plane != RolloverPlane::Client
            || scope.tenant != primary.tenant
            || scope.transport_fingerprint != primary.transport_fingerprint
            || scope.policy_revision > roster.revision
            || previous.iter().any(|other| {
                other.recipient_fingerprint == scope.recipient_fingerprint
                    || other.recipient_node == scope.recipient_node
            })
            || role.identity()? != *approved
        {
            return Err(CHANGED);
        }
        previous.push(scope);
    }
    Ok(())
}

pub(super) fn verify_enrollment(
    directory: &PrivateDirectory,
    remote: &Path,
    primary: &RouteScope,
    anchor: Digest,
    config: &[Participant],
) -> Result<()> {
    if directory.file(wal::NAME)?.is_some() || directory.file("controller-v1.withdrawn")?.is_some()
    {
        return Err(CHANGED);
    }
    match roster(directory)? {
        None if config.is_empty() => Ok(()),
        Some(roster) if roster.remote == remote => {
            validate_roles(primary, anchor, config, &roster)?;
            let remote = PrivateDirectory::open(remote)?;
            let (_locks, revision, principals) = policy(&remote, &scopes(primary, config))?;
            if revision != roster.revision || principals != roster.principals {
                return Err(DENIED);
            }
            Ok(())
        }
        _ => Err(CHANGED),
    }
}

fn roster(directory: &PrivateDirectory) -> Result<Option<Roster>> {
    super::wal::read(directory, ROSTER, 8192)
}

fn policy(
    remote: &PrivateDirectory,
    scopes: &[RouteScope],
) -> Result<((File, File), u64, Vec<Digest>)> {
    if scopes.is_empty() || scopes.len() > LIMIT + 1 {
        return Err(DENIED);
    }
    let lock = RegistryIdentityMapper::new(&remote.path)
        .try_lock_human_policy()
        .map_err(|_| DENIED)?;
    remote.still_owned()?;
    let inode = |file: &File| {
        file.metadata()
            .map(|m| (m.dev(), m.ino()))
            .map_err(|_| DENIED)
    };
    if inode(&lock)? != inode(&remote.dir)? {
        return Err(DENIED);
    }
    let registry =
        crate::admin::membership::Registry::open(remote.path.clone()).map_err(|_| DENIED)?;
    let names = scopes
        .iter()
        .map(|scope| scope.recipient_node.as_str())
        .collect::<Vec<_>>();
    let (reader, revision, rows) = registry.rollover_memberships(&names).map_err(|_| DENIED)?;
    let mut principals = Vec::new();
    for (scope, (member, record)) in scopes.iter().zip(rows) {
        if scope.tenant != member.tenant.as_str()
            || scope.recipient_node != member.node.as_str()
            || scope.recipient_fingerprint != member.key_fingerprint
            || scope.enrollment_revision != member.issued_revision
        {
            return Err(DENIED);
        }
        let bytes = serde_json::to_vec(&(
            "harw:required-recipient:v1",
            member.tenant,
            member.user_id,
            member.node,
            member.device,
            member.key_fingerprint,
            member.issued_revision,
            record.tier,
            record.approve_optin,
        ))
        .map_err(|_| DENIED)?;
        principals.push(digest(&bytes));
    }
    remote.still_owned()?;
    Ok(((lock, reader), revision, principals))
}

impl Roster {
    /// Adding a member can raise the reviewed registry revision. All existing
    /// signed scopes and their original authority bindings must stay unchanged.
    pub(super) fn proposed(
        directory: &PrivateDirectory,
        remote: &PrivateDirectory,
        primary: &RouteScope,
        anchor: Digest,
        desired: &[Participant],
    ) -> Result<(Self, (File, File))> {
        let (locks, revision, principals) = policy(remote, &scopes(primary, desired))?;
        let roster = Self {
            version: VERSION,
            primary: anchor,
            revision,
            remote: remote.path.clone(),
            principals,
            required: desired
                .iter()
                .map(Participant::identity)
                .collect::<Result<_>>()?,
        };
        validate_roles(primary, anchor, desired, &roster)?;
        if desired
            .last()
            .is_none_or(|role| role.scope.policy_revision != revision)
        {
            return Err(DENIED);
        }
        let previous = self::roster(directory)?;
        match previous {
            Some(previous) if previous == roster => {}
            Some(previous)
                if previous.remote == roster.remote
                    && previous.primary == anchor
                    && previous.version == VERSION
                    && previous.revision <= revision
                    && previous.required.len() + 1 == roster.required.len()
                    && previous.principals.len() + 1 == roster.principals.len()
                    && roster.required.starts_with(&previous.required)
                    && roster.principals.starts_with(&previous.principals) => {}
            None if desired.len() == 1 => {}
            _ => return Err(CHANGED),
        }
        Ok((roster, locks))
    }

    /// Unrelated membership changes can advance the policy revision while
    /// every originally approved participant is unchanged. Never adopt a
    /// replacement enrollment, new role, modified policy or recipient here.
    pub(super) fn refresh(
        directory: &PrivateDirectory,
        remote: &PrivateDirectory,
        primary: &RouteScope,
        anchor: Digest,
        desired: &[Participant],
    ) -> Result<(u64, Self, (File, File))> {
        let mut current = roster(directory)?.ok_or(CHANGED)?;
        if current.remote != remote.path || directory.file("controller-v1.withdrawn")?.is_some() {
            return Err(CHANGED);
        }
        validate_roles(primary, anchor, desired, &current)?;
        let (locks, revision, principals) = policy(remote, &scopes(primary, desired))?;
        let previous = current.revision;
        if previous > revision || current.principals != principals {
            return Err(DENIED);
        }
        current.revision = revision;
        Ok((previous, current, locks))
    }

    pub(super) fn install(&self, directory: &PrivateDirectory) -> Result<()> {
        wal::write(directory, ROSTER, self)
    }
}
