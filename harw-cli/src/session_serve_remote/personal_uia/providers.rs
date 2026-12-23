//! Mount points for the review providers of the personal Assistant. A kind
//! whose file installs nothing stays unavailable and hidden.

mod approvals;
mod automation;
mod capabilities;
mod chat_settings;
mod contact;
mod cooperation;
mod defense;
mod devices;
mod intents;
mod learning_control;
mod notebook2;
mod notices;
mod persona_editor;
mod policy;
mod project;
mod provisioning;
mod result_decision;
mod session_control;
mod threads;
mod topics;
mod watches;
mod work_control;
mod work_list;

use std::{fs::File, path::Path, sync::Arc};

use harw_protocol::{channel::AssistantReview, uia::AssistantInstanceRef};
use harw_session_host::{HostError, SessionHost, uia_catalog::PersonalUiaCatalog};

use super::MountedInstance;
use crate::admin::membership::Registry;

/// Everything a provider may bind while this server mounts.
pub(super) struct Mount<'a> {
    pub(super) host: &'a SessionHost,
    pub(super) home: &'a Path,
    pub(super) profile: &'a Path,
    pub(super) profile_name: &'a str,
    pub(super) remote_dir: &'a Path,
    pub(super) remote: &'a File,
    pub(super) catalog: &'a Arc<PersonalUiaCatalog>,
    pub(super) membership: &'a Arc<Registry>,
    pub(super) instances: &'a [MountedInstance],
    /// Mounted owner of the server protection, if any.
    pub(super) dod_watch: Option<&'a harw_runtime::dod_watch::DodOwnerHandle>,
}

impl Mount<'_> {
    /// Each mounted instance with its pinned private directory.
    pub(super) fn sources(&self) -> impl Iterator<Item = (AssistantInstanceRef, Arc<File>)> {
        self.instances.iter().map(|mounted| {
            (
                mounted.instance.clone(),
                Arc::clone(&mounted.instance_state),
            )
        })
    }
}

type Install = fn(&Mount<'_>) -> Result<(), HostError>;

const PROVIDERS: [(AssistantReview, Install); 23] = [
    (AssistantReview::PersonaEditor, persona_editor::install),
    (AssistantReview::LearningControl, learning_control::install),
    (AssistantReview::ChatSettings, chat_settings::install),
    (AssistantReview::Threads, threads::install),
    (AssistantReview::Intents, intents::install),
    (AssistantReview::Capabilities, capabilities::install),
    (AssistantReview::Provisioning, provisioning::install),
    (AssistantReview::Notices, notices::install),
    (AssistantReview::Approvals, approvals::install),
    (AssistantReview::WorkList, work_list::install),
    (AssistantReview::WorkControl, work_control::install),
    (AssistantReview::Watches, watches::install),
    (AssistantReview::Contact, contact::install),
    (AssistantReview::Policy, policy::install),
    (AssistantReview::Devices, devices::install),
    (AssistantReview::Notebook2, notebook2::install),
    (AssistantReview::Automation, automation::install),
    (AssistantReview::Topics, topics::install),
    (AssistantReview::ResultDecision, result_decision::install),
    (AssistantReview::Cooperation, cooperation::install),
    (AssistantReview::Defense, defense::install),
    (AssistantReview::SessionControl, session_control::install),
    (AssistantReview::Project, project::install),
];

/// One failed provider leaves only its own kind unavailable.
pub(super) fn install(mount: &Mount<'_>) {
    for (kind, install) in PROVIDERS {
        if install(mount).is_err() {
            tracing::warn!(
                feature = kind.feature(),
                "Personal UIA review could not be mounted"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_review_kind_has_exactly_one_mount_point() {
        // `mount_services` installs these kinds itself.
        let elsewhere = [
            AssistantReview::Learning,
            AssistantReview::Memory,
            AssistantReview::Planning,
            AssistantReview::Outreach,
            AssistantReview::Scheduling,
        ];
        for kind in AssistantReview::ALL {
            let mounts = PROVIDERS
                .iter()
                .map(|(row, _)| *row)
                .chain(elsewhere)
                .filter(|row| *row == kind)
                .count();
            assert_eq!(mounts, 1, "{kind:?}");
        }
    }
}
