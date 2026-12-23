//! What the dialog shows: options, texts and results in the chosen language.
//!
//! Names from the host are cleaned by [`ChoiceDialog`], which draws every line.

use super::*;
use crate::i18n::{tr_args_for, tr_for};
use crate::sanitize::sanitize_inline;

/// Marks the end of a text that is being typed.
const CARET: &str = "▏";

/// Starts a new, empty memory after a deletion. No host has a request for it.
const RESTART_COMMAND: &str = "harw project new --own-memory";

/// The parts of one step.
struct Page {
    title: String,
    prompt: String,
    details: Vec<String>,
    options: Vec<(Pick, String)>,
    footer: String,
}

fn say(language: UiLanguage, key: &str, english: &'static str) -> String {
    tr_for(language, key, english).to_owned()
}

impl ProjectDialog {
    pub(super) fn present(&self) -> (ChoiceDialog, Vec<Pick>) {
        let language = self.language;
        let page = match &self.stage {
            Stage::Loading(_) if self.is_local() => self.waiting(say(
                language,
                "project_memory.local_loading",
                "Reading on this computer…",
            )),
            Stage::Loading(_) => self.waiting(say(
                language,
                "project_memory.loading",
                "Reading from the server…",
            )),
            Stage::Unread(_, fault) => self.unread(*fault),
            Stage::List => self.list_page(),
            Stage::Detail => self.detail_page(),
            Stage::Create => self.create_page(),
            Stage::Settings => self.settings_page(),
            Stage::Relink => self.relink_page(),
            Stage::Delete => self.delete_page(),
            Stage::Preview => self.preview_page(),
            Stage::Sending => {
                let mut page = self.waiting(if self.is_local() {
                    say(
                        language,
                        "project_memory.local_sending",
                        "The change is being made. Please wait.",
                    )
                } else {
                    say(
                        language,
                        "project_memory.sending",
                        "The change was sent. Waiting for the server.",
                    )
                });
                page.details.push(say(
                    language,
                    "project_memory.sending_leave",
                    "You can close this. The result is then reported in the chat.",
                ));
                page
            }
            Stage::Confirm(challenge) => self.confirm_page(challenge),
            Stage::Result {
                outcome,
                receipt_open,
                again,
            } => self.result_page(outcome, *receipt_open, again),
        };
        let (picks, options) = page.options.into_iter().unzip();
        let dialog = ChoiceDialog::new(page.title, Some(page.prompt), options)
            .with_details(page.details)
            .with_footer_hint(page.footer);
        (dialog, picks)
    }

    /// The projects lie on this machine: no server, connection or receipt.
    fn is_local(&self) -> bool {
        self.local.is_some()
    }

    /// The dialog belongs to one personal assistant.
    fn is_assistant(&self) -> bool {
        self.assistant.is_some()
    }

    /// The folder that will hold a new project, where it is known.
    fn parent_line(&self) -> Option<String> {
        let parent = self.local.as_ref()?.parent.as_deref()?;
        Some(tr_args_for(
            self.language,
            "project_memory.local_parent",
            "The project gets a new folder in {folder}",
            &[("folder", &sanitize_inline(parent))],
        ))
    }

    /// What a change of the project means for the chat that runs in it.
    fn restart_line(&self, project_key: &str) -> Option<String> {
        let current = self.local.as_ref()?.current.as_deref()?;
        (current == project_key).then(|| {
            say(
                self.language,
                "project_memory.local_restart",
                "This chat works in this project. Restart it after a change: new rights apply only then, and a withdrawn right stops it.",
            )
        })
    }

    /// How to go on after a deletion. An assistant starts over in its own list.
    fn fresh_line(&self) -> String {
        let language = self.language;
        if self.is_assistant() {
            let action = tr_for(
                language,
                "uia_projects.start_empty",
                "Start with empty memory",
            );
            return tr_args_for(
                language,
                "uia_projects.dialog_fresh",
                "To go on with a new, empty memory, choose “{action}” in the list of projects.",
                &[("action", action)],
            );
        }
        tr_args_for(
            language,
            "project_memory.fresh",
            "To go on with a new, empty memory, run this in the project folder on its computer: {command}",
            &[("command", RESTART_COMMAND)],
        )
    }

    fn page(&self, prompt: String, details: Vec<String>, options: Vec<(Pick, String)>) -> Page {
        Page {
            title: say(self.language, "project_memory.title", "Project memory"),
            prompt,
            details,
            options,
            footer: say(
                self.language,
                "project_memory.footer",
                "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc back",
            ),
        }
    }

    /// The note about the last step instead of the usual question.
    fn prompt(&self, question: String) -> String {
        match self.note {
            Some(note) => note_text(self.language, note),
            None => question,
        }
    }

    fn close(&self) -> (Pick, String) {
        let text = say(self.language, "project_memory.option_close", "Close");
        (Pick::Close, text)
    }

    fn back_option(&self) -> (Pick, String) {
        let text = say(self.language, "project_memory.option_back", "Back");
        (Pick::Back, text)
    }

    fn again_option(&self) -> (Pick, String) {
        let text = say(self.language, "project_memory.option_again", "Read again");
        (Pick::Again, text)
    }

