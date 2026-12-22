//! Mount points for the separate functions of the selected assistant. An
//! unavailable function is not reported to the app.

mod approvals;
mod attachments;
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
mod proposals;
mod provisioning;
mod remember;
mod result_decision;
mod teams;
mod threads;
mod topics;
mod transcript;
mod watches;
mod work_control;
mod work_list;

use super::MobilePersonalUiaVisit;

/// One separately mounted function of an assistant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFunction {
    Live,
    Notices,
    Approvals,
    WorkList,
    WorkControl,
    Policy,
    ChatSettings,
    PersonaEditor,
    LearningControl,
    Proposals,
    Threads,
    Transcript,
    Attachments,
    Topics,
    Watches,
    Contact,
    Devices,
    MemoryProfile,
    Remember,
    ResultDecision,
    Provisioning,
    Teams,
    Defense,
}

/// Whether the selected host offers this function now. Local state only.
type Available = fn(&MobilePersonalUiaVisit) -> bool;

/// Every function once, in the order the app shows them.
const FUNCTIONS: [(MobilePersonalUiaFunction, Available); 23] = [
    (MobilePersonalUiaFunction::Live, live::available),
    (MobilePersonalUiaFunction::Notices, notices::available),
    (MobilePersonalUiaFunction::Approvals, approvals::available),
    (MobilePersonalUiaFunction::WorkList, work_list::available),
    (
        MobilePersonalUiaFunction::WorkControl,
        work_control::available,
    ),
    (MobilePersonalUiaFunction::Policy, policy::available),
    (
        MobilePersonalUiaFunction::ChatSettings,
        chat_settings::available,
    ),
    (
        MobilePersonalUiaFunction::PersonaEditor,
        persona_editor::available,
    ),
    (
        MobilePersonalUiaFunction::LearningControl,
        learning_control::available,
    ),
    (MobilePersonalUiaFunction::Proposals, proposals::available),
    (MobilePersonalUiaFunction::Threads, threads::available),
    (MobilePersonalUiaFunction::Transcript, transcript::available),
    (
        MobilePersonalUiaFunction::Attachments,
        attachments::available,
    ),
    (MobilePersonalUiaFunction::Topics, topics::available),
    (MobilePersonalUiaFunction::Watches, watches::available),
    (MobilePersonalUiaFunction::Contact, contact::available),
    (MobilePersonalUiaFunction::Devices, devices::available),
    (
        MobilePersonalUiaFunction::MemoryProfile,
        memory_profile::available,
    ),
    (MobilePersonalUiaFunction::Remember, remember::available),
    (
        MobilePersonalUiaFunction::ResultDecision,
        result_decision::available,
    ),
    (
        MobilePersonalUiaFunction::Provisioning,
        provisioning::available,
    ),
    (MobilePersonalUiaFunction::Teams, teams::available),
    (MobilePersonalUiaFunction::Defense, defense::available),
];

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Functions the selected coordinator offers on this visit now. A retired
    /// visit offers none. This reads local state only, never the network.
    pub fn offered_functions(&self) -> Vec<MobilePersonalUiaFunction> {
        if self.presentation().is_none() {
            return Vec::new();
        }
        FUNCTIONS
            .iter()
            .filter(|(_, available)| available(self))
            .map(|(function, _)| *function)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_function_has_its_own_row_in_display_order() {
        assert!(
            FUNCTIONS
                .iter()
                .enumerate()
                .all(|(index, (function, _))| *function as usize == index)
        );
    }
}
