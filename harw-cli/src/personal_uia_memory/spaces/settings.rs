//! What the owner set for one memory space: how it learns, how long it keeps
//! records and when it asks for a review. Local and private stores have one
//! more rule for their conversations. Nothing set means that nothing is
//! learned or removed.
//!
//! An end counts at once for every read. The removal follows in the next
//! commit that may clean up. It never touches mounted facts, the store of
//! several assistants or the retention of the whole assistant's policy, which
//! applies on its own. The shorter limit wins.

use std::collections::BTreeSet;

use harw_protocol::uia::{
    AssistantMemoryLearning as Learned, AssistantMemorySpaceSettings as Rules,
};
use jiff::SignedDuration;

use super::{
    mutations::{Outcome, conflict, increment},
    *,
};

const MAX_DAYS: u16 = 3650;

const DAYS: &str = "Gib 1 bis 3650 Tage oder none an.";
const KEEP: &str = "Gib keep, off oder 1 bis 3650 Tage an.";
const NOTHING_GIVEN: &str = "Gib mindestens eine Einstellung an.";
const UNCHANGED: &str = "Diese Einstellungen gelten bereits.";
const MOUNTED: &str = "Eine eingebundene Quelle hat keine eigenen Einstellungen.";
const NOTHING_DUE: &str = "Es ist nichts zu entfernen.";
const FULL: &str = "Zu viele Einstellungen für Speicher.";
const NO_TRANSCRIPT: &str = "Diese Einstellung gibt es nur für lokale und private Gespräche.";

/// Kept beside the spaces, so a space keeps its stored form.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpaceSettings {
    pub revision: NonZeroU64,
    pub rules: Rules,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TranscriptMode {
    #[default]
    Keep,
    Days,
    Off,
}

/// Conversations of a local or private store. Every key is always written,
/// because a restore completes missing ones from the backup one by one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TranscriptPolicy {
    pub revision: u64,
    pub mode: TranscriptMode,
    pub days: Option<u16>,
}

impl TranscriptPolicy {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn stores(&self) -> bool {
        self.mode != TranscriptMode::Off
    }

    /// Whether a turn from this time is past its end.
    pub(super) fn over(&self, requested: Timestamp, now: Timestamp) -> bool {
        match self.mode {
            TranscriptMode::Keep => false,
            TranscriptMode::Off => true,
            TranscriptMode::Days => self
                .days
                .and_then(|days| days_after(requested, days))
                .is_some_and(|end| end <= now),
        }
    }

    fn valid(&self) -> bool {
        let days = match self.mode {
            TranscriptMode::Days => self.days.is_some_and(|days| (1..=MAX_DAYS).contains(&days)),
            TranscriptMode::Keep | TranscriptMode::Off => self.days.is_none(),
        };
        days && (self.revision != 0 || self.is_default())
    }
}

/// None if the end lies beyond every date, which is no end.
fn days_after(start: Timestamp, days: u16) -> Option<Timestamp> {
    start
        .checked_add(SignedDuration::from_hours(i64::from(days) * 24))
        .ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Learning {
    /// Nichts lernen.
    Off,
    /// Vorschläge warten auf deine Entscheidung.
    Manual,
    /// Vorschläge ohne weitere Rückfrage behalten.
    ApprovedAutomatic,
}

impl From<Learning> for Learned {
    fn from(learning: Learning) -> Self {
        match learning {
            Learning::Off => Self::Off,
            Learning::Manual => Self::Manual,
            Learning::ApprovedAutomatic => Self::ApprovedAutomatic,
        }
    }
}

impl From<Learned> for Learning {
    fn from(learning: Learned) -> Self {
        match learning {
            Learned::Off => Self::Off,
            Learned::Manual => Self::Manual,
            Learned::ApprovedAutomatic => Self::ApprovedAutomatic,
        }
    }
}

/// A number of days, or `none` for no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Days(pub Option<u16>);

/// The confirmation covers this form, so `none` is not the null of a value
/// that the owner did not name.
impl Serialize for Days {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(days) => serializer.serialize_u16(days),
            None => serializer.serialize_str("none"),
        }
    }
}