    fn continue_option(&self) -> (Pick, String) {
        let text = say(
            self.language,
            "project_memory.option_continue",
            "Continue to the preview",
        );
        (Pick::Continue, text)
    }

    fn waiting(&self, prompt: String) -> Page {
        self.page(prompt, Vec::new(), vec![self.close()])
    }

    fn unread(&self, fault: ReadFault) -> Page {
        self.page(
            fault_text(self.language, fault, self.is_local()),
            Vec::new(),
            vec![self.again_option(), self.close()],
        )
    }

    fn list_page(&self) -> Page {
        let language = self.language;
        let new = say(language, "project_memory.option_new", "New project");
        let mut options = vec![(Pick::New, new)];
        options.extend(self.list.rows.iter().enumerate().map(|(index, row)| {
            let memory = match &row.memory {
                Some(badge) => state_text(language, badge.state),
                None if self.is_local() => say(
                    language,
                    "project_memory.local_unstated",
                    "Open it to see its memory",
                ),
                None => say(
                    language,
                    "project_memory.state_none",
                    "Memory not stated by the server",
                ),
            };
            let mut parts = vec![row.label.as_str(), memory.as_str()];
            parts.extend(row.path_hint.as_deref());
            (Pick::Project(index), parts.join(" · "))
        }));
        if self.list.next.is_some() {
            options.push((
                Pick::More,
                say(language, "project_memory.option_more", "Load more"),
            ));
        }
        let prompt = if self.list.full {
            tr_args_for(
                language,
                "project_memory.list_full",
                "Only the first {count} projects are shown.",
                &[("count", &MAX_ROWS.to_string())],
            )
        } else if self.list.rows.is_empty() && self.is_local() {
            say(
                language,
                "project_memory.local_empty",
                "No projects were found on this computer.",
            )
        } else if self.list.rows.is_empty() {
            say(
                language,
                "project_memory.list_empty",
                "The server lists no projects.",
            )
        } else {
            say(language, "project_memory.list_ask", "Choose a project.")
        };
        let mut page = self.page(prompt, Vec::new(), options);
        page.title = say(language, "project_memory.title_list", "Projects");
        page
    }

    fn detail_page(&self) -> Page {
        let language = self.language;
        let Some(detail) = &self.detail else {
            return self.unread(ReadFault::Failed);
        };
        let view = &detail.view;
        let mut lines = vec![state_text(language, view.state)];
        let mut options = vec![self.back_option()];
        match view.state {
            ProjectMemoryState::Ordinary => {
                lines.push(say(
                    language,
                    "project_memory.ordinary_stays",
                    "This project keeps the normal memory. An existing project cannot be given an isolated memory.",
                ));
                lines.extend(self.selected_lines(detail));
                if detail.has_settings() {
                    options.push((
                        Pick::Settings,
                        say(
                            language,
                            "project_memory.option_sources",
                            "Choose released projects",
                        ),
                    ));
                }
            }
            ProjectMemoryState::Isolated => {
                lines.push(say(
                    language,
                    "project_memory.isolated_about",
                    "What is learned here stays in the memory of this project.",
                ));
                if let Some(settings) = view.settings {
                    let mut switches = vec![
                        (Switch::General, settings.read_general),
                        (Switch::Projects, settings.read_projects),
                        (Switch::Released, settings.released),
                    ];
                    if settings.read_general {
                        switches.insert(1, (Switch::Unknown, settings.include_unknown_origin));
                    }
                    lines.extend(
                        switches
                            .into_iter()
                            .map(|(switch, on)| switch_line(language, switch, on)),
                    );
                }
                lines.extend(self.selected_lines(detail));
                if detail.has_settings() {
                    options.push((
                        Pick::Settings,
                        say(
                            language,
                            "project_memory.option_settings",
                            "Change settings",
                        ),
                    ));
                }
                if detail.can_delete() {
                    options.push((
                        Pick::Delete,
                        say(
                            language,
                            "project_memory.option_delete",
                            "Delete the isolated memory",
                        ),
                    ));
                }
            }
            ProjectMemoryState::Locked => {
                lines.push(say(
                    language,
                    "project_memory.locked_about",
                    "This folder no longer matches the isolated project. Nothing is read or learned here until you decide.",
                ));
                if detail.can_relink() {
                    options.push((
                        Pick::Relink,
                        say(
                            language,
                            "project_memory.option_relink",
                            "Decide about this folder",
                        ),
                    ));
                } else {
                    options.push(self.again_option());
                }
            }
            state @ (ProjectMemoryState::Deleting
            | ProjectMemoryState::Deleted
            | ProjectMemoryState::Unavailable
            | ProjectMemoryState::Unknown) => {
                lines.push(blocked_text(language, state));
                if state == ProjectMemoryState::Deleted {
                    lines.push(self.fresh_line());
                }
                options.push(self.again_option());
            }
        }
        lines.extend(self.restart_line(&view.project_key));
        self.page(project_line(language, &view.label), lines, options)
    }

