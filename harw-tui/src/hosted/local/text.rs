//! Texts of the local view. Names and texts of the store are inserted as
//! arguments and never looked up. The renderer escapes every line.

use jiff::{Timestamp, tz::TimeZone};

use super::{
    Access, Change, Definition, Effect, LocalError, LocalMode, Place, Processor, RecordRow,
    RecordUse, SpaceRow, Summary, ThreadRow, Transcript,
    screen::{EditKind, Notice, OpenRecord, Wait},
};
use crate::{
    hosted::personal::clean,
    i18n::{tr, tr_args},
};

/// A name on one line. A line break in it cannot start a line of its own.
pub(super) fn one_line(value: &str) -> String {
    clean(value).replace('\n', " ")
}

/// Date and time of this device.
pub(super) fn date(at: Timestamp) -> String {
    at.to_zoned(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

pub(super) fn mode_name(mode: LocalMode) -> &'static str {
    match mode {
        LocalMode::Local => tr("uia_local.mode_local", "Local"),
        LocalMode::Private => tr("uia_local.mode_private", "Private"),
        LocalMode::Temporary => tr("uia_local.mode_temporary", "Temporary"),
    }
}

pub(super) fn mode_line(mode: LocalMode) -> &'static str {
    match mode {
        LocalMode::Local => tr(
            "uia_local.mode_local_line",
            "Stays on this device. If you choose an API model, it receives your question and the memories you add to it.",
        ),
        LocalMode::Private => tr(
            "uia_local.mode_private_line",
            "Only a model inside this program answers. Nothing leaves this device.",
        ),
        LocalMode::Temporary => tr(
            "uia_local.mode_temporary_line",
            "Nothing is saved. The conversation ends when you leave this view. If you choose an API model, it receives your questions.",
        ),
    }
}

/// Where a question goes. The address comes first, so that a narrow window
/// never hides it behind the name of the model.
pub(super) fn destination(processor: &Processor) -> String {
    let (provider, model) = (one_line(&processor.provider), one_line(&processor.model));
    match &processor.place {
        Place::InProcess => tr_args(
            "uia_local.destination_inside",
            "Inside this program · {provider} / {model}",
            &[("provider", &provider), ("model", &model)],
        ),
        Place::Api { endpoint } => tr_args(
            "uia_local.destination_api",
            "Sent to {endpoint} · {provider} / {model}",
            &[
                ("endpoint", &one_line(endpoint)),
                ("provider", &provider),
                ("model", &model),
            ],
        ),
    }
}

pub(super) fn no_model() -> &'static str {
    tr("uia_local.destination_none", "No model chosen")
}

pub(super) fn host_line(summary: Option<&Summary>) -> String {
    let Some(summary) = summary else {
        return tr(
            "uia_local.host_unknown",
            "Device and assistant are not loaded yet",
        )
        .to_owned();
    };
    let line = tr_args(
        "uia_local.host",
        "Device {host} · Assistant {assistant}",
        &[
            ("host", &one_line(&summary.host)),
            ("assistant", &one_line(&summary.assistant)),
        ],
    );
    match summary.definition {
        Definition::Installed => line,
        Definition::LastVerified(at) => format!(
            "{line} · {}",
            tr_args(
                "uia_local.verified",
                "last verified {date}",
                &[("date", &date(at))],
            )
        ),
    }
}

pub(super) fn thread_row(row: &ThreadRow) -> String {
    let name = one_line(&row.name);
    let count = row.turns.to_string();
    match row.last {
        Some(at) => tr_args(
            "uia_local.row_thread",
            "{name} · Questions: {count} · {date}",
            &[("name", &name), ("count", &count), ("date", &date(at))],
        ),
        None => tr_args(
            "uia_local.row_thread_empty",
            "{name} · Questions: {count}",
            &[("name", &name), ("count", &count)],
        ),
    }
}

pub(super) fn space_row(row: &SpaceRow) -> String {
    let mut parts = vec![one_line(&row.name)];
    parts.push(match row.records {
        Some(count) => tr_args(
            "uia_local.row_records",
            "Memories: {count}",
            &[("count", &count.to_string())],
        ),
        None => tr(
            "uia_local.row_records_unknown",
            "Number of memories unknown",
        )
        .to_owned(),
    });
    for (shown, label) in [
        (row.reads, tr("uia_local.row_reads", "used for reading")),
        (
            row.writes,
            tr("uia_local.row_writes", "receives new memories"),
        ),
        (row.read_only, tr("uia_local.row_read_only", "read only")),
        (!row.online, tr("uia_local.row_offline", "switched off")),
    ] {
        if shown {
            parts.push(label.to_owned());
        }
    }
    parts.join(" · ")
}

pub(super) fn record_row(row: &RecordRow, now: Timestamp) -> String {
    let access = match row.access {
        Access::Until(until) if until > now => tr_args(
            "uia_local.row_open_until",
            "readable until {date}",
            &[("date", &date(until))],
        ),
        Access::Until(_) | Access::Closed => {
            tr("uia_local.row_closed", "locked, Enter allows reading").to_owned()
        }
    };
    format!(
        "{} · {} · {access}",
        one_line(&row.fact),
        version(row.revision.get(), row.updated)
    )
}

