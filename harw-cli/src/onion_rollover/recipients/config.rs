//! Public projection of the strict controller configuration. Reading the
//! enrollment state must not require opening the locator signing authority.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Controller {
    pub(crate) version: u16,
    pub(crate) scope: RouteScope,
    pub(crate) recipient_public_key_hex: String,
    pub(crate) authority_public_key_hex: String,
    pub(crate) journal_directory: PathBuf,
    pub(crate) genesis: RouteVersion,
    pub(crate) retained_checkpoint: Option<Digest>,
    #[serde(default)]
    pub(crate) provision: bool,
    #[serde(default)]
    pub(crate) recipients: Vec<Participant>,
    pub(super) authority_directory: PathBuf,
    recovery_directory: Option<PathBuf>,
    operator: Option<Plan>,
    proposal: Option<Proposal>,
    #[serde(default, rename = "reconcile")]
    _reconcile: bool,
    publications: Vec<Storage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Storage {
    locator: String,
    #[serde(rename = "nickname")]
    _nickname: String,
    state: PathBuf,
    cache: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    directory: PathBuf,
    generation: u64,
    state: PathBuf,
    cache: PathBuf,
    nickname: String,
    offer_lifetime_ms: u64,
    drain_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    locator: String,
    offer_lifetime_ms: u64,
    drain_ms: u64,
    #[serde(rename = "commit_on_staged")]
    _commit_on_staged: bool,
    #[serde(default, rename = "retire_unconfirmed")]
    _retire_unconfirmed: bool,
}

impl Participant {
    pub(in crate::onion_rollover) fn storage_paths(&self) -> [&PathBuf; 3] {
        [
            &self.authority_directory,
            &self.journal_directory,
            &self.recovery_directory,
        ]
    }
}

impl Controller {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let invalid = "invalid Client controller configuration";
        if bytes.len() > 128 * 1024 {
            return Err(invalid);
        }
        let result: Self = serde_json::from_slice(bytes).map_err(|_| invalid)?;
        if result.version != VERSION
            || result.scope.plane != RolloverPlane::Client
            || result.scope.service != CLIENT_ONION_SERVICE
            || result.genesis.generation != 1
            || result.publications.is_empty()
            || result.publications.len() > 32
            || result.recipients.len() > LIMIT
            || !result.journal_directory.is_absolute()
            || !result.authority_directory.is_absolute()
            || (!result.provision && result.retained_checkpoint.is_none())
        {
            return Err(invalid);
        }
        let public =
            crate::session_listener::decode_hex(&result.authority_public_key_hex).ok_or(invalid)?;
        result.validate_storage(&public, &result.recipients)?;
        if let Some(candidate) = &result.proposal
            && (!(1..=MAX_OFFER_LIFETIME_MS).contains(&candidate.offer_lifetime_ms)
                || candidate.drain_ms > MAX_OFFER_LIFETIME_MS
                || !result
                    .publications
                    .iter()
                    .any(|entry| entry.locator == candidate.locator))
        {
            return Err(invalid);
        }
        if let Some(plan) = &result.operator {
            if result.proposal.is_some()
                || plan.generation <= 1
                || !(1..=MAX_OFFER_LIFETIME_MS).contains(&plan.offer_lifetime_ms)
                || plan.drain_ms > MAX_OFFER_LIFETIME_MS
                || plan.nickname.is_empty()
                || plan.nickname.len() > 64
                || !plan
                    .nickname
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                || ![&plan.directory, &plan.state, &plan.cache]
                    .iter()
                    .all(|d| d.is_absolute())
                || plan.directory == plan.state
                || plan.directory == plan.cache
                || plan.state == plan.cache
            {
                return Err(invalid);
            }
        }
        Ok(result)
    }

    pub(crate) fn active_generation(&self, active: &RouteVersion, high_water: u64) -> Result<()> {
        if let Some(plan) = &self.operator {
            if plan.generation != active.generation
                && plan.generation != high_water
                && Some(plan.generation) != high_water.checked_add(1)
            {
                return Err(OUT_OF_SYNC);
            }
            if plan.generation == active.generation {
                return Ok(());
            }
        }
        if !self
            .publications
            .iter()
            .any(|entry| entry.locator == active.locator)
        {
            return Err(OUT_OF_SYNC);
        }
        Ok(())
    }

    pub(super) fn validate_storage(&self, public: &[u8], roles: &[Participant]) -> Result<()> {
        validate_storage(
            &self.authority_directory,
            &self.journal_directory,
            public,
            roles,
        )?;
        let mut private = self
            .publications
            .iter()
            .flat_map(|entry| [&entry.state, &entry.cache])
            .collect::<Vec<_>>();
        private.extend(self.recovery_directory.iter());
        if let Some(plan) = &self.operator {
            private.extend([&plan.directory, &plan.state, &plan.cache]);
        }
        for role in roles {
            for path in [
                &role.authority_directory,
                &role.journal_directory,
                &role.recovery_directory,
            ] {
                if private
                    .iter()
                    .any(|dir| path.starts_with(dir) || dir.starts_with(path))
                {
                    return Err("required recipient storage overlaps another publisher");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_reads_the_controller_retirement_choice() -> serde_json::Result<()> {
        let mut raw = serde_json::json!({
            "locator": "candidate",
            "offer_lifetime_ms": 1,
            "drain_ms": 1,
            "commit_on_staged": true,
        });
        assert!(!serde_json::from_value::<Proposal>(raw.clone())?._retire_unconfirmed);
        raw["retire_unconfirmed"] = true.into();
        assert!(serde_json::from_value::<Proposal>(raw.clone())?._retire_unconfirmed);
        raw["retire_unconfirmed_after_ms"] = true.into();
        assert!(serde_json::from_value::<Proposal>(raw).is_err());
        Ok(())
    }
}
