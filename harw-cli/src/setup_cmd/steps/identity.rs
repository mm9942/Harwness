//! Create the fixed Client Onion identity once. Nothing is published, and an
//! existing identity is only ever read here.

use std::fs::File;

use crate::setup_cmd::{
    flow::{Change, Effect, Evidence, NO_IDENTIFIERS, PlanArgs, StepAdapter, private_home},
    journal::{Journal, Phase, Receipt},
    local::Site,
};

use super::HOSTED;

const NATIVE: &str = "harw admin onion-client-identity provision";

pub(in crate::setup_cmd) struct OnionIdentityStep;

impl StepAdapter for OnionIdentityStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        hosted::prepare(site, private_home(root)?)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(async move { hosted::provision(site, args, receipt, deadline) })
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        _args: &PlanArgs,
        _receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(hosted::present(site, root).then_some(Evidence::OnionIdentityReady))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::OnionIdentityReady)
                | (Phase::Blocked, Evidence::NotApplied)
        )
    }

    fn unsupported(&self) -> Option<&'static str> {
        (!HOSTED).then_some(NATIVE)
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
mod hosted {
    use std::{
        io::ErrorKind,
        os::fd::AsFd as _,
        path::{Path, PathBuf},
    };

    use harw_config::ResolvedConfig;
    use harw_types::ContentDigest;
    use serde_json::json;

    use super::*;
    use crate::{
        admin::{client_authority, enroll::client_locator_dir},
        onion_identity::{
            backup_dir,
            client::{self, Operation, Service},
            public_locator,
            publication_fence::ClientPublicationFence,
        },
        session_serve_remote::remote_state_dir,
        setup_cmd::{
            flow::exact,
            local::{STORAGE, digest},
            steps::{off_runtime, settle},
        },
    };

    const CONFIGURE: &str = "Onion-Zugang im Profil unvollständig. [session_listener] enabled, onion und node_id sowie [infrastructure] prüfen.";
    const EXISTING: &str = "Vorhandene oder verwaltete Onion-Daten gefunden. Mit harw admin onion-client-identity ausdrücklich prüfen.";
    const REMOTE: &str = "Geräteverzeichnis fehlt. Das Gateway zuerst einmal starten oder harw admin onion-client-identity provision verwenden.";

    fn locate(site: &Site, root: &File) -> Result<(String, ResolvedConfig, PathBuf), String> {
        let document = site.document(root)?;
        let config = site.resolve(&document)?;
        let listener = &config.harness.session_listener;
        if !listener.enabled || !listener.onion || config.infrastructure.is_none() {
            return Err(CONFIGURE.into());
        }
        let node = listener.node_id.clone().ok_or(CONFIGURE)?;
        let dir = client_locator_dir(&site.home, &config).map_err(|_| CONFIGURE)?;
        Ok((node, config, dir))
    }

    // Entry names only, sorted. No key, custody or lock file is opened.
    fn entries(dir: &Path) -> Result<Option<Vec<Vec<u8>>>, String> {
        let dir = match harw_fsutil::open_dir_nofollow(dir) {
            Ok(dir) => dir,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(STORAGE.into()),
        };
        let mut names: Vec<_> = harw_fsutil::read_dir_names(dir.as_fd())
            .map_err(|_| STORAGE)?
            .into_iter()
            .map(|name| name.into_encoded_bytes())
            .collect();
        names.sort();
        Ok(Some(names))
    }

    // The same condition under which the native command provisions.
    fn blank(dir: &Path, live: &[Vec<u8>], backup: &[Vec<u8>]) -> Result<bool, String> {
        let known = live
            .iter()
            .all(|name| matches!(name.as_slice(), b"identity.lock" | b"state" | b"cache"));
        if !known || !backup.is_empty() {
            return Ok(false);
        }
        for name in ["state", "cache"] {
            if entries(&dir.join(name))?.is_some_and(|names| !names.is_empty()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn prepare(site: &Site, root: &File) -> Result<Change, String> {
        let (node, _, dir) = locate(site, root)?;
        let remote = remote_state_dir(&site.home).map_err(|_| REMOTE)?;
        // A managed rollover keeps its own signed record of the address.
        if ClientPublicationFence::retained(&remote)
            .map_err(|_| REMOTE)?
            .is_some()
        {
            return Err(EXISTING.into());
        }
        let locator = public_locator(&dir)
            .map_err(|_| EXISTING)?
            .map(|locator| ContentDigest::of(locator.as_bytes()));
        let live = entries(&dir)?;
        let backup = entries(&backup_dir(&dir))?;
        if locator.is_none()
            && !blank(
                &dir,
                live.as_deref().unwrap_or_default(),
                backup.as_deref().unwrap_or_default(),
            )?
        {
            return Err(EXISTING.into());
        }
        Ok(Change {
            before: digest(&(
                site.revision(root, &site.document(root)?)?,
                &node,
                live,
                backup,
                locator,
            ))?,
            after: Some(digest(&(
                "harw.setup.onion-identity/v1",
                site.scope,
                "locator_present",
            ))?),
            satisfied: locator.is_some(),
            preview: json!({
                "operation":"provision_client_onion_identity", "node":node, "locator":locator,
                "exports_key":false, "publishes":false, "rotates":false,
                "local_authhub_public_key_lookup":locator.is_none(),
                "native_command":NATIVE,
            }),
        })
    }

    pub(super) fn present(site: &Site, root: &File) -> bool {
        locate(site, root)
            .and_then(|(_, _, dir)| public_locator(&dir))
            .is_ok_and(|locator| locator.is_some())
    }

    pub(super) fn provision(
        site: &Site,
        args: &PlanArgs,
        receipt: &Receipt,
        deadline: i64,
    ) -> Result<Evidence, String> {
        let review = &receipt.review;
        let attempt = off_runtime(|| {
            exact(site, args, review, deadline)?;
            if review.satisfied {
                return Ok(());
            }
            let (_, config, dir) = locate(site, &site.require_root()?)?;
            // A running gateway holds this lease and the identity itself.
            let _fence = ClientPublicationFence::legacy(&remote_state_dir(&site.home)?)?;
            let authority = client_authority(&config)?;
            exact(site, args, review, deadline)?;
            // From here on a failure may leave new directories or custody
            // behind. Only the independent read may call that a success.
            let _outcome = client::prepare(
                &site.home,
                &dir,
                &authority,
                Service::Client,
                Operation::Provision,
            )
            .map(drop);
            Ok(())
        });
        settle(site, args, receipt, attempt)
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
mod hosted {
    use super::*;
    use crate::setup_cmd::steps::UNSUPPORTED;

    pub(super) fn prepare(_: &Site, _: &File) -> Result<Change, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) fn present(_: &Site, _: &File) -> bool {
        false
    }

    pub(super) fn provision(
        _: &Site,
        _: &PlanArgs,
        _: &Receipt,
        _: i64,
    ) -> Result<Evidence, String> {
        Err(UNSUPPORTED.into())
    }
}
