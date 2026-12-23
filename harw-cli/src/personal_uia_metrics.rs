//! Measurements of personal turns and of the notebook queue.
//!
//! Only counts and distributions per day are kept, for each assistant in one
//! sealed file of the newest days. No text, topic or ID is stored or logged,
//! and nothing is sent anywhere. Values collect in memory. The event pass
//! saves them every few minutes, so a crash or a host that already drains
//! loses at most one interval. A failed measurement changes no turn.

mod model;
mod store;

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    path::Path,
    sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use harw_core::turn_loop::{PersonalTurnMeasurement, TurnControl, observe_personal_turns};
use harw_protocol::uia::{AssistantInstanceKey, AssistantInstanceRef, MAX_PROFILE_ASSISTANTS};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{ItemId, SessionId};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde_json::{Value, json};

use self::model::{Day, Stored, merge_days};
use crate::{
    personal_uia_chat_tools::used::{UsedOutcome, UsedTool, recorded},
    personal_uia_grant::Target,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

const MAX_TURNS: usize = 64;
const TURN_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_REPLIES: usize = 512;
/// The admitted sections that hold recalled facts.
const RECALLS: [&str; 3] = [
    TurnControl::PERSONAL_RECALL_SECTION,
    "personal.data.memory",
    "personal.data.topic-recall",
];

/// What waits in the notebook at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Queue {
    pub(crate) size: u64,
    /// None while nothing waits.
    pub(crate) oldest_secs: Option<u64>,
}

struct Open {
    key: AssistantInstanceKey,
    started: Instant,
}

#[derive(Default)]
struct Pending {
    days: Vec<Day>,
    /// Only to look up the used tools at the next save. They are never
    /// written.
    replies: VecDeque<ItemId>,
}

