//! `harw device approve` without an ID: the questions in the terminal.
//!
//! The harmless option is always first and preselected. Only the second
//! question of a decision records it, and it records it once.

use harw_protocol::{
    device_access::{Approval, AssistantAccess, Choice, End, Kind, Reply, Row, State, Term},
    uia::AssistantCapability,
};
use harw_session_host::HostError;
use harw_tui::terminal_choice::TerminalChoice;
use harw_types::PermissionTier;

use super::{
    gate::{Gate, Listing, Offer, Trouble, decided, offer, prepared},
    words::{DAY, Words},
};
use crate::{
    device_access::StandingAccess,
    personal_uia_grant::{ReviewedGrant, revoke_reviewed},
};

const DURATIONS: [Term; 6] = [
    Term::Seconds(DAY),
    Term::Seconds(7 * DAY),
    Term::Seconds(30 * DAY),
    Term::Seconds(90 * DAY),
    Term::Seconds(365 * DAY),
    Term::UntilRevoked,
];
const ROLES: [PermissionTier; 3] = [
    PermissionTier::Observer,
    PermissionTier::Operator,
    PermissionTier::Maintainer,
];

/// The usual durations with `first` at the top.
pub(super) fn durations(first: Term) -> Vec<Term> {
    std::iter::once(first)
        .chain(DURATIONS.into_iter().filter(|term| *term != first))
        .collect()
}

/// One question. `keys` explains the keys at its foot.
pub(super) struct Question {
    pub(super) title: String,
    pub(super) text: Option<String>,
    pub(super) details: Vec<String>,
    pub(super) keys: String,
}

impl Question {
    pub(super) fn request(words: Words, details: Vec<String>) -> Self {
        Self {
            title: words.text("device_access.title", "Request for device access"),
            text: Some(words.text("device_access.ask", "Allow this access?")),
            details,
            keys: step_keys(words),
        }
    }

    pub(super) fn text(mut self, text: String) -> Self {
        self.text = Some(text);
        self
    }

    /// The value of the chosen option, or `None` when the question was left.
    pub(super) fn ask<T>(
        self,
        gate: &Gate<'_>,
        options: Vec<(T, String)>,
    ) -> Result<Option<T>, String> {
        let (values, options): (Vec<T>, Vec<String>) = options.into_iter().unzip();
        let chosen = gate.screen.choose(&TerminalChoice {
            title: self.title,
            question: self.text,
            details: self.details,
            options,
            hint: self.keys,
        })?;
        Ok(chosen.and_then(|index| values.into_iter().nth(index)))
    }
}

pub(super) fn step_keys(words: Words) -> String {
    words.text(
        "device_access.keys_step",
        "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc back",
    )
}

fn back(words: Words) -> String {
    words.text("device_access.option_back", "Back")
}

/// How the second question ended.
pub(super) enum Answer {
    Back,
    Trouble(Trouble),
    Decided(Row),
}

/// Checks `choice`, shows what it changes and asks once more. Only the explicit
/// answer decides.
pub(super) fn confirm(
    gate: &Gate<'_>,
    row: &Row,
    choice: &Choice,
    withheld: &[AssistantCapability],
) -> Result<Answer, String> {
    let words = gate.words;
    let reviewed = match gate.review(row, choice) {
        Ok(reviewed) => reviewed,
        Err(trouble) => return Ok(Answer::Trouble(trouble)),
    };
    let mut details = words.device_lines(row);
    details.extend(words.effect(row, reviewed.before.as_ref(), &reviewed.after));
    if matches!(choice, Choice::Approve(_)) {
        details.extend(words.withheld(withheld));
    }
    let yes = match &reviewed.after {
        Choice::Approve(approval) => words.with(
            "device_access.confirm_approve",
            "Approve now: {duration}",
            &[("duration", &words.term(approval.term))],
        ),
        Choice::Refuse => words.text("device_access.confirm_refuse", "Refuse now"),
    };
    let question = Question::request(words, details).text(words.text(
        "device_access.ask_confirm",
        "Please check once more. Nothing is decided yet.",
    ));
    if question.ask(gate, vec![(false, back(words)), (true, yes)])? != Some(true) {
        return Ok(Answer::Back);
    }
    Ok(match gate.decide(reviewed) {
        Ok(row) => Answer::Decided(row),
        Err(trouble) => Answer::Trouble(trouble),
    })
}

/// Asks for a duration, `first` preselected.
pub(super) fn duration(
    gate: &Gate<'_>,
    question: Question,
    first: Term,
) -> Result<Option<Term>, String> {
    let options = durations(first)
        .into_iter()
        .map(|term| (term, gate.words.term(term)))
        .collect();
    question.ask(gate, options)
}

