//! Mount points for the separate functions of the selected assistant. An
//! unavailable function adds no menu row, header text or message row, and its
//! request is refused.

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

pub(super) use approvals::Arguments as ApprovalsArguments;
pub(super) use attachments::State as AttachmentsState;
pub(super) use capabilities::State as CapabilitiesState;
pub(super) use contact::Arguments as ContactArguments;
pub(super) use defense::State as DefenseState;
pub(super) use memory_profile::State as MemoryProfileState;
pub(super) use policy::{Arguments as PolicyArguments, State as PolicyState};
pub(super) use projects::State as ProjectsState;
pub(super) use proposals::{Arguments as ProposalsArguments, State as ProposalsState};
pub(super) use remember::{Arguments as RememberArguments, State as RememberState};
pub(super) use result_decision::Arguments as ResultArguments;
pub(super) use sessions::{Arguments as SessionsArguments, State as SessionsState};
pub(super) use topics::{Arguments as TopicsArguments, State as TopicsState};
pub(crate) use transcript::vault as transcript_vault;
pub(super) use transcript::{
    Arguments as TranscriptArguments, State as TranscriptState, asked, asked_once, copied,
    sweep_elsewhere,
};
pub(super) use watches::{Arguments as WatchesArguments, State as WatchesState};
pub(super) use work_control::{Arguments as WorkArguments, State as WorkControlState};

use std::pin::Pin;

use harw_tui::hosted::personal::slots::{self as tui, Domain};

use super::{Capability, Chat, Command, OptionRow, Report, UNAVAILABLE};

/// Not `Send`: the driver runs inside `block_on`.
type Handled<'a> = Pin<Box<dyn Future<Output = Result<Report, String>> + 'a>>;

/// One mounted function. A slot replaces only the parts it implements.
struct Slot<A> {
    /// Whether the selected host offers this function now.
    available: fn(&Chat) -> bool,
    /// Listed in the access menu. Composer and message functions are not.
    menu: bool,
    /// Short single-line text after the presence line.
    header: fn(&Chat) -> Option<String>,
    /// Selectable rows for one loaded message, by its id.
    message: fn(&Chat, &str) -> Vec<OptionRow>,
    /// Any error retires the current selection.
    run: for<'a> fn(&'a mut Chat, A) -> Handled<'a>,
}

impl<A> Slot<A> {
    const HIDDEN: Self = Self {
        available: |_| false,
        menu: false,
        header: |_| None,
        message: |_, _| Vec::new(),
        run: refuse::<A>,
    };
}

fn refuse<'a, A>(_: &'a mut Chat, _: A) -> Handled<'a> {
    Box::pin(async { Err(UNAVAILABLE.to_owned()) })
}

macro_rules! mount {
    ($($kind:ident: $name:ident),+ $(,)?) => {
        impl Chat {
            fn slot_rows(&self) -> Vec<OptionRow> {
                let mut rows = Vec::new();
                $(if $name::SLOT.menu && self.offers(&$name::SLOT) {
                    rows.push(OptionRow {
                        label: tui::$name::title(self.language).to_owned(),
                        command: Command::Domain(Domain::$kind(tui::$name::Action::Open)),
                        confirmation: None,
                    });
                })+
                rows
            }

            /// Text of every offered function for the presence line.
            pub(super) fn slot_header(&self) -> String {
                let mut header = String::new();
                $(if self.offers(&$name::SLOT)
                    && let Some(text) = ($name::SLOT.header)(self)
                {
                    header.push_str(" · ");
                    header.push_str(&text);
                })+
                header
            }

            fn message_rows(&self, id: &str) -> Vec<OptionRow> {
                let mut rows = Vec::new();
                $(if self.offers(&$name::SLOT) {
                    rows.extend(($name::SLOT.message)(self, id));
                })+
                rows
            }

            pub(super) async fn domain(&mut self, command: Domain) -> Result<Report, String> {
                self.require(Capability::Discover)?;
                match command {
                    $(Domain::$kind(action) if self.offers(&$name::SLOT) => {
                        ($name::SLOT.run)(self, action).await
                    })+
                    _ => Err(UNAVAILABLE.into()),
                }
            }
        }
    };
}

mount! {
    Live: live,
    Notices: notices,
    Approvals: approvals,
    WorkList: work_list,
    WorkControl: work_control,
    Sessions: sessions,
    Policy: policy,
    ChatSettings: chat_settings,
    PersonaEditor: persona_editor,
    LearningControl: learning_control,
    Proposals: proposals,
    Threads: threads,
    Transcript: transcript,
    Attachments: attachments,
    Topics: topics,
    Watches: watches,
    Contact: contact,
    Devices: devices,
    MemoryProfile: memory_profile,
    Remember: remember,
    ResultDecision: result_decision,
    Provisioning: provisioning,
    Teams: teams,
    Defense: defense,
    Projects: projects,
    Capabilities: capabilities,
}

impl Chat {
    /// An older host without a permissions reply offers no function.
    fn offers<A>(&self, slot: &Slot<A>) -> bool {
        self.permissions.is_some() && (slot.available)(self)
    }

    /// The access menu with every offered function at its end.
    pub(super) fn menu(&self) -> Result<Report, String> {
        let mut report = self.access_menu()?;
        report.view.options.extend(self.slot_rows());
        Ok(report)
    }

    /// Adds the rows of offered functions for the messages on display.
    pub(super) fn decorate(&self, report: &mut Report) {
        // These functions find a message only in the main conversation.
        if self.thread().is_some() {
            return;
        }
        place(report, |id| self.message_rows(id));
    }
}

/// With several messages on display each row names its message by number.
fn place(report: &mut Report, rows: impl Fn(&str) -> Vec<OptionRow>) {
    let Some(messages) = report.json["data"]["messages"].as_array() else {
        return;
    };
    for (index, message) in messages.iter().enumerate() {
        let Some(id) = message["id"].as_str() else {
            continue;
        };
        for mut row in rows(id) {
            if messages.len() > 1 {
                row.label = format!("{} · {}", index + 1, row.label);
            }
            report.view.options.push(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::View;
    use super::*;
    use serde_json::{Value, json};

    fn labels(data: Value) -> Vec<String> {
        let mut report = Report {
            view: View::default(),
            json: json!({"data": data}),
            cli_notes: Vec::new(),
        };
        place(&mut report, |id| {
            vec![OptionRow {
                label: format!("row {id}"),
                command: Command::Domain(Domain::Remember(tui::remember::Action::Open)),
                confirmation: None,
            }]
        });
        let options = report.view.options.into_iter();
        options.map(|row| row.label).collect()
    }

    #[test]
    fn message_rows_name_their_message_only_among_several() {
        assert_eq!(labels(json!({"messages":[{"id":"a"}]})), ["row a"]);
        assert_eq!(
            labels(json!({"messages":[{"id":"a"}, {"text":"no id"}, {"id":"b"}]})),
            ["1 · row a", "3 · row b"]
        );
        for data in [Value::Null, json!({}), json!({"messages":[]})] {
            assert!(labels(data).is_empty());
        }
    }
}