    /// The selected projects by name.
    fn selected_lines(&self, detail: &Detail) -> Vec<String> {
        let language = self.language;
        if detail.sources.is_none() {
            return vec![say(
                language,
                "project_memory.sources_unread",
                "The released projects could not be read, so the selection cannot be shown or changed.",
            )];
        }
        let rows = detail.source_rows();
        if rows.is_empty() {
            return vec![say(
                language,
                "project_memory.sources_none",
                "No other project is released for reading.",
            )];
        }
        let chosen: Vec<String> = rows
            .iter()
            .filter(|row| detail.view.selected.contains(&row.choice))
            .map(|row| {
                let name = source_name(language, row.label.as_deref());
                tr_args_for(
                    language,
                    "project_memory.selected",
                    "Selected project: {project}",
                    &[("project", &name)],
                )
            })
            .collect();
        if chosen.is_empty() {
            return vec![say(
                language,
                "project_memory.selected_none",
                "No released project is selected.",
            )];
        }
        chosen
    }

    fn create_page(&self) -> Page {
        let language = self.language;
        let draft = &self.create;
        let choice = |memory, chosen| {
            let mark = if chosen { "(x)" } else { "( )" };
            let name = memory_text(language, memory);
            (Pick::Memory(memory), format!("{mark} {name}"))
        };
        let mut options = vec![
            choice(ProjectMemoryChoice::Normal, !draft.isolated),
            choice(ProjectMemoryChoice::Isolated, draft.isolated),
        ];
        let mut details = Vec::new();
        if draft.isolated {
            options.extend([
                switch_option(language, Switch::General, draft.read_general),
                switch_option(language, Switch::Projects, draft.read_projects),
                switch_option(language, Switch::Released, draft.released),
            ]);
            details.push(say(
                language,
                "project_memory.create_isolated",
                "What is learned in the project stays there. This can only be chosen now, for a new project.",
            ));
            details.push(services_text(language));
        } else {
            details.push(say(
                language,
                "project_memory.create_normal",
                "What is learned in the project goes into the normal memory. This cannot be changed later.",
            ));
        }
        details.extend(self.parent_line());
        details.push(if self.is_assistant() {
            say(
                language,
                "uia_projects.dialog_own",
                "This memory belongs to this assistant only. Your other assistants do not use it.",
            )
        } else {
            say(
                language,
                "project_memory.assistants",
                "Personal assistants cannot have a project memory here yet.",
            )
        });
        options.extend([self.continue_option(), self.back_option()]);
        let name = tr_args_for(
            language,
            "project_memory.name",
            "Name: {name}",
            &[("name", &format!("{}{CARET}", draft.name))],
        );
        let mut page = self.page(self.typing_prompt(name), details, options);
        page.title = say(language, "project_memory.title_new", "New project");
        page.footer = self.typing_footer();
        page
    }

    /// The typed text stays visible next to a note.
    fn typing_prompt(&self, typed: String) -> String {
        match self.note {
            Some(note) => format!("{typed} · {}", note_text(self.language, note)),
            None => typed,
        }
    }

    fn typing_footer(&self) -> String {
        say(
            self.language,
            "project_memory.footer_type",
            "Type the name · ↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc back",
        )
    }

    fn settings_page(&self) -> Page {
        let language = self.language;
        let (Some(detail), Some(draft)) = (&self.detail, &self.settings) else {
            return self.unread(ReadFault::Failed);
        };
        let isolated = detail.view.settings.is_some();
        let mut options = vec![self.back_option(), self.continue_option()];
        if isolated {
            options.push(switch_option(language, Switch::General, draft.read_general));
            if draft.read_general {
                let count = match detail.view.unknown_origin_entries {
                    Some(count) => count.to_string(),
                    None => say(language, "project_memory.not_counted", "not counted"),
                };
                let (pick, text) =
                    switch_option(language, Switch::Unknown, draft.include_unknown_origin);
                options.push((pick, format!("{text} ({count})")));
            }
            options.extend([
                switch_option(language, Switch::Projects, draft.read_projects),
                switch_option(language, Switch::Released, draft.released),
            ]);
        }
        let rows = detail.source_rows();
        let mut details = vec![project_line(language, &detail.view.label)];
        if detail.sources.is_none() {
            details.extend(self.selected_lines(detail));
        } else if !rows.is_empty() {
            details.push(tr_args_for(
                language,
                "project_memory.sources_about",
                "At most {limit} released projects can be selected.",
                &[("limit", &MAX_SELECTED_SOURCES.to_string())],
            ));
            if isolated {
                details.push(say(
                    language,
                    "project_memory.sources_switch",
                    "Selected projects are only read while other projects may be read.",
                ));
            }
        }
        if isolated && self.is_assistant() {
            details.extend([
                say(
                    language,
                    "uia_projects.dialog_switch_off",
                    "Turning a switch off stops new reads. What is already in the chat stays there.",
                ),
                say(
                    language,
                    "uia_projects.dialog_recall",
                    "The general knowledge is only read while automatic recall is on for this assistant.",
                ),
            ]);
        }
        options.extend(rows.into_iter().enumerate().map(|(index, row)| {
            let mark = toggle_mark(draft.sources.contains(&row.choice));
            let name = source_name(language, row.label.as_deref());
            (Pick::Source(index), format!("{mark} {name}"))
        }));
        let question = if isolated {
            say(
                language,
                "project_memory.ask_settings",
                "What may this project read, and may others read it?",
            )
        } else {
            say(
                language,
                "project_memory.ask_sources",
                "Which released projects may this project read?",
            )
        };
        self.page(self.prompt(question), details, options)
    }