fn days(value: &str) -> Result<Days, String> {
    if value == "none" {
        return Ok(Days(None));
    }
    value
        .parse()
        .ok()
        .filter(|days| (1..=MAX_DAYS).contains(days))
        .map(|days| Days(Some(days)))
        .ok_or_else(|| DAYS.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Kept {
    mode: TranscriptMode,
    days: Option<u16>,
}

fn kept(value: &str) -> Result<Kept, String> {
    let (mode, days) = match value {
        "keep" => (TranscriptMode::Keep, None),
        "off" => (TranscriptMode::Off, None),
        // `none` is no answer here, because keeping has its own word.
        "none" => return Err(KEEP.into()),
        value => (
            TranscriptMode::Days,
            days(value).map_err(|_| KEEP.to_owned())?.0,
        ),
    };
    Ok(Kept { mode, days })
}

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Einstellungen aller Speicher und Einträge, die du prüfen wolltest.
    Show,
    /// Einstellungen eines Speichers ändern. Was du nicht nennst, bleibt unverändert.
    Space {
        #[arg(long)]
        space: String,
        /// Wie neue Einträge entstehen. Ohne Angabe von dir lernt der Speicher nichts.
        #[arg(long, value_enum)]
        learning: Option<Learning>,
        /// Entfernt Einträge so viele Tage nach ihrer letzten Änderung, samt allem daraus
        /// Abgeleiteten. none behält sie, bis du sie löschst.
        #[arg(long, value_name = "N|none", value_parser = days)]
        retain_days: Option<Days>,
        /// Erinnert so viele Tage nach der letzten Änderung daran, einen Eintrag zu prüfen.
        #[arg(long, value_name = "N|none", value_parser = days)]
        review_days: Option<Days>,
        /// Aktuelle Revision dieser Einstellungen, beim ersten Mal 0.
        #[arg(long)]
        expected_revision: u64,
    },
    /// Lokale und private Gespräche behalten, nach Tagen entfernen oder gar nicht speichern.
    Transcript {
        #[arg(long, value_name = "keep|off|N", value_parser = kept)]
        keep: Kept,
        /// Aktuelle Revision dieser Einstellung, beim ersten Mal 0.
        #[arg(long)]
        expected_revision: u64,
    },
}

impl Command {
    /// This one also works while the assistant is paused.
    pub(super) fn readonly(&self) -> bool {
        matches!(self, Self::Show)
    }
}

/// What reached its end in one commit.
#[derive(Default)]
pub(super) struct Removed {
    pub records: usize,
    pub turns: usize,
}

impl Removed {
    pub(super) fn is_empty(&self) -> bool {
        self.records == 0 && self.turns == 0
    }

    /// The numbers belong to the time of the call. More can be due when the
    /// owner confirms later.
    fn details(&self, now: Timestamp) -> Value {
        json!({"removes_records": self.records, "removes_turns": self.turns, "counted_at": now})
    }
}

impl State {
    pub(super) fn rules(&self, space: &str) -> Rules {
        self.settings
            .get(space)
            .map_or_else(Rules::default, |row| row.rules)
    }

    /// 0 as long as the owner never set anything for this space.
    pub(super) fn settings_revision(&self, space: &str) -> u64 {
        self.settings.get(space).map_or(0, |row| row.revision.get())
    }

    pub(super) fn valid_settings(&self) -> bool {
        self.settings.len() <= model::MAX_SPACES
            && (self.settings.is_empty() || !self.namespace.shared)
            && self
                .settings
                .iter()
                .all(|(space, row)| valid_fact_name(space) && row.rules.valid())
            && self.transcript.valid()
            && (self.namespace.mode != Mode::Hosted || self.transcript.is_default())
    }

    /// Automatic learning is an approval. It ends with the rights.
    pub(super) fn end_automatic_learning(&mut self) -> Result<(), HostError> {
        for row in self.settings.values_mut() {
            if row.rules.learning == Learned::ApprovedAutomatic {
                row.rules.learning = Learned::Manual;
                row.revision = row.revision.checked_add(1).ok_or_else(conflict)?;
            }
        }
        Ok(())
    }

    /// When the setting of its space ends a record. A mounted fact belongs to
    /// its source and has none.
    pub(super) fn record_end(&self, selector: &RecordSelector) -> Option<Timestamp> {
        let space = self
            .spaces
            .get(&selector.space)
            .filter(|space| space.external.is_none())?;
        let record = space.records.get(&selector.fact)?;
        days_after(record.updated, self.rules(&selector.space).retain_days?)
    }

    /// A derivative goes with the first of its origins.
    pub(super) fn ends_with_origins(
        &self,
        selector: &RecordSelector,
        value: &model::ValueRecord,
    ) -> Option<Timestamp> {
        std::iter::once(selector)
            .chain(value.origins.iter().map(|origin| &origin.selector))
            .filter_map(|source| self.record_end(source))
            .min()
    }

    /// Live own records of one space that the owner wanted to look at again by
    /// now, without the ones that are `due` for removal. Only a reminder. It
    /// removes nothing and changes no right.
    pub(super) fn reviews(
        &self,
        space: &str,
        due: &BTreeSet<RecordSelector>,
        now: Timestamp,
    ) -> Vec<RecordSelector> {
        let own = self
            .spaces
            .get(space)
            .filter(|space| space.external.is_none());
        let (Some(own), Some(days)) = (own, self.rules(space).review_days) else {
            return Vec::new();
        };
        own.records
            .iter()
            .filter(|(_, record)| {
                record.value.is_some()
                    && days_after(record.updated, days).is_some_and(|end| end <= now)
            })
            .map(|(fact, _)| RecordSelector {
                space: space.to_owned(),
                fact: fact.clone(),
            })
            .filter(|selector| !due.contains(selector))
            .collect()
    }

    /// Every live own record past the limit of its space and its live
    /// derivatives, each one once.
    pub(super) fn due(&self, now: Timestamp) -> BTreeSet<RecordSelector> {
        self.due_under(now, |space| self.rules(space))
    }

    /// What storing these rules would remove at once. A change first removes
    /// what was already past the old limit, so a longer one revives nothing.
    pub(super) fn due_after(
        &self,
        changed: &str,
        rules: Rules,
        now: Timestamp,
    ) -> BTreeSet<RecordSelector> {
        let mut due = self.due(now);
        due.extend(self.due_under(now, |space| {
            if space == changed {
                rules
            } else {
                self.rules(space)
            }
        }));
        due
    }

    fn due_under(&self, now: Timestamp, rules: impl Fn(&str) -> Rules) -> BTreeSet<RecordSelector> {
        let mut due = BTreeSet::new();
        let mut derived = Vec::new();
        for (name, space) in &self.spaces {
            if space.external.is_some() {
                continue;
            }
            let limit = rules(name).retain_days;
            for (fact, record) in &space.records {
                let Some(value) = &record.value else { continue };
                let selector = RecordSelector {
                    space: name.clone(),
                    fact: fact.clone(),
                };
                // The owner can also give one text its own end.
                if limit
                    .and_then(|days| days_after(record.updated, days))
                    .into_iter()
                    .chain(self.fact_ends(&selector, value))
                    .any(|end| end <= now)
                {
                    due.insert(selector);
                } else if !value.origins.is_empty() {
                    derived.push((selector, &value.origins));
                }
            }
        }
        // A derivative has no further ones.
        derived.retain(|(_, origins)| origins.iter().any(|origin| due.contains(&origin.selector)));
        due.extend(derived.into_iter().map(|(selector, _)| selector));
        due
    }

    /// Remove everything that is due, with its grants, releases and turns.
    /// The caller commits it together with its own change and one receipt.
    pub(super) fn expire(&mut self, now: Timestamp) -> Result<Removed, HostError> {
        let turns = self.turns.len();
        let due = self.due(now);
        for selector in &due {
            self.tombstone(selector, now)?;
            for client in self.clients.values_mut() {
                client.forget_ended(selector);
            }
        }
        self.retire_due_turns(now);
        Ok(Removed {
            records: due.len(),
            turns: turns - self.turns.len(),
        })
    }

    pub(super) fn maintain(&mut self, context: &Context<'_>) -> Result<Outcome, HostError> {
        let removed = self.expire(context.now)?;
        if removed.is_empty() {
            return Err(HostError::Denied(NOTHING_DUE.into()));
        }
        Ok(Outcome {
            record_revision: None,
            deadline: Timestamp::MAX,
            details: removed.details(context.now),
        })
    }

    pub(super) fn change_settings(
        &mut self,
        context: &Context<'_>,
        command: &Command,
    ) -> Result<Outcome, HostError> {
        if self.namespace.shared {
            return Err(unavailable());
        }
        let now = context.now;
        // Both arms remove what is due before and after the change, because
        // an end that already passed is never taken back.
        let (revision, removed, settings) = match command {
            Command::Show => return Err(unavailable()),
            Command::Space {
                space,
                learning,
                retain_days,
                review_days,
                expected_revision,
            } => {
                let target = self
                    .spaces
                    .get(space)
                    .filter(|target| target.visible(context))
                    .ok_or_else(unavailable)?;
                if target.external.is_some() {
                    return Err(HostError::Denied(MOUNTED.into()));
                }
                if learning.is_none() && retain_days.is_none() && review_days.is_none() {
                    return Err(HostError::Denied(NOTHING_GIVEN.into()));
                }
                if self.settings_revision(space) != *expected_revision {
                    return Err(conflict());
                }
                let current = self.rules(space);
                let rules = Rules {
                    learning: learning.map_or(current.learning, Into::into),
                    retain_days: retain_days.map_or(current.retain_days, |days| days.0),
                    review_days: review_days.map_or(current.review_days, |days| days.0),
                };
                if !rules.valid() {
                    return Err(HostError::Denied(DAYS.into()));
                }
                if rules == current {
                    return Err(HostError::Denied(UNCHANGED.into()));
                }
                if !self.settings.contains_key(space) && self.settings.len() >= model::MAX_SPACES {
                    return Err(HostError::Busy(FULL.into()));
                }
                let revision = increment(*expected_revision)?;
                let before = self.expire(now)?;
                // The row stays even with default values. Its revision must
                // never start again.
                self.settings
                    .insert(space.clone(), SpaceSettings { revision, rules });
                (revision, before, json!(rules))
            }
            Command::Transcript {
                keep,
                expected_revision,
            } => {
                if self.namespace.mode == Mode::Hosted {
                    return Err(HostError::Denied(NO_TRANSCRIPT.into()));
                }
                if self.transcript.revision != *expected_revision {
                    return Err(conflict());
                }
                if (self.transcript.mode, self.transcript.days) == (keep.mode, keep.days) {
                    return Err(HostError::Denied(UNCHANGED.into()));
                }
                let revision = increment(*expected_revision)?;
                let policy = TranscriptPolicy {
                    revision: revision.get(),
                    mode: keep.mode,
                    days: keep.days,
                };
                if !policy.valid() {
                    return Err(HostError::Denied(KEEP.into()));
                }
                let before = self.expire(now)?;
                self.transcript = policy;
                (revision, before, json!(policy))
            }
        };
        let after = self.expire(now)?;
        let removed = Removed {
            records: removed.records + after.records,
            turns: removed.turns + after.turns,
        };
        let mut details = removed.details(now);
        details["settings"] = settings;
        Ok(Outcome {
            record_revision: Some(revision),
            deadline: Timestamp::MAX,
            details,
        })
    }

    pub(super) fn view_settings(&self, context: &Context<'_>) -> Result<Value, HostError> {
        let due = self.due(context.now);
        let spaces: Vec<Value> = self
            .spaces
            .iter()
            .filter(|(_, space)| space.visible(context))
            .map(|(name, space)| {
                let own = space.external.is_none();
                let review: Vec<String> = self
                    .reviews(name, &due, context.now)
                    .into_iter()
                    .map(|selector| selector.fact)
                    .collect();
                json!({
                    "space": name, "read_only": !own, "settings": own.then(|| self.rules(name)),
                    "settings_revision": own.then(|| self.settings_revision(name)),
                    "review_due": review,
                })
            })
            .collect();
        let mut view = json!({
            "mode": self.namespace.mode, "spaces": spaces,
            "due_for_removal": due.len(),
        });
        if self.namespace.mode != Mode::Hosted {
            view["transcript"] = json!(self.transcript);
        }
        Ok(view)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    use clap::Parser as _;

    use super::{
        super::{
            super::MemoryAction,
            profile::tests::mounted,
            tests::{Fixture, scope, selector, write},
        },
        *,
    };
    use crate::cli::{Cli, Command as Root, UiaAction};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const TEXT: &str = "The heating is off.";

    /// One more commit of the stored state, which no command could make.
    pub(in super::super) fn rewrite(f: &Fixture, change: impl FnOnce(&mut State)) -> TestResult {
        let context = f.context(false);
        let namespace = f.namespace()?;
        let mut store = store::Store::open(context.instance, &namespace, true)?;
        let mut state = store.read()?;
        change(&mut state);
        let revision = increment(state.revision)?;
        let request = digest(&("rewritten", revision))?;
        state.revision = revision.get();
        state.previous = store.head();
        state.receipts.insert(
            request.to_string(),
            model::Receipt {
                request,
                confirmation: request.to_string(),
                revision,
                record_revision: None,
            },
        );
        store.commit(&state, Timestamp::MAX, || Ok(()))?;
        Ok(())
    }

    /// The records of this space as if nobody had changed them for so long.
    pub(in super::super) fn age(f: &Fixture, space: &str, days: i64) -> TestResult {
        let past = Timestamp::now().checked_sub(SignedDuration::from_hours(days * 24))?;
        rewrite(f, |state| {
            for record in state
                .spaces
                .get_mut(space)
                .into_iter()
                .flat_map(|row| row.records.values_mut())
            {
                record.updated = past;
            }
        })
    }

    pub(in super::super) fn set(
        space: &str,
        retain: Option<u16>,
        review: Option<u16>,
        expected_revision: u64,
    ) -> Action {
        Action::Settings(Command::Space {
            space: space.into(),
            learning: None,
            retain_days: Some(Days(retain)),
            review_days: Some(Days(review)),
            expected_revision,
        })
    }

    /// `a` with a derivative in `c`, both readable by this device.
    fn filled(f: Fixture) -> TestResult<Fixture> {
        for space in ["a", "c"] {
            f.create(space)?;
            f.allow(&format!("write-{space}"), Right::Write, space)?;
        }
        f.select(&["a", "c"], "a", 0)?;
        f.change("save-a", write("a", 0, None), Some(TEXT))?;
        f.allow("read-a", Right::Read, "a")?;
        f.allow("derive-a", Right::Derive, "a")?;
        f.select(&["a", "c"], "c", 1)?;
        f.change(
            "save-c",
            write("c", 0, Some("a:label")),
            Some("Derived from the heating."),
        )?;
        f.allow("read-c", Right::Read, "c")?;
        Ok(f)
    }

    fn live(state: &State, space: &str) -> bool {
        state.spaces[space].records["label"].value.is_some()
    }

    #[test]
    fn a_store_without_settings_keeps_its_form() -> TestResult {
        let f = Fixture::new(Mode::Local)?;
        let state = State::new(&f.namespace()?);
        let old = serde_json::to_value(&state)?;
        assert!(old.get("settings").is_none() && old.get("transcript").is_none());
        let read: State = serde_json::from_value(old)?;
        assert!(read.settings.is_empty() && read.transcript.is_default());
        assert!(read.rules("a") == Rules::default() && read.settings_revision("a") == 0);
        assert!(read.valid_settings());
        // Every key of a chosen rule is written, see `TranscriptPolicy`.
        let off = TranscriptPolicy {
            revision: 1,
            mode: TranscriptMode::Off,
            days: None,
        };
        assert_eq!(
            serde_json::to_value(off)?,
            json!({"revision":1, "mode":"off", "days":null})
        );
        Ok(())
    }

    #[test]
    fn only_consistent_settings_are_stored() -> TestResult {
        let f = Fixture::new(Mode::Hosted)?;
        let context = f.context(false);
        let row = |retain_days| SpaceSettings {
            revision: NonZeroU64::MIN,
            rules: Rules {
                retain_days,
                ..Rules::default()
            },
        };
        let mut state = State::new(&f.namespace()?);
        state.settings.insert("a".into(), row(Some(30)));
        assert!(state.valid_settings());
        state.settings.insert("a".into(), row(Some(0)));
        assert!(!state.valid_settings());
        state.settings.insert("a".into(), row(None));
        state.transcript = TranscriptPolicy {
            revision: 1,
            mode: TranscriptMode::Off,
            days: None,
        };
        // The hosted conversation keeps its own transcript elsewhere.
        assert!(!state.valid_settings());
        state.namespace.mode = Mode::Local;
        assert!(state.valid_settings());
        state.transcript.days = Some(3);
        assert!(!state.valid_settings());
        // The store of several assistants has no settings.
        let mut shared = State::new(&Namespace::shared(context.record(), context.holder())?);
        assert!(shared.valid_settings());
        shared.settings.insert("a".into(), row(None));
        assert!(!shared.valid_settings());
        Ok(())
    }

    #[test]
    fn a_record_past_its_end_is_refused_before_its_removal_and_never_revived() -> TestResult {
        let f = filled(Fixture::until_revoked(Mode::Hosted)?)?;
        let set_once = f.change("keep-30", set("a", Some(30), None, 0), None)?;
        assert_eq!(set_once["record_revision"], 1);
        assert_eq!(set_once["details"]["removes_records"], 0);
        // A grant without an end stays possible on a record with a limit.
        let undated = f.expiring(scope(Right::Inference, "a"), None);
        f.change("inference-a", undated, None)?;
        let context = f.context(true);
        let to = recall::Destination {
            right: Right::Inference,
            processor: "fixture-route",
            send_revision: context.send.ok_or("grant")?.revision,
            send_expiry: context.send.ok_or("grant")?.expires_at,
        };
        let source = [selector("a").checked()?];
        let state = f.state()?;
        let end = state.record_end(&source[0]).ok_or("end")?;
        let (_, until) = state.authorize_all(&context, &to, &source)?;
        assert!(until <= end);
        let read = || f.prepare(Action::Read(selector("a")), None);
        let find = || f.prepare(Action::Search { limit: 5 }, Some("heating"));
        assert!(read().is_ok() && find()?.to_string().contains("label"));

        age(&f, "a", 31)?;
        let before = f.state()?;
        assert!(live(&before, "a") && live(&before, "c"));
        assert!(read().is_err());
        assert!(f.prepare(Action::Read(selector("c")), None).is_err());
        assert!(!find()?.to_string().contains("label"));
        assert!(
            before
                .authorize_all(&f.context(true), &to, &source)
                .is_err()
        );
        let shown = f.prepare(Action::Inspect(selector("a")), None)?;
        assert_eq!(shown["expired"], true);
        assert_eq!(shown["forgotten"], false);
        assert_eq!(f.state()?.revision, before.revision);

        // A longer limit first removes what already ended under the old one.
        let longer = f.change("keep-3650", set("a", Some(3650), None, 1), None)?;
        assert_eq!(longer["details"]["removes_records"], 2);
        let state = f.state()?;
        assert!(!live(&state, "a") && !live(&state, "c"));
        assert_eq!(state.revision, before.revision + 1);
        assert_eq!(state.spaces["a"].records["label"].revision.get(), 2);
        assert_eq!(state.settings_revision("a"), 2);
        assert!(
            state
                .grants
                .values()
                .all(|grant| grant.scope.fact.is_none())
        );
        Ok(())
    }

    #[test]
    fn the_preview_counts_what_the_change_removes() -> TestResult {
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        age(&f, "a", 10)?;
        let shorter = || set("a", Some(7), None, 0);
        let preview = f.prepare(shorter(), None)?;
        assert_eq!(preview["details"]["removes_records"], 2);
        let state = f.state()?;
        assert!(live(&state, "a") && live(&state, "c"));
        let rules = Rules {
            retain_days: Some(7),
            ..Rules::default()
        };
        assert_eq!(state.due_after("a", rules, Timestamp::now()).len(), 2);
        let done = f.change("keep-7", shorter(), None)?;
        assert_eq!(done["details"]["removes_records"], 2);
        let state = f.state()?;
        assert!(!live(&state, "a") && !live(&state, "c"));
        assert!(state.due(Timestamp::now()).is_empty());
        Ok(())
    }

    #[test]
    fn a_mounted_record_is_never_removed() -> TestResult {
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        f.change("keep-7", set("a", Some(7), Some(1), 0), None)?;
        let mut state = f.state()?;
        assert_eq!(state.due(Timestamp::MAX).len(), 2);
        let root = mounted(&f.context(false).identity)?;
        state.spaces.get_mut("a").ok_or("space")?.external = Some(root);
        assert!(state.due(Timestamp::MAX).is_empty());
        assert!(state.record_end(&selector("a").checked()?).is_none());
        let none = BTreeSet::new();
        assert!(state.reviews("a", &none, Timestamp::MAX).is_empty());
        Ok(())
    }

    #[test]
    fn maintenance_works_while_paused_and_only_with_something_due() -> TestResult {
        assert!(Action::Maintain.permitted_while_paused());
        assert!(Action::Settings(Command::Show).permitted_while_paused());
        assert!(!set("a", None, None, 0).permitted_while_paused());
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        f.change("keep-7", set("a", Some(7), None, 0), None)?;
        assert!(matches!(
            f.prepare(Action::Maintain, None),
            Err(HostError::Denied(text)) if text == NOTHING_DUE
        ));
        age(&f, "a", 8)?;
        let before = f.state()?.revision;
        let done = f.change("clean", Action::Maintain, None)?;
        assert_eq!(done["details"]["removes_records"], 2);
        assert_eq!(done["details"]["removes_turns"], 0);
        let state = f.state()?;
        assert_eq!(state.revision, before + 1);
        assert!(!live(&state, "a") && !live(&state, "c"));
        Ok(())
    }

    #[test]
    fn a_reminder_names_a_record_and_changes_nothing() -> TestResult {
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        f.change("remind", set("a", None, Some(7), 0), None)?;
        let names = || -> TestResult<Value> {
            let mut view = f.prepare(Action::Settings(Command::Show), None)?;
            assert!(view.get("transcript").is_none());
            Ok(view["spaces"][0]["review_due"].take())
        };
        assert_eq!(names()?, json!([]));
        age(&f, "a", 8)?;
        assert_eq!(names()?, json!(["label"]));
        let shown = f.prepare(Action::Inspect(selector("a")), None)?;
        assert_eq!(shown["review_due"], true);
        assert_eq!(shown["expired"], false);
        assert!(shown["removes_at"].is_null());
        assert!(f.prepare(Action::Read(selector("a")), None).is_ok());
        assert!(f.prepare(Action::Maintain, None).is_err());
        Ok(())
    }

    #[test]
    fn a_change_names_its_revision_and_a_real_difference() -> TestResult {
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        let refused = |action: Action| f.prepare(action, None).is_err();
        assert!(refused(set("a", None, None, 0)));
        assert!(refused(set("missing", Some(7), None, 0)));
        assert!(matches!(
            f.prepare(set("a", Some(7), None, 1), None),
            Err(HostError::Busy(_))
        ));
        let nothing = Action::Settings(Command::Space {
            space: "a".into(),
            learning: None,
            retain_days: None,
            review_days: None,
            expected_revision: 0,
        });
        assert!(refused(nothing));
        f.change("set", set("a", Some(7), Some(3), 0), None)?;
        // What is not named keeps its value.
        let learn = Action::Settings(Command::Space {
            space: "a".into(),
            learning: Some(Learning::ApprovedAutomatic),
            retain_days: None,
            review_days: None,
            expected_revision: 1,
        });
        f.change("learn", learn, None)?;
        let rules = f.state()?.rules("a");
        assert!(rules.learning == Learned::ApprovedAutomatic);
        assert_eq!((rules.retain_days, rules.review_days), (Some(7), Some(3)));
        let status = f.prepare(Action::Status, None)?;
        assert_eq!(status["spaces"][0]["settings_revision"], 2);
        // The row stays with default values, so no revision comes back.
        let reset = Action::Settings(Command::Space {
            space: "a".into(),
            learning: Some(Learning::Off),
            retain_days: Some(Days(None)),
            review_days: Some(Days(None)),
            expected_revision: 2,
        });
        f.change("reset", reset, None)?;
        let state = f.state()?;
        assert!(state.rules("a") == Rules::default() && state.settings_revision("a") == 3);
        let transcript = Action::Settings(Command::Transcript {
            keep: kept("off")?,
            expected_revision: 0,
        });
        assert!(refused(transcript));
        Ok(())
    }

    #[test]
    fn no_limit_and_an_unnamed_limit_never_share_a_confirmation() -> TestResult {
        let f = filled(Fixture::new(Mode::Hosted)?)?;
        f.change("keep-30", set("a", Some(30), Some(30), 0), None)?;
        let learn = |retain_days, review_days| {
            Action::Settings(Command::Space {
                space: "a".into(),
                learning: Some(Learning::Manual),
                retain_days,
                review_days,
                expected_revision: 1,
            })
        };
        let none = Some(Days(None));
        let unnamed = digest(&learn(None, None))?;
        assert_ne!(unnamed, digest(&learn(none, None))?);
        assert_ne!(unnamed, digest(&learn(None, none))?);
        let send = |action, confirm: Option<String>| {
            f.call(
                &SpaceArgs {
                    mode: Mode::Hosted,
                    mutation_id: Some("learn".into()),
                    confirm,
                    action,
                },
                None,
            )
        };
        let preview = send(learn(None, None), None)?;
        let token = preview["confirmation"].as_str().ok_or("confirmation")?;
        assert!(send(learn(none, None), Some(token.to_owned())).is_err());
        assert_eq!(f.state()?.rules("a").retain_days, Some(30));
        send(learn(None, None), Some(token.to_owned()))?;
        // The other command is no replay of the one that was committed.
        assert!(send(learn(none, None), None).is_err());
        assert_eq!(f.state()?.rules("a").retain_days, Some(30));
        Ok(())
    }

    /// Two private directories outside of the home of the fixture.
    fn vault() -> TestResult<(tempfile::TempDir, PathBuf, PathBuf)> {
        let root = tempfile::tempdir()?;
        for name in ["keys", "backups"] {
            let path = root.path().join(name);
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        let key = root.path().join("keys/key");
        let file = root.path().join("backups/first");
        Ok((root, key, file))
    }

    #[test]
    fn settings_travel_with_a_backup_and_a_removed_record_stays_removed() -> TestResult {
        let f = filled(Fixture::new(Mode::Local)?)?;
        let automatic = Action::Settings(Command::Space {
            space: "a".into(),
            learning: Some(Learning::ApprovedAutomatic),
            retain_days: Some(Days(Some(30))),
            review_days: None,
            expected_revision: 0,
        });
        f.change("settings", automatic, None)?;
        let days = Action::Settings(Command::Transcript {
            keep: kept("30")?,
            expected_revision: 0,
        });
        f.change("transcript", days, None)?;
        let (_vault, key_file, file) = vault()?;
        let key = backup::Command::CreateRecoveryKey {
            key_file: key_file.clone(),
        };
        f.change("recovery-key", Action::Backup(key), None)?;
        let create = backup::Command::Create {
            file: file.clone(),
            key_file: key_file.clone(),
            include_turns: false,
            include_private: false,
            shared_store: false,
        };
        f.change("backup", Action::Backup(create), None)?;
        age(&f, "a", 31)?;
        f.change("clean", Action::Maintain, None)?;
        // Without own values both come back from the backup.
        rewrite(&f, |state| {
            state.settings.clear();
            state.transcript = TranscriptPolicy::default();
        })?;
        let restore = backup::Command::Restore {
            file,
            key_file,
            shared_store: false,
        };
        f.change("restore", Action::Backup(restore), None)?;
        let state = f.state()?;
        let rules = state.rules("a");
        // Automatic learning is an approval and no backup brings one back.
        assert!(rules.learning == Learned::Manual && rules.retain_days == Some(30));
        assert_eq!(state.settings_revision("a"), 2);
        assert!(state.transcript.mode == TranscriptMode::Days);
        assert_eq!(state.transcript.days, Some(30));
        assert!(!live(&state, "a") && !live(&state, "c"));
        Ok(())
    }

    #[test]
    fn every_command_parses_and_only_showing_is_read_only() -> TestResult {
        let parse = |tail: &[&str]| -> TestResult<SpaceArgs> {
            let base = ["harw", "uia", "memory", "--device", "device-a", "spaces"];
            let cli = Cli::try_parse_from([base.as_slice(), tail].concat())?;
            let Some(Root::Uia {
                action: UiaAction::Memory(args),
            }) = cli.command
            else {
                return Err("wrong command".into());
            };
            let MemoryAction::Spaces(spaces) = args.action else {
                return Err("wrong memory action".into());
            };
            Ok(spaces)
        };
        assert!(parse(&["settings", "show"])?.action.readonly());
        assert!(!parse(&["maintain"])?.action.readonly());
        let space = |rest: &[&str]| {
            let head = ["settings", "space", "--space", "a"];
            parse(&[head.as_slice(), rest, &["--expected-revision", "0"]].concat())
        };
        let action = space(&["--learning", "approved-automatic", "--retain-days", "none"])?.action;
        assert!(!action.readonly() && !action.uses_device_grant() && !action.discloses());
        assert!(matches!(
            action,
            Action::Settings(Command::Space {
                learning: Some(Learning::ApprovedAutomatic),
                retain_days: Some(Days(None)),
                review_days: None,
                ..
            })
        ));
        for wrong in ["0", "3651", "-1", "off"] {
            assert!(space(&["--retain-days", wrong]).is_err());
        }
        let transcript = |keep: &str| {
            parse(&[
                "settings",
                "transcript",
                "--keep",
                keep,
                "--expected-revision",
                "0",
            ])
        };
        for keep in ["keep", "off", "30"] {
            assert!(transcript(keep).is_ok());
        }
        for wrong in ["none", "0", "3651"] {
            assert!(transcript(wrong).is_err());
        }
        Ok(())
    }
}
