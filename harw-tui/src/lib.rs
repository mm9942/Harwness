//! Dependency-light command-shell primitives for the Harwness terminal UI.
//!
//! This crate deliberately owns only the interaction boundary: classifying an
//! input line, parsing slash-command tokens, finding a command specification,
//! and centrally enforcing permission, surface, and shell-capability gates.
//! Session, work, and catalog operations remain the responsibility of the
//! runtime crates wired in by a future TUI renderer.

#![forbid(unsafe_code)]
// The futures of the onion client are deeply nested.
#![recursion_limit = "256"]

pub(crate) mod agent_monitor;
pub(crate) mod agent_tree;
// Runde 5, Teil I: Live-Werte der Agentenbaum-Ansicht `/agent`.
pub(crate) mod agent_tree_live;
pub mod app;
pub mod approval;
pub mod approval_dialog;
pub mod assistant_instruction;
pub mod attach;
#[cfg(feature = "onion-dod")]
pub mod hosted_dod {
    pub use crate::app::hosted_dod::detail_lines;
    pub use crate::hosted::{DodFuture, HostedDodConnector, HostedDodSource};
}
// Runde 5, Teil F: Auswahlfenster für `ask_user`.
pub(crate) mod ask_user_dialog;
pub(crate) mod chat_scroll;
mod live_ranker;
mod recency;
mod recency_view;
mod settings_view;
// h22: read-only StepList-Ansicht für das Explorer-Fenster.
pub(crate) mod step_list_view;
// Runde 5, Teil I: Live-Stream der Kind-Agenten im Verlauf.
pub(crate) mod child_stream;
pub(crate) mod choice_dialog;
pub mod clipboard;
mod command;
pub(crate) mod command_catalog;
pub(crate) mod command_data;
pub(crate) mod command_exec;
pub(crate) mod command_popup;
mod image_attach;
pub(crate) mod operation_feedback;
// Gemeinsames Dialog-Layout: angeheftete Optionen, scrollbarer Körper.
pub(crate) mod dialog_frame;
// PL-97 D5: Harw-DoD-Ansicht (`/dod view`) und DoD-Marke der Statuszeile.
pub(crate) mod dod_view;
pub mod endpoint;
mod error;
pub(crate) mod events;
pub(crate) mod explorer_panel;
pub mod export;
// R10 wave 3B: the mini-TUI seam for a compiled agent (`harw-agent-runner`'s
// `iface::tui`) — the normal TUI fixed to one embedded agent.
pub mod fixed_agent;
pub(crate) mod frame_requester;
pub mod gateway;
pub mod hosted;
// PL-97 C4b: fester Not-Aus (2× Ctrl+C) und seine Prozessbaum-Rückfallebene.
pub(crate) mod hard_kill;
pub(crate) mod help_overlay;
pub(crate) mod history_cell;
pub mod host_permit_dialog;
pub mod i18n;
mod input;
pub(crate) mod input_editor;
pub(crate) mod input_history;
pub(crate) mod input_reader;
// Plan R9, Teil F: Jobs-Gruppe des Agenten-Panels und Job-Detailansicht.
pub(crate) mod jobs_panel;
pub(crate) mod kanban_board;
pub(crate) mod keybindings;
pub(crate) mod knowledge_view;
pub(crate) mod local_commands;
pub(crate) mod markdown;
pub(crate) mod matrix_view;
pub(crate) mod mention;
pub(crate) mod mention_popup;
mod presentation;
// PL-97 C2: Mission-Control-Fenster (Agenten, Jobs, Finished/Failed, LIVE).
pub(crate) mod mission;
pub(crate) mod mode_picker;
// Noch nicht aus der Oberfläche erreichbar; bis dahin laufen nur ihre Tests.
#[allow(dead_code)]
pub(crate) mod model_admin_form;
pub(crate) mod model_admin_screen;
#[allow(dead_code)]
pub(crate) mod model_admin_view;
pub mod model_picker;
#[allow(dead_code)]
pub(crate) mod model_presets_view;
pub(crate) mod model_roles_view;
pub(crate) mod model_switch_picker;
pub(crate) mod overlay_view;
pub(crate) mod panes;
// Runde 5, Teil E: Auto-Modus-Vermerke und Lern-Angebot (`pub`, weil
// `approval_dialog::ApprovalChoice` die Typen trägt).
pub mod permissions_view;
// Runde 5, Teil F: Plan-Freigabe (`plan.exit`), Plan-Vorschlag (`plan.enter`), `/plan …`.
pub(crate) mod plan_dialog;
pub(crate) mod process_tree;
pub(crate) mod project_memory_view;
// Runde 5, Teil P: Goal-Marke der Statuszeile und Goal-/Schritt-Verlaufszeilen.
pub(crate) mod goal_marker;
// PL-97 R1: Renderer der Reasoning-Zellen (Kopfzeile + Markdown-Körper).
pub(crate) mod reasoning_cell;
mod registry;
pub mod relative_time;
pub(crate) mod runtime_commands;
pub(crate) mod runtime_root;
pub(crate) mod sanitize;
pub mod session_controller;
// Runde 5, Teil H: leere Sitzungen nicht persistieren, Sidecars aufräumen.
pub(crate) mod session_lifecycle;
pub mod session_picker;
pub mod setup;
pub(crate) mod spinner;
pub(crate) mod status_line;
pub(crate) mod style;
pub(crate) mod sudo_dialog;
pub mod terminal_choice;
pub mod tools_command;
pub(crate) mod tui_event;
pub(crate) mod workbench_pane;

