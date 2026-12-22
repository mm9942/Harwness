//! `harw device requests`, `approve ID` and `refuse ID`.

use std::{
    io::{self, IsTerminal as _},
    path::Path,
};

use harw_protocol::device_access::{Approval, Choice, RequestId, Row, State, Term};
use serde_json::json;

use super::{
    console::{Console, own_key},
    gate::{Gate, Listing, Trouble, offer},
    menu,
    words::Words,
};
use crate::{cli::GlobalArgs, output::Printer};

/// Runs `call` with the real terminal and the key of this server.
pub(super) fn with_gate<T>(
    g: &GlobalArgs,
    home: &Path,
    dir: &Path,
    call: impl FnOnce(&Gate<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let words = Words::of(home);
    let console = Console {
        words,
        json: g.json,
    };
    let key = || own_key(home);
    call(&Gate::new(home, dir, words, &console, &key))
}

/// Lists all requests and changes nothing.
pub(super) fn show(g: &GlobalArgs, home: &Path, dir: &Path) -> Result<(), String> {
    let (text, json) = with_gate(g, home, dir, |gate| {
        let listing = gate.list().map_err(|trouble| gate.explain(trouble, ""))?;
        Ok((list_text(gate.words, &listing), list_json(&listing)))
    })?;
    Printer::new(g.output()).value(&text, json)
}

fn list_text(words: Words, listing: &Listing) -> String {
    if listing.rows.is_empty() {
        return words.text("device_access.list_empty", "No request is waiting.");
    }
    let mut blocks = vec![words.text("device_access.list_title", "Requests for device access")];
    blocks.extend(listing.rows.iter().map(|row| words.listed(row).join("\n  ")));
    blocks.join("\n\n")
}

pub(super) fn list_json(listing: &Listing) -> serde_json::Value {
    json!({
        "revision": listing.revision,
        "defaults": listing.defaults,
        "requests": listing.rows,
    })
}

/// Without an ID the questions in the terminal, with one the script form.
pub(super) fn approve(
    g: &GlobalArgs,
    home: &Path,
    dir: &Path,
    id: Option<&str>,
    term: Option<Term>,
    confirm: Option<&str>,
) -> Result<(), String> {
    let Some(id) = id else {
        // Before anything is read, also before the list.
        if g.json || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(Words::of(home).with(
                "device_access.needs_terminal",
                "This command asks questions and needs a terminal. In a script use: {command}",
                &[("command", "harw device approve ID --for 30d")],
            ));
        }
        return with_gate(g, home, dir, menu::run);
    };
    let outcome = with_gate(g, home, dir, |gate| approve_one(gate, id, term, confirm))?;
    Printer::new(g.output()).value(&outcome.text(), outcome.json())
}

/// Refuses one request. It grants nothing, so it asks nothing.
pub(super) fn refuse(g: &GlobalArgs, home: &Path, dir: &Path, id: &str) -> Result<(), String> {
    let outcome = with_gate(g, home, dir, |gate| refuse_one(gate, id))?;
    Printer::new(g.output()).value(&outcome.text(), outcome.json())
}

/// What a script command showed or did.
pub(super) struct Outcome {
    pub(super) row: Row,
    before: Option<Approval>,
    after: Choice,
    withheld: Vec<harw_protocol::uia::AssistantCapability>,
    /// What `--confirm` must repeat. Only for a preview.
    pub(super) confirm: Option<String>,
    lines: Vec<String>,
}

impl Outcome {
    fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub(super) fn json(&self) -> serde_json::Value {
        json!({
            "id": self.row.id,
            "state": self.row.state,
            "device": self.row.subject.device.as_str(),
            "changed": self.confirm.is_none(),
            "before": self.before,
            "after": self.after,
            "withheld": self.withheld,
            "confirm": self.confirm,
        })
    }
}