    fn relink_page(&self) -> Page {
        let language = self.language;
        let mut options = vec![self.back_option()];
        options.extend(
            [
                ProjectFolderDecision::Moved,
                ProjectFolderDecision::PartOf,
                ProjectFolderDecision::Separate,
            ]
            .map(|decision| (Pick::Decide(decision), decision_text(language, decision))),
        );
        let mut details = vec![
            say(
                language,
                "project_memory.relink_moved_about",
                "Moved: this is the new place of the isolated project.",
            ),
            say(
                language,
                "project_memory.relink_part_about",
                "Belongs to it: this folder lies in the isolated project and uses its memory.",
            ),
            say(
                language,
                "project_memory.relink_separate_about",
                "Of its own: this folder becomes a project with the normal memory.",
            ),
            say(
                language,
                "project_memory.relink_wrong",
                "If the choice does not fit the folder, the server changes nothing.",
            ),
        ];
        if self.is_assistant() {
            details.push(say(
                language,
                "uia_projects.dialog_relink",
                "This decision about the folder applies to the project for all assistants.",
            ));
        }
        let question = say(
            language,
            "project_memory.ask_relink",
            "What is this folder now?",
        );
        self.page(self.prompt(question), details, options)
    }

    fn delete_page(&self) -> Page {
        let language = self.language;
        let Some(detail) = &self.detail else {
            return self.unread(ReadFault::Failed);
        };
        let mut details = vec![project_line(language, &detail.view.label)];
        details.extend(self.delete_lines(self.delete_chats));
        let chats = say(
            language,
            "project_memory.option_delete_chats",
            "Also delete the chats of this project. This is final.",
        );
        let mut options = vec![
            self.back_option(),
            (
                Pick::DeleteChats,
                format!("{} {chats}", toggle_mark(self.delete_chats)),
            ),
        ];
        if self.typed == detail.view.label {
            options.push(self.continue_option());
        }
        let typed = tr_args_for(
            language,
            "project_memory.delete_name",
            "Type the exact project name: {name}",
            &[("name", &format!("{}{CARET}", self.typed))],
        );
        let mut page = self.page(self.typing_prompt(typed), details, options);
        page.footer = self.typing_footer();
        page
    }

    fn preview_page(&self) -> Page {
        let language = self.language;
        let question = say(
            language,
            "project_memory.ask_preview",
            "Please check the change. Nothing has been sent yet.",
        );
        let send = say(language, "project_memory.option_send", "Send this change");
        self.page(
            self.prompt(question),
            self.effect.clone(),
            vec![self.back_option(), (Pick::Send, send)],
        )
    }

    fn confirm_page(&self, challenge: &ProjectMemoryChallenge) -> Page {
        let language = self.language;
        let until = challenge
            .expires_at
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%H:%M:%S")
            .to_string();
        let mut details = vec![tr_args_for(
            language,
            "project_memory.confirm_until",
            "You can confirm until {time}.",
            &[("time", &until)],
        )];
        details.extend(self.effect.iter().cloned());
        let confirm = say(language, "project_memory.option_confirm", "Confirm now");
        let question = if self.is_local() {
            say(
                language,
                "project_memory.local_confirm",
                "Please confirm this change once more. Nothing has been changed yet.",
            )
        } else {
            say(
                language,
                "project_memory.ask_confirm",
                "The server asks you to confirm. Nothing has been changed yet.",
            )
        };
        self.page(
            question,
            details,
            vec![self.back_option(), (Pick::Send, confirm)],
        )
    }