pub use app::access_prompt::AccessSource;
pub use app::remote_workspace::{
    RemoteWorkspaceAction, RemoteWorkspaceRequest, RemoteWorkspaceRunner,
};
pub use app::{ChatApp, TuiError};
pub use approval::{
    ApprovalDriver, ApprovalDriverError, ApprovalPrompt, ApprovalScope, ChildTurnDriver,
    ResumeStage, TuiApprovalHandler,
};
pub use approval_dialog::{ApprovalChoice, ApprovalDialog, ApprovalDialogRequest, DialogAction};
pub use clipboard::{ClipboardTarget, copy_or_sequence, copy_to_clipboard, osc52_sequence};
pub use command::{
    CommandDomain, CommandName, CommandOrigin, CommandScope, CommandSpec, OutputSurface,
    PermissionTier, SubcommandHint,
};
pub use error::{CommandError, CommandResult};
pub use export::{
    ExportEntry, ExportError, ExportMeta, ExportOptions, default_export_path, render_markdown,
    write_export,
};
pub use gateway::{ChatGateway, LocalGateway};
pub use input::{Invocation, classify_input};
pub use model_picker::{
    ModelPickerOutcome, ModelPickerProvider, run_model_picker, run_model_picker_for,
};
pub use project_memory_view::{
    Answer, LocalPlace, NotDone, ProjectSource, ReadFault, SourceFuture,
};
pub use registry::{
    CapabilitySet, CommandAction, CommandRegistry, DispatchContext, InvocationSurface,
    ShellCapability,
};
pub use relative_time::relative_time;
#[cfg(all(unix, feature = "onion-terminal"))]
pub use runtime_root::run_tui_with_terminals;
pub use runtime_root::{
    FixedAgentUiRestrictions, TuiAssemblyFactory, TuiClientSources, TuiResume, TuiRunOptions,
    TuiSessionWiring, WorkDriverActivityFilter, WorkDriverLaunchPhase, WorkDriverLauncher, run_tui,
    run_tui_with_sources, run_tui_with_work_driver,
};
pub use session_picker::{PickerAction, SessionEntry, SessionPicker};
pub use setup::{
    SetupApp, SetupChoice, SetupOutcome, SetupStage, run_first_setup_for, run_setup, run_setup_for,
};

// Test-Fehlertyp (Bible R087/R165/R182), nur für Tests.
#[cfg(test)]
mod test_support;
