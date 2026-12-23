//! Separately mounted functions of the selected assistant. Each module holds
//! the typed inputs and the name of one function. The driver decides whether
//! the function is offered at all.

pub mod approvals;
pub mod attachments;
pub mod capabilities;
pub mod chat_settings;
pub mod contact;
pub mod defense;
pub mod devices;
pub mod learning_control;
pub mod live;
pub mod memory_profile;
pub mod notices;
pub mod persona_editor;
pub mod policy;
pub mod projects;
pub mod proposals;
pub mod provisioning;
pub mod remember;
pub mod result_decision;
pub mod sessions;
pub mod teams;
pub mod threads;
pub mod topics;
pub mod transcript;
pub mod watches;
pub mod work_control;
pub mod work_list;

/// Input for exactly one mounted function.
#[derive(Clone)]
pub enum Domain {
    Live(live::Action),
    Notices(notices::Action),
    Approvals(approvals::Action),
    WorkList(work_list::Action),
    WorkControl(work_control::Action),
    Sessions(sessions::Action),
    Policy(policy::Action),
    ChatSettings(chat_settings::Action),
    PersonaEditor(persona_editor::Action),
    LearningControl(learning_control::Action),
    Proposals(proposals::Action),
    Threads(threads::Action),
    Transcript(transcript::Action),
    Attachments(attachments::Action),
    Topics(topics::Action),
    Watches(watches::Action),
    Contact(contact::Action),
    Devices(devices::Action),
    MemoryProfile(memory_profile::Action),
    Remember(remember::Action),
    ResultDecision(result_decision::Action),
    Provisioning(provisioning::Action),
    Teams(teams::Action),
    Defense(defense::Action),
    Projects(projects::Action),
    Capabilities(capabilities::Action),
}

#[cfg(test)]
mod tests {
    use super::super::{Command, OptionRow, Screen, View};
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use harw_config::UiLanguage;

    fn open_notices() -> Command {
        Command::Domain(Domain::Notices(notices::Action::Open))
    }

    #[test]
    fn an_offered_function_returns_its_own_typed_request() {
        let mut screen = Screen::default();
        screen.show(Ok(View {
            assistant: Some("Sol".into()),
            options: vec![OptionRow {
                label: notices::title(UiLanguage::English).into(),
                command: open_notices(),
                confirmation: None,
            }],
            ..View::default()
        }));
        let request = screen.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            request,
            Some(Command::Domain(Domain::Notices(notices::Action::Open)))
        ));
    }

    #[test]
    fn a_function_request_keeps_the_name_of_the_same_assistant() {
        let (sender, _requests) = tokio::sync::mpsc::channel(1);
        let mut screen = Screen::default();
        screen.show(Ok(View {
            assistant: Some("Sol".into()),
            ..View::default()
        }));
        assert!(screen.request(open_notices(), &sender).is_ok());
        assert_eq!(screen.assistant.as_deref(), Some("Sol"));
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_function_name_is_translated() {
        let titles = [
            live::title,
            notices::title,
            approvals::title,
            work_list::title,
            work_control::title,
            sessions::title,
            policy::title,
            chat_settings::title,
            persona_editor::title,
            learning_control::title,
            proposals::title,
            threads::title,
            transcript::title,
            attachments::title,
            topics::title,
            watches::title,
            contact::title,
            devices::title,
            memory_profile::title,
            remember::title,
            result_decision::title,
            provisioning::title,
            teams::title,
            defense::title,
            projects::title,
            capabilities::title,
        ];
        for title in titles {
            assert_ne!(title(UiLanguage::English), title(UiLanguage::Japanese));
        }
    }
}