    fn result_page(&self, outcome: &Outcome, receipt_open: bool, again: &Read) -> Page {
        let language = self.language;
        let creating = matches!(again, Read::List { .. });
        let mut details = Vec::new();
        let options = match outcome {
            Outcome::Created { label, project, .. } if self.is_assistant() => {
                details.push(project_line(language, label));
                let later = say(language, "project_memory.option_later", "Later");
                let mut options = vec![(Pick::Close, later)];
                if project.is_some() {
                    let open = say(
                        language,
                        "uia_projects.dialog_open",
                        "Open the conversation",
                    );
                    options.insert(0, (Pick::OpenChat, open));
                } else {
                    details.push(say(
                        language,
                        "uia_projects.dialog_ordinary",
                        "This assistant has no conversation of its own in a project with the normal memory.",
                    ));
                }
                options
            }
            Outcome::Created { label, .. } => {
                details.push(project_line(language, label));
                // The running chat stays in its own project.
                let first_chat = if self.is_local() {
                    say(
                        language,
                        "project_memory.local_first_chat",
                        "Show the command for the first chat",
                    )
                } else {
                    say(
                        language,
                        "project_memory.option_first_chat",
                        "Open the first chat",
                    )
                };
                vec![
                    (Pick::OpenChat, first_chat),
                    (
                        Pick::Close,
                        say(language, "project_memory.option_later", "Later"),
                    ),
                ]
            }
            Outcome::Refused { .. } | Outcome::Unavailable | Outcome::NotDone(_) if creating => {
                if let Outcome::Refused {
                    existing: Some(label),
                    ..
                } = outcome
                {
                    details.push(tr_args_for(
                        language,
                        "project_memory.existing",
                        "Existing project: {project}",
                        &[("project", label)],
                    ));
                }
                let form = say(language, "project_memory.option_form", "Back to the form");
                vec![self.close(), (Pick::Form, form)]
            }
            // Closing leads back to the list of the assistant, which is read
            // again.
            _ if creating && self.is_assistant() => vec![self.close()],
            _ => vec![self.again_option(), self.close()],
        };
        if matches!(outcome, Outcome::Applied { deleted: true }) {
            details.push(self.fresh_line());
        }
        if receipt_open && !matches!(outcome, Outcome::Unknown) {
            details.push(if self.is_assistant() {
                assistant_receipt_text(language)
            } else {
                receipt_text(language)
            });
        }
        let text = if self.is_assistant() {
            assistant_outcome_text(language, outcome)
        } else {
            outcome_text(language, outcome, self.is_local())
        };
        self.page(text, details, options)
    }

    /// What a change does, line by line.
    pub(super) fn effect_of(&self, change: &Change) -> Vec<String> {
        let language = self.language;
        match change {
            Change::Create(params) => {
                let mut lines = vec![
                    tr_args_for(
                        language,
                        "project_memory.effect_create",
                        "New project: {project}",
                        &[("project", &params.name)],
                    ),
                    memory_text(language, params.memory),
                ];
                lines.extend(self.parent_line());
                if params.memory == ProjectMemoryChoice::Isolated {
                    lines.extend([
                        switch_line(language, Switch::General, params.read_general),
                        switch_line(language, Switch::Projects, params.read_projects),
                        switch_line(language, Switch::Released, params.released),
                        services_text(language),
                    ]);
                }
                lines
            }
            Change::Update(params) => self.effect_of_update(params),
            Change::Relink(params) => {
                let mut lines = self.changed_project();
                lines.push(decision_text(language, params.decision));
                lines
            }
            Change::Delete(params) => {
                let mut lines = self.changed_project();
                lines.push(say(
                    language,
                    "project_memory.effect_delete",
                    "The isolated memory of this project is deleted.",
                ));
                lines.extend(self.delete_lines(params.delete_chats));
                lines
            }
        }
    }

    /// What a deletion does not reach and what stays. `chats`: the chats go too.
    fn delete_lines(&self, chats: bool) -> [String; 3] {
        let mut lines = delete_lines(self.language);
        if chats {
            lines[1] = say(
                self.language,
                "project_memory.delete_chats_too",
                "The chats of the project are deleted too. This is final and cannot be undone.",
            );
        } else if self.is_assistant() {
            lines[1] = say(
                self.language,
                "uia_projects.dialog_delete",
                "The chat of the project stays readable. The assistant starts fresh and no longer knows it.",
            );
        }
        lines
    }

    fn changed_project(&self) -> Vec<String> {
        self.detail
            .iter()
            .map(|detail| project_line(self.language, &detail.view.label))
            .collect()
    }

    fn effect_of_update(&self, params: &ProjectMemoryUpdateParams) -> Vec<String> {
        let language = self.language;
        let mut lines = self.changed_project();
        for (switch, wanted) in [
            (Switch::General, params.read_general),
            (Switch::Unknown, params.include_unknown_origin),
            (Switch::Projects, params.read_projects),
            (Switch::Released, params.released),
        ] {
            // Only switches that differ are part of the change.
            if let Some(on) = wanted {
                lines.push(tr_args_for(
                    language,
                    "project_memory.effect_switch",
                    "{setting}: {old} → {new}",
                    &[
                        ("setting", &switch_text(language, switch)),
                        ("old", &on_text(language, !on)),
                        ("new", &on_text(language, on)),
                    ],
                ));
            }
        }
        if let (Some(wanted), Some(detail)) = (&params.sources, &self.detail) {
            let now = &detail.view.selected;
            for row in detail.source_rows() {
                let name = source_name(language, row.label.as_deref());
                let args = [("project", name.as_str())];
                let same_project = |pins: &[ProjectSourceSelection]| {
                    pins.iter()
                        .any(|pin| pin.project_id == row.choice.project_id)
                };
                let line = match (now.contains(&row.choice), wanted.contains(&row.choice)) {
                    (false, true) if same_project(now) => tr_args_for(
                        language,
                        "project_memory.effect_renewed",
                        "Selected again in its current release: {project}",
                        &args,
                    ),
                    (false, true) => tr_args_for(
                        language,
                        "project_memory.effect_added",
                        "Newly selected: {project}",
                        &args,
                    ),
                    (true, false) if !same_project(wanted) => tr_args_for(
                        language,
                        "project_memory.effect_removed",
                        "No longer selected: {project}",
                        &args,
                    ),
                    _ => continue,
                };
                lines.push(line);
            }
        }
        if params.released == Some(true) {
            lines.push(services_text(language));
        }
        lines.extend(self.restart_line(&params.target.project_key));
        lines
    }
}