#[derive(Default)]
struct State {
    turns: HashMap<SessionId, Open>,
    pending: HashMap<AssistantInstanceKey, Pending>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
/// Whether this process observes its turns and saves the values.
static WATCHING: OnceLock<bool> = OnceLock::new();

/// Never held during file work.
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn watching() -> bool {
    WATCHING.get().is_some_and(|watching| *watching)
}

fn today() -> Date {
    Timestamp::now().to_zoned(TimeZone::UTC).date()
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

impl State {
    /// None if too many assistants have unsaved values.
    fn pending(&mut self, key: &AssistantInstanceKey) -> Option<&mut Pending> {
        if self.pending.len() >= MAX_PROFILE_ASSISTANTS && !self.pending.contains_key(key) {
            return None;
        }
        Some(self.pending.entry(key.clone()).or_default())
    }

    fn change(&mut self, key: &AssistantInstanceKey, date: Date, change: impl FnOnce(&mut Day)) {
        if let Some(pending) = self.pending(key) {
            let mut day = Day::new(date);
            change(&mut day);
            merge_days(&mut pending.days, &[day]);
        }
    }

    fn begin(&mut self, key: &AssistantInstanceKey, session: &SessionId, now: Instant, date: Date) {
        self.turns
            .retain(|_, turn| now.saturating_duration_since(turn.started) < TURN_AGE);
        if self.turns.len() >= MAX_TURNS && !self.turns.contains_key(session) {
            return;
        }
        self.turns.insert(
            session.clone(),
            Open {
                key: key.clone(),
                started: now,
            },
        );
        self.change(key, date, |day| day.messages = 1);
    }

    /// A session without an open turn is not one of these conversations.
    fn finish(&mut self, session: &SessionId, turn: &PersonalTurnMeasurement, date: Date) {
        let Some(open) = self.turns.remove(session) else {
            return;
        };
        let after = |at: Instant| millis(at.saturating_duration_since(open.started));
        self.change(&open.key, date, |day| {
            if let Some(at) = turn.first_text {
                day.first_text_ms.add(after(at));
            }
            if let Some(at) = turn.stored {
                day.replies = 1;
                day.reply_stored_ms.add(after(at));
                day.replies_without_first_text = u64::from(turn.first_text.is_none());
            }
            // The primary purpose is nearly always the same, so the first
            // requested one says more.
            let purpose = turn.purposes.get(1).or(turn.purposes.first()).copied();
            for request in &turn.requests {
                let row = day.purpose(purpose);
                row.context.add(request.context_tokens);
                row.data.add(request.data_tokens);
                row.history.add(request.history_tokens);
                match request.tool_schema_tokens {
                    Some(tokens) => row.tool_schemas.add(tokens),
                    None => {
                        row.requests_without_tool_schemas =
                            row.requests_without_tool_schemas.saturating_add(1);
                    }
                }
            }
            let recalls = turn
                .sections
                .iter()
                .filter(|section| RECALLS.contains(&section.as_str()));
            day.recalls = recalls.count() as u64;
        });
    }

    fn answer(&mut self, key: &AssistantInstanceKey, reply: ItemId) {
        if let Some(pending) = self.pending(key) {
            pending.replies.push_back(reply);
            pending.trim();
        }
    }

    fn put_back(&mut self, key: &AssistantInstanceKey, earlier: Pending) {
        if earlier.days.is_empty() && earlier.replies.is_empty() {
            return;
        }
        if let Some(pending) = self.pending(key) {
            merge_days(&mut pending.days, &earlier.days);
            for reply in earlier.replies.into_iter().rev() {
                pending.replies.push_front(reply);
            }
            pending.trim();
        }
    }
}

impl Pending {
    fn trim(&mut self) {
        let surplus = self.replies.len().saturating_sub(MAX_REPLIES);
        self.replies.drain(..surplus);
    }
}

/// Observe the personal turns of this process. Until then turns are not
/// measured, because nothing would save them.
pub(crate) fn watch() {
    WATCHING.get_or_init(|| {
        observe_personal_turns(Arc::new(
            |session: &SessionId, turn: PersonalTurnMeasurement| {
                lock(&STATE).finish(session, &turn, today());
            },
        ))
    });
}

/// A message was admitted and its turn starts now.
pub(crate) fn begin(key: &AssistantInstanceKey, session: &SessionId) {
    if watching() {
        lock(&STATE).begin(key, session, Instant::now(), today());
    }
}

/// The reply is stored. Its tools are counted at the next save.
pub(crate) fn answered(key: &AssistantInstanceKey, reply: ItemId) {
    if watching() {
        lock(&STATE).answer(key, reply);
    }
}

/// Reminders that were due and did not reach the inbox. This also counts in a
/// process without turns, which then calls [`save_target`].
pub(crate) fn missed(key: &AssistantInstanceKey, count: u32) {
    if count > 0 {
        lock(&STATE).change(key, today(), |day| day.missed_reminders = u64::from(count));
    }
}

/// Measure the queue of each assistant once and save its values. Blocks.
pub(crate) fn sweep(
    remote_dir: &Path,
    catalog: &PersonalUiaCatalog,
    instances: &[AssistantInstanceRef],
) -> Result<(), HostError> {
    each(remote_dir, catalog, instances, |dir, record| {
        // A busy or unreadable notebook is unknown and gives no sample.
        if let Ok(queue) = Queue::read(dir, record, Timestamp::now()) {
            lock(&STATE).change(&record.instance, today(), |day| {
                day.queue_size.add(queue.size);
                if let Some(age) = queue.oldest_secs {
                    day.queue_oldest_secs.add(age);
                }
            });
        }
    })
}

/// Save the values of each assistant without a new sample. Blocks.
pub(crate) fn save(
    remote_dir: &Path,
    catalog: &PersonalUiaCatalog,
    instances: &[AssistantInstanceRef],
) -> Result<(), HostError> {
    each(remote_dir, catalog, instances, |_, _| {})
}

/// One broken assistant withholds only its own values.
fn each(
    remote_dir: &Path,
    catalog: &PersonalUiaCatalog,
    instances: &[AssistantInstanceRef],
    measure: impl Fn(&File, &PersonalUiaRecord),
) -> Result<(), HostError> {
    let remote = open_private(remote_dir)?;
    let profile = load_profile(&remote)?;
    let root = open_private(&remote_dir.join(STORE))?;
    let mut failed = false;
    for instance in instances {
        let pass = || -> Result<(), HostError> {
            let slot = profile.slot(&instance.key).ok_or(HostError::Revoked)?;
            let dir = slot.open_root(&root, &instance.key)?;
            let record = catalog.read(&instance.key)?.ok_or(HostError::Revoked)?;
            measure(&dir, &record);
            save_pending(&STATE, &dir, &record)
        };
        // Contention only delays the values until the next pass.
        failed |= !matches!(pass(), Ok(()) | Err(HostError::Busy(_)));
    }
    if failed {
        Err(HostError::Storage(
            "Personal UIA measurements are unavailable".into(),
        ))
    } else {
        Ok(())
    }
}

/// Save what a manual pass counted in its own process. Blocks.
pub(crate) fn save_target(target: &Target) {
    if let Ok(dir) = open_private(&target.instance_dir()) {
        // The result of the pass does not depend on its measurements.
        let _ = save_pending(&STATE, &dir, target.record());
    }
}

/// After an error the values wait for the next save.
fn save_pending(
    state: &Mutex<State>,
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<(), HostError> {
    let key = &record.instance;
    let Some(mut pending) = lock(state).pending.remove(key) else {
        return Ok(());
    };
    if !pending.replies.is_empty()
        && let Ok(rows) = recorded(dir, record, pending.replies.make_contiguous())
    {
        let mut day = Day::new(today());
        // A reply without a row is unknown and counts nothing.
        for used in rows.into_iter().flatten().flatten() {
            if !matches!(used.tool, UsedTool::Work | UsedTool::Peer) {
                continue;
            }
            let count = match used.outcome {
                UsedOutcome::Done => &mut day.work_started,
                UsedOutcome::Unknown => &mut day.work_unclear,
                UsedOutcome::Refused => continue,
            };
            *count = count.saturating_add(1);
        }
        if !day.is_empty() {
            merge_days(&mut pending.days, &[day]);
        }
        pending.replies.clear();
    }
    let saved = if pending.days.is_empty() {
        Ok(())
    } else {
        store::add(dir, key, &pending.days)
    };
    if saved.is_ok() {
        pending.days.clear();
    }
    lock(state).put_back(key, pending);
    saved
}

/// The saved measurements for the local status and diagnosis output, without
/// any ID. It only reads the file.
///
/// `none` and `unavailable` carry no number, because a missing value is not
/// zero. `messages` minus `replies` also contains stopped, refused and
/// unfinished turns. The queue covers due reminders, checks and held notices
/// of the notebook. Values since the last save are not included, and a crash
/// or a host that already drains loses at most one interval of them.
pub(crate) fn report(target: &Target) -> Value {
    let stored = open_private(&target.instance_dir())
        .map_err(HostError::from)
        .and_then(|dir| store::read(&dir, &target.record().instance));
    describe(stored)
}

fn describe(stored: Result<Option<Stored>, HostError>) -> Value {
    match stored {
        Ok(stored) => stored
            .and_then(|stored| stored.project())
            .unwrap_or_else(|| json!({"state": "none"})),
        Err(_) => json!({"state": "unavailable"}),
    }
}

#[cfg(test)]
mod tests {
    use harw_core::turn_loop::PersonalRequestMeasurement;
    use harw_protocol::uia::{AssistantInstanceId, AssistantTurnPurpose};

    use super::*;
    use crate::{
        personal_uia_chat_tools::used::{Used, record as record_tools},
        personal_uia_policy::tests::{TestResult, instance},
    };

    const DATE: Date = jiff::civil::date(2026, 3, 1);

    fn shown(state: &State, key: &AssistantInstanceKey) -> Value {
        let mut stored = Stored::default();
        if let Some(pending) = state.pending.get(key) {
            merge_days(&mut stored.days, &pending.days);
        }
        describe(Ok(Some(stored)))
    }

    #[test]
    fn a_turn_counts_only_what_was_seen() -> TestResult {
        let (_root, _remote, assistant) = instance()?;
        let (key, session) = (&assistant.instance, &assistant.canonical_session);
        let mut state = State::default();
        let started = Instant::now();
        let request = |tools| PersonalRequestMeasurement {
            context_tokens: 100,
            data_tokens: 10,
            history_tokens: 40,
            tool_schema_tokens: tools,
        };
        let turn = PersonalTurnMeasurement {
            purposes: vec![AssistantTurnPurpose::Converse, AssistantTurnPurpose::Recall],
            sections: RECALLS
                .iter()
                .chain(&["personal.data.notes"])
                .map(|section| (*section).to_owned())
                .collect(),
            requests: vec![request(Some(5)), request(None)],
            first_text: None,
            stored: Some(started + Duration::from_millis(1500)),
        };
        // Nobody opened this turn, for example a check of the persona.
        state.finish(session, &turn, DATE);
        assert_eq!(shown(&state, key), json!({"state": "none"}));

        state.begin(key, session, started, DATE);
        state.finish(session, &turn, DATE);
        // A second end of the same turn adds nothing.
        state.finish(session, &turn, DATE);
        // Refused before the model was asked.
        state.begin(key, session, started, DATE);
        let value = shown(&state, key);
        assert_eq!(value["messages"], 2);
        assert_eq!(value["replies"], 1);
        assert_eq!(value["replies_without_first_text"], 1);
        assert_eq!(value["first_text_ms"], Value::Null);
        assert_eq!(value["reply_stored_ms"]["max"], 1500);
        assert_eq!(value["recalls"], 3);
        let tokens = &value["tokens_by_purpose"]["recall"];
        assert_eq!(tokens["context"]["samples"], 2);
        assert_eq!(tokens["tool_schemas"]["samples"], 1);
        assert_eq!(tokens["requests_without_tool_schemas"], 1);
        Ok(())
    }

    #[test]
    fn the_live_values_stay_bounded() -> TestResult {
        let (_root, _remote, assistant) = instance()?;
        let key = &assistant.instance;
        let mut state = State::default();
        let now = Instant::now();
        for _ in 0..=MAX_TURNS {
            state.begin(key, &SessionId::new(), now, DATE);
        }
        assert_eq!(state.turns.len(), MAX_TURNS);
        assert_eq!(shown(&state, key)["messages"], MAX_TURNS);
        // Turns that never ended make room after a while.
        state.begin(key, &SessionId::new(), now + TURN_AGE, DATE);
        assert_eq!(state.turns.len(), 1);

        let first = ItemId::new();
        state.answer(key, first.clone());
        for _ in 0..MAX_REPLIES {
            state.answer(key, ItemId::new());
        }
        let replies = state.pending.get(key).map(|pending| &pending.replies);
        assert!(replies.is_some_and(|ids| ids.len() == MAX_REPLIES && !ids.contains(&first)));

        for number in 0..MAX_PROFILE_ASSISTANTS {
            let mut other = key.clone();
            other.instance_id =
                AssistantInstanceId::parse(&format!("other-{number}")).map_err(|_| "fixture ID")?;
            state.change(&other, DATE, |day| day.missed_reminders = 1);
        }
        assert_eq!(state.pending.len(), MAX_PROFILE_ASSISTANTS);
        Ok(())
    }

    #[test]
    fn a_failed_save_keeps_the_values_and_the_replies() -> TestResult {
        let (_root, remote, assistant) = instance()?;
        let path = remote.join(STORE);
        let directory = open_private(&path)?;
        let key = &assistant.instance;
        let state = Mutex::new(State::default());
        // Without a value there is no file.
        save_pending(&state, &directory, &assistant)?;
        assert!(!path.join(store::FILE).exists());

        let (reply, plain) = (ItemId::new(), ItemId::new());
        let used = |tool, outcome| Used { tool, outcome };
        record_tools(
            &remote,
            &assistant,
            &reply,
            &[
                used(UsedTool::Work, UsedOutcome::Done),
                used(UsedTool::Peer, UsedOutcome::Unknown),
            ],
        )?;
        lock(&state).change(key, DATE, |day| day.missed_reminders = 2);
        lock(&state).answer(key, reply);
        lock(&state).answer(key, plain);
        std::fs::create_dir(path.join(store::FILE))?;
        assert!(save_pending(&state, &directory, &assistant).is_err());
        assert!(lock(&state).pending.contains_key(key));

        std::fs::remove_dir(path.join(store::FILE))?;
        save_pending(&state, &directory, &assistant)?;
        // A later save has nothing left to add.
        save_pending(&state, &directory, &assistant)?;
        assert!(lock(&state).pending.is_empty());
        let value = describe(store::read(&directory, key));
        assert_eq!(value["missed_reminders"], 2);
        assert_eq!(value["work_started"], 1);
        assert_eq!(value["work_unclear"], 1);
        assert_eq!(value["messages"], 0);
        Ok(())
    }

    #[test]
    fn a_missing_or_unreadable_file_has_no_numbers() {
        assert_eq!(describe(Ok(None)), json!({"state": "none"}));
        assert_eq!(
            describe(Err(HostError::Revoked)),
            json!({"state": "unavailable"})
        );
    }
}
