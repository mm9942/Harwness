//! What the background work of the assistant waits for. The question and its
//! scope are always shown complete, again right before the answer is sent.
//! These are not the approvals of an ordinary session.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_APPROVAL_NOTE_BYTES, AssistantApprovalDecision as Decision,
    AssistantApprovalEffect as Effect, AssistantApprovalKind as Kind,
    AssistantApprovalLocalReason as Reason, AssistantApprovalRow as Row,
    AssistantApprovalState as State,
};
use zeroize::Zeroizing;

/// Typed inputs of this function. The driver checks each one against its
/// live selection. `review` belongs to the page that offered the input.
#[derive(Clone)]
pub enum Action {
    Open,
    Page {
        after: String,
        review: String,
    },
    /// Reads what became of one answer. Nothing is sent again.
    Inspect {
        approval_id: String,
    },
    /// Sends exactly the confirmed answer once.
    Answer {
        approval_id: String,
        decision: Decision,
        note: Option<Zeroizing<String>>,
        review: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_approvals.title", "Open approvals")
}

/// Local input of the optional note for one approval. A finished note only
/// leads to the confirmation of the whole answer.
#[derive(Clone)]
pub struct Input {
    pub approval_id: String,
    /// The complete text of [`answer`], shown again before the answer is sent.
    pub exact: Zeroizing<String>,
    pub review: String,
}

impl Input {
    pub(in crate::hosted::personal) fn prompt(&self) -> &'static str {
        tr(
            "uia_approvals.note_prompt",
            "Note (optional) · Enter Review · Ctrl+J New line · 4096 bytes max",
        )
    }

    pub(in crate::hosted::personal) const fn limit(&self) -> usize {
        ASSISTANT_APPROVAL_NOTE_BYTES
    }

    pub(in crate::hosted::personal) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::default();
        self.exact.as_str().to_owned()
    }

    /// The answer and the whole text the owner confirms with it. The caller has
    /// already refused characters that would not be shown.
    pub(in crate::hosted::personal) fn finish(&self, draft: &str) -> Option<(Command, String)> {
        if draft.len() > self.limit() {
            return None;
        }
        let note = (!draft.trim().is_empty()).then(|| Zeroizing::new(draft.to_owned()));
        let shown = note.as_ref().map_or_else(
            || tr("uia_approvals.no_note", "No note is sent.").to_owned(),
            |note| {
                format!(
                    "{}\n{}",
                    tr("uia_approvals.with_note", "This note is sent:"),
                    note.replace('\t', "⇥")
                )
            },
        );
        let prompt = format!("{}\n\n{shown}", self.exact.as_str());
        let command = Command::Domain(Domain::Approvals(Action::Answer {
            approval_id: self.approval_id.clone(),
            decision: Decision::Approve,
            note,
            review: self.review.clone(),
        }));
        Some((command, prompt))
    }
}

/// Nobody reads the note of a denial or of a mere recheck.
#[must_use]
pub fn takes_note(decision: Decision, effect: Option<Effect>) -> bool {
    decision == Decision::Approve && effect != Some(Effect::RecheckOnly)
}

/// What the decision does, in words.
#[must_use]
pub fn meaning(language: UiLanguage, decision: Decision) -> &'static str {
    let (key, english) = match decision {
        Decision::Approve => (
            "uia_approvals.approve_effect",
            "Approve? You allow exactly this one step of this job. A later question needs its own answer.",
        ),
        Decision::Deny => (
            "uia_approvals.deny_effect",
            "Deny? This job ends for good. It cannot continue after that.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn kind(language: UiLanguage, kind: Kind) -> &'static str {
    let (key, english) = match kind {
        Kind::Question => ("uia_approvals.kind_question", "The job asks a question."),
        Kind::Approval => (
            "uia_approvals.kind_approval",
            "The job asks for an approval.",
        ),
    };
    tr_for(language, key, english)
}

/// What an approval does with a note. None was not reported.
#[must_use]
pub fn effect(language: UiLanguage, effect: Option<Effect>) -> &'static str {
    let (key, english) = match effect {
        Some(Effect::NoteToWorkers) => (
            "uia_approvals.effect_note",
            "A note goes to the workers of this job. It can be sent to the approved model.",
        ),
        Some(Effect::RecheckOnly) => (
            "uia_approvals.effect_recheck",
            "After an approval, the job only checks its requirements again. Nobody reads a note, so there is none here.",
        ),
        None => (
            "uia_approvals.effect_unknown",
            "The coordinator did not report what happens with a note.",
        ),
    };
    tr_for(language, key, english)
}