impl Sent {
    /// One line for the chat when the dialog is no longer there. Without
    /// names, because the chat may belong to another project. `local`: the
    /// projects lie on this machine.
    pub(crate) fn notice(self, language: UiLanguage, local: bool) -> String {
        match self.end().1 {
            Ended::Confirm(_) => say(
                language,
                "project_memory.notice_confirm",
                "The project change was not made: it needed a confirmation and the dialog was closed. Open /project to try again.",
            ),
            Ended::Outcome(outcome, receipt_open) => {
                let mut text = notice_text(language, &outcome, local);
                if receipt_open && !matches!(outcome, Outcome::Unknown) {
                    text.push(' ');
                    text.push_str(&receipt_text(language));
                }
                text
            }
        }
    }

    /// The same line in the chat of a personal assistant, which has neither
    /// `/project` nor `/receipts`.
    pub(crate) fn assistant_notice(self, language: UiLanguage) -> String {
        match self.end().1 {
            Ended::Confirm(_) => say(
                language,
                "uia_projects.dialog_unconfirmed",
                "The project change was not made: it needed a confirmation and the dialog was closed. Open the project again to try again.",
            ),
            Ended::Outcome(outcome, receipt_open) => {
                let mut text = assistant_notice_text(language, &outcome);
                if receipt_open && !matches!(outcome, Outcome::Unknown) {
                    text.push(' ');
                    text.push_str(&assistant_receipt_text(language));
                }
                text
            }
        }
    }
}

/// The notice for a change whose work ended without an answer.
pub(crate) fn lost_notice(language: UiLanguage, local: bool) -> String {
    notice_text(language, &Outcome::Unknown, local)
}

/// [`lost_notice`] in the chat of a personal assistant.
pub(crate) fn assistant_lost_notice(language: UiLanguage) -> String {
    assistant_notice_text(language, &Outcome::Unknown)
}

fn notice_text(language: UiLanguage, outcome: &Outcome, local: bool) -> String {
    notice_line(language, &outcome_text(language, outcome, local))
}

fn assistant_notice_text(language: UiLanguage, outcome: &Outcome) -> String {
    notice_line(language, &assistant_outcome_text(language, outcome))
}

fn notice_line(language: UiLanguage, result: &str) -> String {
    tr_args_for(
        language,
        "project_memory.notice",
        "Project change: {result}",
        &[("result", result)],
    )
}

/// The settings of an isolated memory.
#[derive(Clone, Copy)]
enum Switch {
    General,
    Unknown,
    Projects,
    Released,
}

fn switch_text(language: UiLanguage, switch: Switch) -> String {
    let (key, english) = match switch {
        Switch::General => ("project_memory.read_general", "May read the general memory"),
        Switch::Unknown => (
            "project_memory.read_unknown",
            "Also older entries of unknown origin",
        ),
        Switch::Projects => ("project_memory.read_projects", "May read other projects"),
        Switch::Released => (
            "project_memory.released",
            "Other projects may read this one",
        ),
    };
    say(language, key, english)
}

fn switch_option(language: UiLanguage, switch: Switch, on: bool) -> (Pick, String) {
    let pick = match switch {
        Switch::General => Pick::ReadGeneral,
        Switch::Unknown => Pick::UnknownOrigin,
        Switch::Projects => Pick::ReadProjects,
        Switch::Released => Pick::Released,
    };
    let text = switch_text(language, switch);
    (pick, format!("{} {text}", toggle_mark(on)))
}

fn switch_line(language: UiLanguage, switch: Switch, on: bool) -> String {
    tr_args_for(
        language,
        "project_memory.setting",
        "{setting}: {value}",
        &[
            ("setting", &switch_text(language, switch)),
            ("value", &on_text(language, on)),
        ],
    )
}

fn on_text(language: UiLanguage, on: bool) -> String {
    if on {
        say(language, "project_memory.on", "on")
    } else {
        say(language, "project_memory.off", "off")
    }
}

fn toggle_mark(on: bool) -> &'static str {
    if on { "[x]" } else { "[ ]" }
}

fn project_line(language: UiLanguage, label: &str) -> String {
    tr_args_for(
        language,
        "project_memory.project",
        "Project: {project}",
        &[("project", &sanitize_inline(label))],
    )
}

fn source_name(language: UiLanguage, label: Option<&str>) -> String {
    match label {
        Some(label) => sanitize_inline(label),
        None => say(
            language,
            "project_memory.source_gone",
            "A project that is no longer available",
        ),
    }
}

fn memory_text(language: UiLanguage, memory: ProjectMemoryChoice) -> String {
    match memory {
        ProjectMemoryChoice::Normal => {
            say(language, "project_memory.state_ordinary", "Normal memory")
        }
        ProjectMemoryChoice::Isolated => say(
            language,
            "project_memory.memory_isolated",
            "Own isolated memory",
        ),
    }
}