enum Entry {
    Request(Box<Row>),
    Revoke,
    Defaults,
    Leave,
}

/// The list, until it is left.
pub(super) fn run(gate: &Gate<'_>) -> Result<(), String> {
    let words = gate.words;
    let mut note = None;
    loop {
        let listing = gate.list().map_err(|trouble| gate.explain(trouble, ""))?;
        let mut options: Vec<_> = listing
            .rows
            .iter()
            .filter(|row| row.state == State::Open)
            .map(|row| {
                let text = format!("{}: {}", words.kind_short(row.kind), Words::name(row));
                (Entry::Request(Box::new(row.clone())), text)
            })
            .collect();
        let mut details: Vec<String> = note.take().into_iter().collect();
        if options.is_empty() {
            details.push(words.text("device_access.list_empty", "No request is waiting."));
        }
        // Before the first start of the server there is nothing to change.
        if !gate.no_server_yet() {
            options.push((
                Entry::Revoke,
                words.text("device_access.revoke_option", "Revoke access"),
            ));
            options.push((
                Entry::Defaults,
                words.text("device_access.default_option", "Default duration per role"),
            ));
        }
        options.push((Entry::Leave, back(words)));
        let question = Question {
            title: words.text("device_access.list_title", "Requests for device access"),
            text: None,
            details,
            keys: words.text(
                "device_access.list_keys",
                "↑↓ select · Enter details · Esc quit",
            ),
        };
        note = match question.ask(gate, options)? {
            None | Some(Entry::Leave) => return Ok(()),
            Some(Entry::Request(row)) => request(gate, &row)?,
            Some(Entry::Revoke) => revoke(gate)?,
            Some(Entry::Defaults) => defaults(gate, &listing)?,
        };
        // The questions use their own screen, so the result is also printed.
        if let Some(note) = &note {
            gate.screen.say(note);
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Later,
    Approve,
    Duration,
    Change,
    Refuse,
}

/// One request. Returns the line that says what became of it.
fn request(gate: &Gate<'_>, row: &Row) -> Result<Option<String>, String> {
    let words = gate.words;
    let name = Words::name(row);
    let approvals = match gate.approvals(row) {
        Ok(approvals) => approvals,
        Err(trouble) => return Ok(Some(gate.explain(trouble, &name))),
    };
    let mut offer = offer(row, approvals);
    let mut changed = false;
    loop {
        let mut details = words.request(row);
        let mut options = vec![(
            Step::Later,
            words.text("device_access.option_later", "Later"),
        )];
        match &offer {
            None => details.push(words.only_refuse()),
            Some(offer) => {
                details.push(words.suggested(row.proposed));
                details.extend(words.withheld(&offer.withheld));
                if changed {
                    details.push(words.text("device_access.after", "Afterwards:"));
                    details.extend(words.approval(row, &offer.approval));
                }
                if offer.approval.validate().is_ok() {
                    options.push((
                        Step::Approve,
                        words.with(
                            "device_access.option_approve",
                            "Approve: {duration}",
                            &[("duration", &words.term(offer.approval.term))],
                        ),
                    ));
                }
                if !offer.endless {
                    options.push((
                        Step::Duration,
                        words.text("device_access.option_duration", "Choose another duration"),
                    ));
                }
                options.push((
                    Step::Change,
                    words.text("device_access.option_change", "Change role or permissions"),
                ));
            }
        }
        options.push((
            Step::Refuse,
            words.text("device_access.option_refuse", "Refuse"),
        ));
        let mut question = Question::request(words, details);
        question.keys = words.text(
            "device_access.keys_ask",
            "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc later",
        );
        let step = question.ask(gate, options)?.unwrap_or(Step::Later);
        let (choice, withheld) = match (step, &mut offer) {
            (Step::Later, _) => return Ok(None),
            (Step::Refuse, _) => (Choice::Refuse, Vec::new()),
            (Step::Approve, Some(offer)) => (
                Choice::Approve(offer.approval.clone()),
                offer.withheld.clone(),
            ),
            (Step::Duration, Some(offer)) => {
                let question = Question::request(words, words.device_lines(row)).text(words.text(
                    "device_access.ask_duration",
                    "How long should this access last?",
                ));
                if let Some(term) = duration(gate, question, offer.approval.term)? {
                    changed |= term != offer.approval.term;
                    offer.approval.term = term;
                }
                continue;
            }
            (Step::Change, Some(offer)) => {
                if let Some(approval) = change(gate, row, offer)? {
                    offer.approval = approval;
                    changed = true;
                }
                continue;
            }
            (Step::Approve | Step::Duration | Step::Change, None) => continue,
        };
        match confirm(gate, row, &choice, &withheld)? {
            Answer::Back => {}
            Answer::Trouble(trouble) => return Ok(Some(gate.explain(trouble, &name))),
            Answer::Decided(row) if choice == Choice::Refuse => {
                return Ok(Some(words.result(&row)));
            }
            Answer::Decided(row) => return Ok(Some(gate.settle(row).note)),
        }
    }
}

#[derive(Clone, Copy)]
enum Toggle {
    Next,
    Role(PermissionTier),
    Right(AssistantCapability),
}

/// Another role, or fewer rights than were asked for. Rights that only owner
/// devices may have are named, never offered.
fn change(gate: &Gate<'_>, row: &Row, offer: &Offer) -> Result<Option<Approval>, String> {
    let words = gate.words;
    let asked = row.assistant.as_ref().filter(|_| row.kind != Kind::Join);
    let offered: Vec<AssistantCapability> = asked
        .into_iter()
        .flat_map(|assistant| assistant.permissions.iter().copied())
        .filter(|right| !offer.withheld.contains(right))
        .collect();
    let mut draft = offer.approval.clone();
    let mut hint = None;
    loop {
        let marked = |on: bool, text: String| format!("[{}] {text}", if on { 'x' } else { ' ' });
        let mut options = vec![(
            Toggle::Next,
            words.text("device_access.option_next", "Continue with this choice"),
        )];
        if draft.role.is_some() {
            options.extend(ROLES.map(|role| {
                let text = marked(draft.role == Some(role), words.role(Some(role)));
                (Toggle::Role(role), text)
            }));
        }
        let has = |draft: &Approval, right: AssistantCapability| {
            draft
                .assistant
                .as_ref()
                .is_some_and(|assistant| assistant.permissions.contains(&right))
        };
        options.extend(offered.iter().map(|right| {
            let text = marked(has(&draft, *right), words.permission(*right));
            (Toggle::Right(*right), text)
        }));
        let mut details = words.device_lines(row);
        details.extend(words.withheld(&offer.withheld));
        details.extend(hint.take());
        let question = Question::request(words, details)
            .text(words.text("device_access.ask_rights", "What may this device do?"));
        match question.ask(gate, options)? {
            None => return Ok(None),
            Some(Toggle::Next) if draft.validate().is_ok() => return Ok(Some(draft)),
            Some(Toggle::Next) => {
                hint = Some(words.text(
                    "device_access.note_nothing_chosen",
                    "Choose at least one permission or a role.",
                ));
            }
            Some(Toggle::Role(role)) => draft.role = Some(role),
            Some(Toggle::Right(right)) => {
                let permissions: Vec<_> = offered
                    .iter()
                    .copied()
                    .filter(|other| has(&draft, *other) != (*other == right))
                    .collect();
                draft.assistant =
                    asked
                        .filter(|_| !permissions.is_empty())
                        .map(|assistant| AssistantAccess {
                            instance: assistant.instance.clone(),
                            name: assistant.name.clone(),
                            permissions,
                        });
            }
        }
    }
}

/// The suggested duration of one role. It changes no existing access.
fn defaults(gate: &Gate<'_>, listing: &Listing) -> Result<Option<String>, String> {
    let words = gate.words;
    let line = |key: &str, english: &'static str, role, term| {
        words.with(
            key,
            english,
            &[
                ("role", &words.role(Some(role))),
                ("duration", &words.term(term)),
            ],
        )
    };
    let title = words.text("device_access.default_option", "Default duration per role");
    let mut options = vec![(None, back(words))];
    options.extend(
        listing
            .defaults
            .iter()
            // An owner role has no end.
            .filter(|(role, _)| *role != PermissionTier::Owner)
            .map(|(role, term)| {
                let text = line(
                    "device_access.default_row",
                    "{role}: {duration}",
                    *role,
                    *term,
                );
                (Some((*role, *term)), text)
            }),
    );
    let question = Question {
        title: title.clone(),
        text: None,
        details: Vec::new(),
        keys: step_keys(words),
    };
    let Some(Some((role, present))) = question.ask(gate, options)? else {
        return Ok(None);
    };
    let question = Question {
        title,
        text: Some(words.with(
            "device_access.default_ask",
            "Which duration should be suggested for {role}?",
            &[("role", &words.role(Some(role)))],
        )),
        details: Vec::new(),
        keys: step_keys(words),
    };
    let Some(term) = duration(gate, question, present)?.filter(|term| *term != present) else {
        return Ok(None);
    };
    // Defaults need no running server, so no worker lock is taken.
    let saved = gate.call(Kind::Access, decided, |owner| {
        owner.set_default(role, term, listing.revision)
    });
    let saved = match saved {
        Err(Trouble::Uncertain) => match gate.list() {
            Ok(now) if now.term(role) == term => Ok(()),
            _ => Err(Trouble::Unreadable),
        },
        other => other.map(drop),
    };
    Ok(Some(match saved {
        Ok(()) => line(
            "device_access.default_saved",
            "Saved. {role}: {duration}",
            role,
            term,
        ),
        Err(Trouble::Changed) => words.text(
            "device_access.default_changed",
            "The durations were changed elsewhere. Nothing was saved. Please look at them again.",
        ),
        Err(trouble) => gate.explain(trouble, ""),
    }))
}

/// Ends the access of one device to one assistant. The device itself is ended
/// with `harw device revoke`.
fn revoke(gate: &Gate<'_>) -> Result<Option<String>, String> {
    let words = gate.words;
    let Ok(stored) = gate.owner().and_then(|owner| owner.accesses()) else {
        return Ok(Some(gate.explain(Trouble::Unreadable, "")));
    };
    let now = jiff::Timestamp::now().as_second();
    let mut options = vec![(None, back(words))];
    options.extend(
        stored
            .rows
            .into_iter()
            // Without a review nothing can be revoked, as after the end of the role.
            .filter(|access| {
                access.reviewed.is_some() && !matches!(access.end, End::At(unix) if unix <= now)
            })
            .map(|access| {
                let text = format!("{}: {}", access_name(&access), words.end(Some(access.end)));
                (Some(access), text)
            }),
    );
    let mut details = Vec::new();
    if options.len() == 1 {
        details.push(words.text(
            "device_access.revoke_empty",
            "No device has an access that could be revoked.",
        ));
    }
    if !stored.complete {
        details.push(incomplete(words));
    }
    let title = words.text("device_access.revoke_option", "Revoke access");
    let question = Question {
        title: title.clone(),
        text: Some(words.text("device_access.revoke_choose", "Which access should end?")),
        details,
        keys: step_keys(words),
    };
    let Some(Some(access)) = question.ask(gate, options)? else {
        return Ok(None);
    };
    let name = access_name(&access);
    let question = Question {
        title,
        text: Some(words.with(
            "device_access.revoke_ask",
            "Revoke the access of {name}?",
            &[("name", &name)],
        )),
        details: vec![
            words.device(&access.label),
            words.device_id(access.device.as_str()),
            words.assistant(&access.access),
            words.access_end(access.end),
            words.text(
                "device_access.revoke_effect",
                "The device loses this access at once. It can ask for it again later.",
            ),
        ],
        keys: step_keys(words),
    };
    let options = vec![
        (false, back(words)),
        (
            true,
            words.text("device_access.revoke_confirm", "Revoke now"),
        ),
    ];
    if question.ask(gate, options)? != Some(true) {
        return Ok(None);
    }
    let Some(reviewed) = &access.reviewed else {
        return Ok(Some(gate.explain(Trouble::Unchecked, &name)));
    };
    let result = match revoke_once(gate, reviewed) {
        Err(error) => decided(error),
        Ok(()) => return Ok(Some(revoked(words, &name))),
    };
    if result == Trouble::Uncertain
        && gate
            .owner()
            .and_then(|owner| owner.accesses())
            .is_ok_and(|now| {
                now.complete
                    && !now.rows.iter().any(|row| {
                        row.device == access.device && row.access.instance == access.access.instance
                    })
            })
    {
        return Ok(Some(revoked(words, &name)));
    }
    Ok(Some(gate.explain(result, &name)))
}

/// Sent once, and only while everything the question showed is unchanged.
fn revoke_once(gate: &Gate<'_>, reviewed: &ReviewedGrant) -> Result<(), HostError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| HostError::Busy("no runtime".into()))?;
    runtime
        .block_on(revoke_reviewed(gate.home, reviewed))
        .map(drop)
}

fn revoked(words: Words, name: &str) -> String {
    words.with(
        "device_access.revoke_done",
        "{name}: the access is revoked.",
        &[("name", name)],
    )
}

pub(super) fn incomplete(words: Words) -> String {
    words.text(
        "device_access.access_incomplete",
        "Not every assistant could be read. Some may be missing here.",
    )
}

fn access_name(access: &StandingAccess) -> String {
    format!(
        "{} – {}",
        super::clean(&access.label),
        super::clean(&access.access.name)
    )
}

/// Asks the server for `access` in the name of the new device.
pub(super) fn ask_for(
    gate: &Gate<'_>,
    row: &Row,
    access: &AssistantAccess,
) -> Result<Row, Trouble> {
    let reply = gate.call(Kind::Access, prepared, |owner| {
        owner.request_access(&row.subject.device, &access.instance, &access.permissions)
    })?;
    match reply {
        Reply::Row { row, .. } => Ok(row),
        _ => Err(Trouble::Unchecked),
    }
}
