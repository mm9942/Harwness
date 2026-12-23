//! Assignments for the tests of this directory.

use std::{fs::File, num::NonZeroU64};

use harw_protocol::uia::{
    AssistantDefenseContact, AssistantDefensePolicy, AssistantDefenseScope, AssistantInstanceId,
    DefinitionRef,
};
use harw_session_host::{membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, HostId, ImpactSeverity, NodeId, SessionId};

use super::{HostError, Installation, Locked, Principal, Result, State, Terms, read};

type TestResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(in crate::personal_uia_defense) fn principal(
    instance: &str,
    rule: &str,
) -> TestResult<Principal> {
    let mut principal = crate::personal_uia_defense::tests::principal()?;
    principal.assistant.key.instance_id = AssistantInstanceId::parse(instance)?;
    principal.rule = rule.to_owned();
    Ok(principal)
}

/// An active catalog record of `assistant-a`, as [`principal`] names it.
pub(in crate::personal_uia_defense) fn record() -> TestResult<PersonalUiaRecord> {
    let assistant = principal("assistant-a", "exec")?.assistant;
    Ok(PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: assistant.key,
        coordinator_node: assistant.coordinator.node,
        coordinator_key: assistant.coordinator.key_fingerprint,
        canonical_session: SessionId::try_from_str("session")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".to_owned(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    })
}

/// The enrolled device of the same owner.
pub(in crate::personal_uia_defense) fn member() -> TestResult<VerifiedUserMembership> {
    let principal = principal("assistant-a", "exec")?;
    let scope = principal.assistant.key.scope;
    Ok(VerifiedUserMembership {
        user_id: scope.user_id,
        tenant: scope.tenant,
        device: principal.device,
        node: NodeId::try_from_str("phone")?,
        key_fingerprint: [17; 32],
        issued_revision: 3,
    })
}

pub(in crate::personal_uia_defense) fn source() -> TestResult<Installation> {
    Ok(Installation {
        host: HostId::try_from_str("host")?,
        identity: (1, 2),
        dispatcher: "00000000-0000-4000-8000-000000000003".into(),
    })
}

pub(in crate::personal_uia_defense) fn policy() -> AssistantDefensePolicy {
    AssistantDefensePolicy {
        cadence_secs: 300,
        max_runs: 2,
        max_tokens: 1000,
        concurrency: 1,
        contact: AssistantDefenseContact {
            quiet: None,
            min_interval_secs: 600,
            severity_floor: ImpactSeverity::Medium,
        },
        retain_secs: None,
    }
}

pub(in crate::personal_uia_defense) fn terms(
    rules: &[&str],
    classes: &[&str],
) -> TestResult<Terms> {
    let owned = |rows: &[&str]| rows.iter().map(|row| (*row).to_owned()).collect();
    let scope = AssistantDefenseScope {
        rules: owned(rules),
        classes: owned(classes),
        sources: Vec::new(),
    };
    Ok(Terms::new(scope, policy())?)
}

/// An assigned state in memory, without duties.
pub(in crate::personal_uia_defense) fn assigned(
    principal: &Principal,
    terms: Option<Terms>,
    expires_unix: i64,
) -> TestResult<State> {
    Ok(State::empty().assigned(principal, source()?, terms, expires_unix)?)
}

/// The same with the original refusal.
pub(in crate::personal_uia_defense) fn prepared(
    principal: &Principal,
    terms: &Terms,
    expires_unix: i64,
) -> Result<State> {
    let source = source().map_err(|_| HostError::Revoked)?;
    State::empty().assigned(principal, source, Some(terms.clone()), expires_unix)
}

pub(in crate::personal_uia_defense) fn prepare<'a>(
    directory: &'a File,
    principal: &Principal,
    terms: Option<Terms>,
    expires_unix: i64,
) -> TestResult<(Locked<'a>, State)> {
    let name = principal.slot()?;
    let current = read(directory, &name)?;
    let next = current.assigned(principal, source()?, terms, expires_unix)?;
    let rule = principal.rule.clone();
    Ok((
        Locked::at(directory, principal.clone(), current, name, rule),
        next,
    ))
}

pub(in crate::personal_uia_defense) fn put(
    directory: &File,
    principal: &Principal,
    terms: Option<Terms>,
    expires_unix: i64,
) -> TestResult<State> {
    let (locked, next) = prepare(directory, principal, terms, expires_unix)?;
    locked.store(&next)?;
    Ok(next)
}

pub(in crate::personal_uia_defense) fn revision(value: u64) -> TestResult<NonZeroU64> {
    Ok(NonZeroU64::new(value).ok_or("revision")?)
}