fn state_text(language: UiLanguage, state: ProjectMemoryState) -> String {
    let (key, english) = match state {
        ProjectMemoryState::Ordinary => ("project_memory.state_ordinary", "Normal memory"),
        ProjectMemoryState::Isolated => ("project_memory.mark_isolated", "Isolated memory"),
        ProjectMemoryState::Locked => ("project_memory.mark_locked", "Folder locked"),
        ProjectMemoryState::Deleting => ("project_memory.mark_deleting", "Memory is being deleted"),
        ProjectMemoryState::Deleted => ("project_memory.mark_deleted", "Memory deleted"),
        ProjectMemoryState::Unavailable => {
            ("project_memory.mark_unavailable", "Memory unavailable")
        }
        ProjectMemoryState::Unknown => ("project_memory.mark_unknown", "Memory state unknown"),
    };
    say(language, key, english)
}

/// Why nothing can be changed in this state.
fn blocked_text(language: UiLanguage, state: ProjectMemoryState) -> String {
    let (key, english) = match state {
        ProjectMemoryState::Deleting => (
            "project_memory.blocked_deleting",
            "The deletion is not finished yet. Nothing is read or learned here.",
        ),
        ProjectMemoryState::Deleted => (
            "project_memory.blocked_deleted",
            "The isolated memory was deleted. The project stays isolated. To start a new empty one, run \"harw project new --own-memory\" in the project folder on that computer.",
        ),
        ProjectMemoryState::Unavailable => (
            "project_memory.blocked_unavailable",
            "The server cannot check this memory right now. It can be changed again once that works.",
        ),
        _ => (
            "project_memory.blocked_unknown",
            "This version does not know the state the server reports. Nothing can be changed here.",
        ),
    };
    say(language, key, english)
}

fn decision_text(language: UiLanguage, decision: ProjectFolderDecision) -> String {
    let (key, english) = match decision {
        ProjectFolderDecision::Moved => (
            "project_memory.relink_moved",
            "The project folder was moved here",
        ),
        ProjectFolderDecision::PartOf => (
            "project_memory.relink_part",
            "This folder belongs to the isolated project",
        ),
        ProjectFolderDecision::Separate => (
            "project_memory.relink_separate",
            "This folder is a project of its own",
        ),
    };
    say(language, key, english)
}

fn delete_lines(language: UiLanguage) -> [String; 3] {
    [
        say(
            language,
            "project_memory.delete_reach",
            "Backups and copies at the model provider are out of reach and are not deleted.",
        ),
        say(
            language,
            "project_memory.delete_chats",
            "The chats of the project stay.",
        ),
        say(
            language,
            "project_memory.delete_stays",
            "The project stays isolated and does not return to the normal memory.",
        ),
    ]
}

fn services_text(language: UiLanguage) -> String {
    say(
        language,
        "project_memory.services",
        "First update and restart all Harwness services. Older versions do not know isolated projects.",
    )
}

fn receipt_text(language: UiLanguage) -> String {
    say(
        language,
        "project_memory.receipt_open",
        "The local receipt is still open. See /receipts, then use /review <receipt>.",
    )
}

/// The chat of a personal assistant has no receipts of its own.
fn assistant_receipt_text(language: UiLanguage) -> String {
    say(
        language,
        "uia_projects.dialog_receipt",
        "The local receipt is still open. Open the worker with harw attach, see /receipts, then use /review <receipt>.",
    )
}

fn note_text(language: UiLanguage, note: Note) -> String {
    let (key, english) = note_line(note);
    say(language, key, english)
}

fn note_line(note: Note) -> (&'static str, &'static str) {
    match note {
        Note::NameInvalid => (
            "project_memory.note_name",
            "Please enter a valid name of at most 80 characters.",
        ),
        Note::NothingToChange => ("project_memory.note_nothing", "There is nothing to change."),
        Note::Invalid => (
            "project_memory.note_invalid",
            "This change cannot be sent. Please read the project again.",
        ),
        Note::SourceLimit => (
            "project_memory.note_limit",
            "No further project can be selected. Remove one first.",
        ),
        Note::Expired => (
            "project_memory.note_expired",
            "The time to confirm is over and nothing was changed. You can send the change again.",
        ),
    }
}

/// Without a server a project is either not there or could not be read.
const LOCAL_MISSING: (&str, &str) = (
    "project_memory.local_missing",
    "This project is not known on this computer. Nothing was changed.",
);

fn fault_text(language: UiLanguage, fault: ReadFault, local: bool) -> String {
    let (key, english) = match fault {
        ReadFault::Missing if local => LOCAL_MISSING,
        _ if local => (
            "project_memory.local_failed",
            "The projects could not be read. Please read again.",
        ),
        ReadFault::Denied => (
            "project_memory.fault_denied",
            "The server does not allow this connection to read projects.",
        ),
        ReadFault::Missing => (
            "project_memory.fault_missing",
            "The server does not know this project.",
        ),
        ReadFault::Busy => (
            "project_memory.fault_busy",
            "The server is busy. Please read again.",
        ),
        ReadFault::NoConnection => (
            "project_memory.fault_connection",
            "There is no connection to the server.",
        ),
        ReadFault::Failed => (
            "project_memory.fault_failed",
            "The projects could not be read.",
        ),
    };
    say(language, key, english)
}