/// The request behind a typed ID, still open.
fn open_row(gate: &Gate<'_>, id: &str) -> Result<Row, String> {
    let row = RequestId::parse(id)
        .map_err(|_| Trouble::Missing)
        .and_then(|id| gate.row(&id))
        .map_err(|trouble| gate.explain(trouble, ""))?;
    if row.state == State::Open {
        Ok(row)
    } else {
        Err(gate.words.result(&row))
    }
}

/// A preview, or with the matching `confirm` exactly one decision.
pub(super) fn approve_one(
    gate: &Gate<'_>,
    id: &str,
    term: Option<Term>,
    confirm: Option<&str>,
) -> Result<Outcome, String> {
    let words = gate.words;
    let term = term.ok_or_else(|| {
        words.text(
            "device_access.term_missing",
            "Say how long the access should last: --for 30d or --until-revoked.",
        )
    })?;
    let row = open_row(gate, id)?;
    let name = Words::name(&row);
    let failed = |trouble| match trouble {
        Trouble::Changed => words.text(
            "device_access.confirm_stale",
            "The request changed since the preview. Nothing was decided. Please look at it again.",
        ),
        trouble => gate.explain(trouble, &name),
    };
    let approvals = gate.approvals(&row).map_err(failed)?;
    let mut offer = offer(&row, approvals).ok_or_else(|| words.only_refuse())?;
    if offer.endless && term != Term::UntilRevoked {
        return Err(words.text(
            "device_access.owner_term",
            "This is an owner device. Its access lasts until revoked. Use --until-revoked.",
        ));
    }
    offer.approval.term = term;
    if offer.approval.role.is_some() {
        // Only the role of a combined request. Rights need their own look.
        offer.approval.assistant = None;
        offer.withheld.clear();
    }
    let mut lines = vec![words.kind(row.kind)];
    lines.extend(words.device_lines(&row));
    if offer.approval.validate().is_err() {
        return Err(words
            .withheld(&offer.withheld)
            .into_iter()
            .chain([words.text(
                "device_access.note_nothing_chosen",
                "Choose at least one permission or a role.",
            )])
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let reviewed = gate
        .review(&row, &Choice::Approve(offer.approval))
        .map_err(failed)?;
    lines.extend(words.effect(&row, reviewed.before.as_ref(), &reviewed.after));
    lines.extend(words.withheld(&offer.withheld));
    let digest = reviewed.digest.to_string();
    let (before, after) = (reviewed.before.clone(), reviewed.after.clone());
    let Some(given) = confirm else {
        lines.push(words.with(
            "device_access.preview_only",
            "Preview only: nothing was changed. To carry it out, repeat the command with --confirm {digest}",
            &[("digest", &digest)],
        ));
        return Ok(Outcome {
            row,
            before,
            after,
            withheld: offer.withheld,
            confirm: Some(digest),
            lines,
        });
    };
    if given != digest {
        return Err(failed(Trouble::Changed));
    }
    let settled = gate.settle(gate.decide(reviewed).map_err(failed)?);
    if !matches!(settled.row.state, State::Applying | State::Applied) {
        return Err(settled.note);
    }
    lines.push(settled.note);
    Ok(Outcome {
        row: settled.row,
        before,
        after,
        withheld: offer.withheld,
        confirm: None,
        lines,
    })
}

pub(super) fn refuse_one(gate: &Gate<'_>, id: &str) -> Result<Outcome, String> {
    let row = open_row(gate, id)?;
    let name = Words::name(&row);
    let failed = |trouble| gate.explain(trouble, &name);
    let reviewed = gate.review(&row, &Choice::Refuse).map_err(failed)?;
    let before = reviewed.before.clone();
    let row = gate.decide(reviewed).map_err(failed)?;
    let note = gate.words.result(&row);
    if row.state != State::Refused {
        return Err(note);
    }
    Ok(Outcome {
        row,
        before,
        after: Choice::Refuse,
        withheld: Vec::new(),
        confirm: None,
        lines: vec![note],
    })
}