/// Why only the coordinator can answer.
#[must_use]
pub fn reason(language: UiLanguage, reason: Reason) -> &'static str {
    let (key, english) = match reason {
        Reason::QuestionIncomplete => (
            "uia_approvals.local_incomplete",
            "The question shown here is not complete.",
        ),
        Reason::QuestionTooLong => (
            "uia_approvals.local_too_long",
            "The question is too long to show it completely here.",
        ),
        Reason::LaunchUnbound => (
            "uia_approvals.local_unbound",
            "This job is not bound to its original launch.",
        ),
        Reason::Expired => (
            "uia_approvals.local_expired",
            "The time of this job is used up. An approval cannot continue it.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn state(language: UiLanguage, state: State) -> &'static str {
    let (key, english) = match state {
        State::Pending => (
            "uia_approvals.state_pending",
            "No answer was recorded. Load the list to decide again.",
        ),
        State::Approved => (
            "uia_approvals.state_approved",
            "The approval is recorded. That does not mean yet that the job continues.",
        ),
        State::Denied => (
            "uia_approvals.state_denied",
            "The denial is recorded. The job ends.",
        ),
        State::Closed => (
            "uia_approvals.state_closed",
            "This question is no longer open. No answer from here is known for it.",
        ),
        State::Unknown => (
            "uia_approvals.state_unknown",
            "The coordinator cannot tell whether the answer took effect. Treat it as unknown.",
        ),
    };
    tr_for(language, key, english)
}

/// Everything the approval ID commits to. Nothing is shortened, and a value
/// the host did not report is named as such.
#[must_use]
pub fn facts(language: UiLanguage, row: &Row, decision: Option<Decision>) -> String {
    let with =
        |key, english, name, value: &str| tr_args_for(language, key, english, &[(name, value)]);
    let title = row
        .title
        .as_deref()
        .unwrap_or_else(|| tr_for(language, "uia_approvals.untitled", "Job without a title"));
    let mut lines = vec![
        title.to_owned(),
        kind(language, row.kind).to_owned(),
        row.question.clone(),
        row.workspace.as_deref().map_or_else(
            || {
                tr_for(
                    language,
                    "uia_approvals.workspace_unknown",
                    "Workspace: not reported",
                )
                .to_owned()
            },
            |name| with("uia_approvals.workspace", "Workspace: {name}", "name", name),
        ),
        row.scope.as_deref().map_or_else(
            || {
                tr_for(
                    language,
                    "uia_approvals.scope_unknown",
                    "Exact scope: not reported",
                )
                .to_owned()
            },
            |scope| {
                with(
                    "uia_approvals.scope",
                    "Exact scope: {scope}",
                    "scope",
                    scope,
                )
            },
        ),
    ];
    // What becomes of a note belongs only to an approval.
    if decision != Some(Decision::Deny) {
        lines.push(effect(language, row.effect).to_owned());
    }
    lines.push(with(
        "uia_approvals.created",
        "Asked: {time}",
        "time",
        &row.created_at.to_string(),
    ));
    lines.push(row.expires_at.map_or_else(
        || {
            tr_for(
                language,
                "uia_approvals.expires_unknown",
                "No expiry was reported.",
            )
            .to_owned()
        },
        |time| {
            with(
                "uia_approvals.expires",
                "Can be answered until: {time}",
                "time",
                &time.to_string(),
            )
        },
    ));
    if let Some(id) = &row.approval_id {
        lines.push(with("uia_approvals.id", "Approval ID: {id}", "id", id));
    }
    lines.join("\n")
}

/// The decision, its effect and the complete question, for the confirmation.
#[must_use]
pub fn answer(language: UiLanguage, row: &Row, decision: Decision) -> String {
    format!(
        "{}\n\n{}",
        meaning(language, decision),
        facts(language, row, Some(decision))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Row {
        Row {
            work: "job".into(),
            approval_id: Some(format!("job@{}", "cd".repeat(32))),
            local_only: None,
            kind: Kind::Approval,
            title: Some("Release notes".into()),
            question: "Continue with the draft?\nIt has two parts.".into(),
            workspace: None,
            scope: Some("One continuation of this job".into()),
            effect: Some(Effect::NoteToWorkers),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: None,
        }
    }

    fn input() -> Input {
        let row = row();
        Input {
            approval_id: row.approval_id.clone().unwrap_or_default(),
            exact: Zeroizing::new(answer(UiLanguage::English, &row, Decision::Approve)),
            review: "page".into(),
        }
    }

    #[test]
    fn the_confirmation_holds_the_whole_answer() {
        let input = input();
        let (command, prompt) = input.finish("Keep it\nshort").expect("a valid note");
        for part in [
            meaning(UiLanguage::English, Decision::Approve),
            "Continue with the draft?\nIt has two parts.",
            "One continuation of this job",
            effect(UiLanguage::English, Some(Effect::NoteToWorkers)),
            input.approval_id.as_str(),
            "Keep it\nshort",
        ] {
            assert!(prompt.contains(part), "{part}");
        }
        assert!(matches!(
            command,
            Command::Domain(Domain::Approvals(Action::Answer {
                approval_id,
                decision: Decision::Approve,
                note: Some(note),
                review,
            })) if approval_id == input.approval_id
                && note.as_str() == "Keep it\nshort"
                && review == "page"
        ));
    }

    #[test]
    fn an_empty_note_is_not_sent_and_a_long_one_is_refused() {
        let input = input();
        for empty in ["", " \n\t"] {
            assert!(matches!(
                input.finish(empty),
                Some((
                    Command::Domain(Domain::Approvals(Action::Answer { note: None, .. })),
                    _
                ))
            ));
        }
        assert!(input.finish(&"a".repeat(input.limit())).is_some());
        assert!(input.finish(&"é".repeat(input.limit() / 2 + 1)).is_none());
    }

    #[test]
    fn only_an_approval_whose_note_is_read_takes_one() {
        assert!(takes_note(Decision::Approve, Some(Effect::NoteToWorkers)));
        assert!(takes_note(Decision::Approve, None));
        assert!(!takes_note(Decision::Approve, Some(Effect::RecheckOnly)));
        assert!(!takes_note(Decision::Deny, Some(Effect::NoteToWorkers)));
        let denied = answer(UiLanguage::English, &row(), Decision::Deny);
        assert!(!denied.contains(effect(UiLanguage::English, Some(Effect::NoteToWorkers))));
    }

    #[test]
    fn values_that_were_not_reported_are_named() {
        let mut bare = row();
        bare.title = None;
        bare.scope = None;
        bare.effect = None;
        bare.approval_id = None;
        let text = facts(UiLanguage::English, &bare, None);
        for part in [
            "Job without a title",
            "Workspace: not reported",
            "Exact scope: not reported",
            "The coordinator did not report what happens with a note.",
            "No expiry was reported.",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert!(!text.contains("Approval ID"));
    }

    /// A key missing from the catalog would silently stay English.
    #[test]
    fn every_word_of_the_host_is_translated() {
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend([Kind::Question, Kind::Approval].map(|item| kind(language, item)));
            words.extend(
                [Some(Effect::NoteToWorkers), Some(Effect::RecheckOnly), None]
                    .map(|item| effect(language, item)),
            );
            words.extend(
                [
                    Reason::QuestionIncomplete,
                    Reason::QuestionTooLong,
                    Reason::LaunchUnbound,
                    Reason::Expired,
                ]
                .map(|item| reason(language, item)),
            );
            words.extend(
                [
                    State::Pending,
                    State::Approved,
                    State::Denied,
                    State::Closed,
                    State::Unknown,
                ]
                .map(|item| state(language, item)),
            );
            words.extend([Decision::Approve, Decision::Deny].map(|item| meaning(language, item)));
            words
        };
        let english = words(UiLanguage::English);
        for (index, word) in english.iter().enumerate() {
            assert!(!english[..index].contains(word), "{word}");
        }
        for language in [UiLanguage::German, UiLanguage::Japanese, UiLanguage::Hindi] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
    }
}