pub(super) fn version(revision: u64, updated: Timestamp) -> String {
    tr_args(
        "uia_local.version",
        "Version {revision} of {date}",
        &[
            ("revision", &revision.to_string()),
            ("date", &date(updated)),
        ],
    )
}

/// One chosen record with its exact version.
pub(super) fn record_use(record: &RecordUse) -> String {
    tr_args(
        "uia_local.record_use",
        "{space} / {fact}, version {revision}",
        &[
            ("space", &one_line(&record.space)),
            ("fact", &one_line(&record.fact)),
            ("revision", &record.revision.to_string()),
        ],
    )
}

pub(super) fn record_title(open: &OpenRecord) -> String {
    tr_args(
        "uia_local.page_record",
        "Memory {fact} in {space}",
        &[
            ("fact", &one_line(&open.fact)),
            ("space", &one_line(&open.space)),
        ],
    )
}

pub(super) fn editor_label(kind: &EditKind) -> String {
    match kind {
        EditKind::Thread => tr(
            "uia_local.edit_thread",
            "Name of the conversation · Enter Open",
        )
        .to_owned(),
        EditKind::Space => {
            tr("uia_local.edit_space", "Name of the space · Enter Review").to_owned()
        }
        EditKind::Fact { .. } => {
            tr("uia_local.edit_fact", "Name of the memory · Enter Continue").to_owned()
        }
        EditKind::Text { fact, .. } => tr_args(
            "uia_local.edit_text",
            "Memory {fact} · Enter Review · Ctrl+J New line",
            &[("fact", &one_line(fact))],
        ),
    }
}

pub(super) fn transcript(value: Transcript) -> String {
    match value {
        Transcript::Keep => tr(
            "uia_local.transcript_keep",
            "Questions and answers stay on this device until you remove them.",
        )
        .to_owned(),
        Transcript::Days(days) => tr_args(
            "uia_local.transcript_days",
            "Questions and answers stay on this device. Days until they are removed: {days}",
            &[("days", &days.to_string())],
        ),
        Transcript::Off => not_kept().to_owned(),
    }
}

pub(super) fn not_kept() -> &'static str {
    tr(
        "uia_local.transcript_off",
        "Questions and answers are not saved.",
    )
}

pub(super) fn expires(at: Timestamp) -> String {
    tr_args(
        "uia_local.review_expires",
        "Valid until {date} and only once.",
        &[("date", &date(at))],
    )
}

/// What a change does, without the text of the memory.
pub(super) fn change(change: &Change) -> String {
    match change {
        Change::CreateSpace { space } => tr_args(
            "uia_local.change_create",
            "Create the space {space}",
            &[("space", &one_line(space))],
        ),
        Change::Save {
            space,
            fact,
            expected: None,
            ..
        } => tr_args(
            "uia_local.change_save_new",
            "Save the new memory {fact} in {space}",
            &[("fact", &one_line(fact)), ("space", &one_line(space))],
        ),
        Change::Save {
            space,
            fact,
            expected: Some(revision),
            ..
        } => tr_args(
            "uia_local.change_save",
            "Replace version {revision} of the memory {fact} in {space}",
            &[
                ("revision", &revision.to_string()),
                ("fact", &one_line(fact)),
                ("space", &one_line(space)),
            ],
        ),
        Change::Release { space, fact } => tr_args(
            "uia_local.change_release",
            "Allow this device to read the memory {fact} in {space}",
            &[("fact", &one_line(fact)), ("space", &one_line(space))],
        ),
        Change::Forget {
            space,
            fact,
            expected,
        } => tr_args(
            "uia_local.change_forget",
            "Forget version {revision} of the memory {fact} in {space}",
            &[
                ("revision", &expected.to_string()),
                ("fact", &one_line(fact)),
                ("space", &one_line(space)),
            ],
        ),
    }
}

pub(super) fn effect(effect: &Effect) -> String {
    match effect {
        Effect::Reads { space } => tr_args(
            "uia_local.effect_reads",
            "Questions may use memories from the space {space}.",
            &[("space", &one_line(space))],
        ),
        Effect::WritesTo {
            space,
            replaces: None,
        } => tr_args(
            "uia_local.effect_writes",
            "New memories go to the space {space}.",
            &[("space", &one_line(space))],
        ),
        Effect::WritesTo {
            space,
            replaces: Some(old),
        } => tr_args(
            "uia_local.effect_writes_instead",
            "New memories go to the space {space} instead of {old}.",
            &[("space", &one_line(space)), ("old", &one_line(old))],
        ),
        Effect::MaySave { space, until } => tr_args(
            "uia_local.effect_may_save",
            "This device may save in the space {space} until {date}.",
            &[("space", &one_line(space)), ("date", &date(*until))],
        ),
        Effect::MayRead { space, fact, until } => tr_args(
            "uia_local.effect_may_read",
            "This device may read the memory {fact} in {space} until {date}.",
            &[
                ("fact", &one_line(fact)),
                ("space", &one_line(space)),
                ("date", &date(*until)),
            ],
        ),
        Effect::ReadEnds => tr(
            "uia_local.effect_read_ends",
            "The permission to read this memory ends.",
        )
        .to_owned(),
        Effect::RemovesRecords(count) => tr_args(
            "uia_local.effect_removes_records",
            "Memories that depend on it and are removed: {count}",
            &[("count", &count.to_string())],
        ),
        Effect::RemovesTurns(count) => tr_args(
            "uia_local.effect_removes_turns",
            "Saved questions that used it and are removed: {count}",
            &[("count", &count.to_string())],
        ),
    }
}

