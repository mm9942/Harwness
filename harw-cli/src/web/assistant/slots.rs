//! Mount points for the separate functions of the selected assistant. An
//! unavailable function is neither listed nor dispatched, and only its own
//! slot reads the operation.

mod approvals;
mod attachments;
mod capabilities;
mod chat_settings;
mod contact;
mod defense;
mod devices;
mod learning_control;
mod live;
mod memory_profile;
mod notices;
mod persona_editor;
mod policy;
mod projects;
mod proposals;
mod provisioning;
mod remember;
mod result_decision;
mod sessions;
mod teams;
mod threads;
mod topics;
mod transcript;
mod watches;
mod work_control;
mod work_list;

pub(super) use attachments::State as AttachmentsState;
pub(super) use capabilities::State as CapabilitiesState;
pub(super) use defense::State as DefenseState;
pub(super) use proposals::State as ProposalsState;
pub(super) use provisioning::State as ProvisioningState;
pub(super) use remember::State as RememberState;
pub(super) use result_decision::State as ResultDecisionState;
pub(super) use sessions::State as SessionsState;
pub(super) use teams::State as TeamsState;
pub(super) use work_control::State as WorkControlState;

use std::{path::Path, pin::Pin};

use harw_web::assistant::AssistantDomain;
use serde_json::Value;

use super::{BrowserAccess, Failure, Result, Session};

type Handled<'a> = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;

/// One mounted function. A slot replaces only the parts it implements.
struct Slot {
    /// Whether the selected host offers this function now.
    available: fn(&Session) -> bool,
    /// Whether this operation needs a fresh code from the enrolled device.
    needs_device: fn(&Value) -> bool,
    /// Parses its own operation strictly and rechecks its grant. A host
    /// without the function is `Unsupported`: `Denied` ends the login.
    run: for<'a> fn(&'a mut Session, &'a Path, &'a BrowserAccess, Value) -> Handled<'a>,
}

impl Slot {
    const HIDDEN: Self = Self {
        available: |_| false,
        needs_device: |_| false,
        run: refuse,
    };
}

fn refuse<'a>(_: &'a mut Session, _: &'a Path, _: &'a BrowserAccess, _: Value) -> Handled<'a> {
    Box::pin(async { Err(Failure::Unsupported) })
}

fn slot(domain: AssistantDomain) -> Slot {
    match domain {
        AssistantDomain::Live => live::SLOT,
        AssistantDomain::Notices => notices::SLOT,
        AssistantDomain::Approvals => approvals::SLOT,
        AssistantDomain::WorkList => work_list::SLOT,
        AssistantDomain::WorkControl => work_control::SLOT,
        AssistantDomain::Sessions => sessions::SLOT,
        AssistantDomain::Policy => policy::SLOT,
        AssistantDomain::ChatSettings => chat_settings::SLOT,
        AssistantDomain::PersonaEditor => persona_editor::SLOT,
        AssistantDomain::LearningControl => learning_control::SLOT,
        AssistantDomain::Proposals => proposals::SLOT,
        AssistantDomain::Threads => threads::SLOT,
        AssistantDomain::Transcript => transcript::SLOT,
        AssistantDomain::Attachments => attachments::SLOT,
        AssistantDomain::Topics => topics::SLOT,
        AssistantDomain::Watches => watches::SLOT,
        AssistantDomain::Contact => contact::SLOT,
        AssistantDomain::Devices => devices::SLOT,
        AssistantDomain::MemoryProfile => memory_profile::SLOT,
        AssistantDomain::Remember => remember::SLOT,
        AssistantDomain::ResultDecision => result_decision::SLOT,
        AssistantDomain::Provisioning => provisioning::SLOT,
        AssistantDomain::Teams => teams::SLOT,
        AssistantDomain::Defense => defense::SLOT,
        AssistantDomain::Projects => projects::SLOT,
        AssistantDomain::Capabilities => capabilities::SLOT,
    }
}

pub(super) fn needs_device(domain: AssistantDomain, operation: &Value) -> bool {
    (slot(domain).needs_device)(operation)
}

impl Session {
    /// An older host without a permissions reply offers no function.
    pub(super) fn offers(&self, domain: AssistantDomain) -> bool {
        self.selected.is_some() && self.permissions.is_some() && (slot(domain).available)(self)
    }

    pub(super) fn domains(&self) -> Vec<AssistantDomain> {
        AssistantDomain::ALL
            .into_iter()
            .filter(|domain| self.offers(*domain))
            .collect()
    }

    /// The permissions may just have been refreshed, so check the offer again.
    pub(super) async fn domain(
        &mut self,
        home: &Path,
        access: &BrowserAccess,
        domain: AssistantDomain,
        operation: Value,
    ) -> Result<Value> {
        if !self.offers(domain) {
            return Err(Failure::Unsupported);
        }
        if domain != AssistantDomain::Threads {
            return (slot(domain).run)(self, home, access, operation).await;
        }
        // The thread list knows no projects and would close one on display. A
        // page that was loaded again learns of the project from the history.
        let project = self.chat.leave_project();
        let reads = operation.get("op").and_then(Value::as_str) == Some("open");
        let reply = (slot(domain).run)(self, home, access, operation).await;
        if reads && project.is_some() {
            self.chat.enter(project);
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hidden_function_never_accepts_a_device_code() {
        for operation in [json!({"op":"open"}), json!({"op":"apply"}), Value::Null] {
            assert!(!(Slot::HIDDEN.needs_device)(&operation));
        }
    }
}