fn outcome_text(language: UiLanguage, outcome: &Outcome, local: bool) -> String {
    let (key, english) = match outcome {
        Outcome::Created { .. } => ("project_memory.result_created", "The project was created."),
        Outcome::Applied { .. } => ("project_memory.result_applied", "The change was made."),
        Outcome::Refused { reason, .. } => refusal_text(*reason, local),
        Outcome::Conflict => (
            "project_memory.result_conflict",
            "The project was changed elsewhere. Your change was not made; please read again.",
        ),
        Outcome::Unavailable => (
            "project_memory.result_unavailable",
            "Not available. Nothing was changed.",
        ),
        Outcome::NotDone(reason) => not_done_text(*reason, local),
        Outcome::Unknown if local => (
            "project_memory.local_unknown",
            "It is not certain whether the change took effect. It is not repeated. Check it by reading the project again.",
        ),
        Outcome::Unknown => (
            "project_memory.result_unknown",
            "The answer is missing. The change may have taken effect and is not sent again. Check it by reading, then see /receipts and /review <receipt>.",
        ),
    };
    say(language, key, english)
}

/// Like [`outcome_text`], but names where a personal assistant finds the
/// receipts.
fn assistant_outcome_text(language: UiLanguage, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Unknown => say(
            language,
            "uia_projects.dialog_unknown",
            "The answer is missing. The change may have taken effect and is not sent again. Check the list of projects, then open the worker with harw attach and see /receipts and /review <receipt>.",
        ),
        Outcome::NotDone(NotDone::OpenReceipt) => say(
            language,
            "uia_projects.dialog_open_receipt",
            "Nothing was sent: another change is still running or its outcome was not reviewed. Open the worker with harw attach, see /receipts, then use /review <receipt>.",
        ),
        _ => outcome_text(language, outcome, false),
    }
}

fn refusal_text(reason: ProjectCreateRefusal, local: bool) -> (&'static str, &'static str) {
    match reason {
        ProjectCreateRefusal::RequestMismatch
        | ProjectCreateRefusal::Unavailable
        | ProjectCreateRefusal::Unknown
            if local =>
        {
            (
                "project_memory.local_refused",
                "Not created: projects cannot be checked or created here right now.",
            )
        }
        ProjectCreateRefusal::KnownProject => (
            "project_memory.refused_project",
            "Not created: Harwness already knows this folder.",
        ),
        ProjectCreateRefusal::KnownRepository => (
            "project_memory.refused_repository",
            "Not created: Harwness already knows this repository.",
        ),
        ProjectCreateRefusal::KnownSubfolder => (
            "project_memory.refused_subfolder",
            "Not created: Harwness already knows a folder below this one.",
        ),
        ProjectCreateRefusal::KnownParent => (
            "project_memory.refused_parent",
            "Not created: the folder lies inside a known project.",
        ),
        ProjectCreateRefusal::ScanLimit => (
            "project_memory.refused_scan",
            "Not created: the folder has too many entries to check.",
        ),
        ProjectCreateRefusal::ProjectLimit => (
            "project_memory.refused_limit",
            "Not created: the server has reached its limit of projects.",
        ),
        ProjectCreateRefusal::RequestMismatch => (
            "project_memory.refused_request",
            "Not created: the server already knows this request with other content.",
        ),
        ProjectCreateRefusal::Unavailable => (
            "project_memory.refused_unavailable",
            "Not created: the server cannot check or create projects right now.",
        ),
        ProjectCreateRefusal::Unknown => (
            "project_memory.refused_unknown",
            "Not created: the server gave a reason this version does not know.",
        ),
    }
}

fn not_done_text(reason: NotDone, local: bool) -> (&'static str, &'static str) {
    match reason {
        NotDone::Missing if local => LOCAL_MISSING,
        NotDone::Invalid if local => note_line(Note::Invalid),
        _ if local => (
            "project_memory.local_busy",
            "Nothing was changed: the project is used by a chat, perhaps this one, or it cannot be changed right now.",
        ),
        NotDone::NoConnection => (
            "project_memory.not_done_connection",
            "Nothing was changed: there is no connection to the server.",
        ),
        NotDone::OpenReceipt => (
            "project_memory.not_done_receipt",
            "Nothing was sent: another change is still running or its outcome was not reviewed. See /receipts, then use /review <receipt>.",
        ),
        NotDone::Enrolment => (
            "project_memory.not_done_enrolment",
            "Nothing was sent: the registration of this device could not be confirmed.",
        ),
        NotDone::Denied => (
            "project_memory.not_done_denied",
            "Nothing was changed: the server does not allow this change.",
        ),
        NotDone::Missing => (
            "project_memory.not_done_missing",
            "Nothing was changed: the server does not know this project.",
        ),
        NotDone::Busy => (
            "project_memory.not_done_busy",
            "Nothing was changed: the server is busy.",
        ),
        NotDone::Invalid => (
            "project_memory.not_done_invalid",
            "Nothing was changed: the server did not accept the request.",
        ),
    }
}