pub(super) fn wait(wait: Wait) -> &'static str {
    match wait {
        Wait::Opening => tr("uia_local.wait_opening", "Opening the local store…"),
        Wait::Loading => tr("uia_local.wait_loading", "Loading…"),
        Wait::Preparing => tr(
            "uia_local.wait_preparing",
            "Preparing the review. Nothing is sent yet.",
        ),
        Wait::Confirming => tr(
            "uia_local.wait_confirming",
            "Waiting for the answer. This can take a few minutes.",
        ),
        Wait::Reviewing => tr(
            "uia_local.wait_reviewing",
            "Preparing the review. Nothing is changed yet.",
        ),
        Wait::Applying => tr("uia_local.wait_applying", "Applying the change…"),
    }
}

pub(super) fn notice(notice: Notice) -> String {
    match notice {
        Notice::Error(value) => error(value),
        Notice::ChooseModel => tr(
            "uia_local.notice_choose_model",
            "Choose a model with F3 first. Nothing was sent.",
        ),
        Notice::Limit(limit) => {
            return tr_args(
                "uia_local.notice_limit",
                "Up to {max} bytes · No control characters",
                &[("max", &limit.to_string())],
            );
        }
        Notice::Name => tr(
            "uia_local.notice_name",
            "Use up to 60 lowercase letters without accents, digits and hyphens. Do not start with a hyphen.",
        ),
        Notice::Taken => tr(
            "uia_local.notice_taken",
            "This name is already in use. Choose another one.",
        ),
        Notice::PicksFull => {
            return tr_args(
                "uia_local.notice_picks_full",
                "One question can use up to {max} memories.",
                &[(
                    "max",
                    &harw_memory::routing::federation::MAX_SELECTION.to_string(),
                )],
            );
        }
        Notice::PickAdded => tr(
            "uia_local.notice_pick_added",
            "Your next question uses this memory.",
        ),
        Notice::PickRemoved => tr(
            "uia_local.notice_pick_removed",
            "Your next question does not use this memory.",
        ),
        Notice::NoPrevious => tr(
            "uia_local.notice_no_previous",
            "There is no saved question to continue.",
        ),
        Notice::Hold => tr(
            "uia_local.notice_hold",
            "This step is already confirmed. Wait for its outcome.",
        ),
        Notice::Done => tr("uia_local.notice_done", "The change is saved."),
        Notice::ChangeUnknown => tr(
            "uia_local.notice_change_unknown",
            "It is unknown whether the change was saved. Check the list. It is not repeated.",
        ),
    }
    .to_owned()
}

pub(super) fn error(error: LocalError) -> &'static str {
    match error {
        LocalError::NoAssistant => tr(
            "uia_local.error_no_assistant",
            "This device does not know an assistant yet. Set one up here, or choose your assistant once while this device is connected to it. After that, local conversations work here without a connection.",
        ),
        LocalError::NeedsChoice => tr(
            "uia_local.error_needs_choice",
            "More than one assistant or device is possible here. Leave this view and start harw uia local. It lists the choices.",
        ),
        LocalError::NoModel => tr(
            "uia_local.error_no_model",
            "There is no usable model on this device for this mode.",
        ),
        LocalError::Unsupported => tr(
            "uia_local.error_unsupported",
            "This version cannot do that. Nothing was done.",
        ),
        LocalError::Unavailable => tr(
            "uia_local.error_unavailable",
            "The local store is not available. Press F5 to load it again.",
        ),
        LocalError::Changed => tr(
            "uia_local.error_changed",
            "Something changed in the meantime. Nothing was done. Check it and start again.",
        ),
        LocalError::Refused => tr(
            "uia_local.error_refused",
            "This is not allowed. Nothing was done.",
        ),
        LocalError::Continuation => tr(
            "uia_local.error_continuation",
            "The earlier question cannot be continued. Nothing was sent.",
        ),
        LocalError::Unreadable => tr(
            "uia_local.error_unreadable",
            "This device may not read the memory now. Allow it again in the memory list.",
        ),
        LocalError::TooLong => tr(
            "uia_local.error_too_long",
            "The text is too long together with everything it uses. Nothing was done.",
        ),
        LocalError::Full => tr(
            "uia_local.error_full",
            "The local store is full. Remove something first. Nothing was done.",
        ),
        LocalError::Expired => tr(
            "uia_local.error_expired",
            "The review has expired. Nothing was done.",
        ),
        LocalError::Ended => tr(
            "uia_local.error_ended",
            "The temporary conversation has ended and is forgotten. Your next question starts a new one.",
        ),
    }
}
