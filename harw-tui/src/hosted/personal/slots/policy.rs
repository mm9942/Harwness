//! Rules the assistant works under in the background. A draft is plain data
//! that travels inside the offered commands. It carries no right, and only the
//! driver turns it into one change that the host previews first.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_args, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantBackgroundMode as Mode, AssistantBudgetResource as Resource,
    AssistantNoticeKind as Kind, AssistantPolicyLimitSource as LimitSource,
    AssistantPolicySettings as Settings, AssistantResearchMode as Research,
};
use harw_types::SessionId;
use jiff::Timestamp;
use zeroize::Zeroizing;

const TOPIC_BYTES: usize = 64;
const HOST_BYTES: usize = 253;
const SCOPE_BYTES: usize = 192;
/// Characters of the challenge ID that have to be typed.
const CODE_CHARS: usize = 6;

/// Every resource with its own limit, in the order of the page.
pub const RESOURCES: [Resource; 7] = [
    Resource::ModelCalls,
    Resource::Tokens,
    Resource::CostMicroUsd,
    Resource::WallSeconds,
    Resource::WebRequests,
    Resource::Wakes,
    Resource::Concurrent,
];

/// A security alert always arrives, so it is no choice here.
pub const KINDS: [Kind; 8] = [
    Kind::Reminder,
    Kind::Research,
    Kind::Outreach,
    Kind::Watch,
    Kind::Briefing,
    Kind::Proposal,
    Kind::Work,
    Kind::Approval,
];

/// Typed inputs of this function. The driver checks each one against its
/// live selection. The review is the token of the page the action came from.
#[derive(Clone)]
pub enum Action {
    Open,
    /// Reads the rules again and keeps the edits on top of them.
    Reload {
        draft: Option<Box<Draft>>,
    },
    /// Stops all background work at once.
    Pause {
        draft: Option<Box<Draft>>,
        review: String,
    },
    /// A draft stays local.
    Form {
        draft: Box<Draft>,
        page: Page,
        review: String,
    },
    Preview {
        draft: Box<Draft>,
        review: String,
    },
    /// Previews that the background work continues.
    Resume {
        draft: Option<Box<Draft>>,
        review: String,
    },
    /// Sends exactly the change that the driver keeps for this preview.
    Apply {
        approval: String,
        draft: Option<Box<Draft>>,
        review: String,
    },
    /// The command line names single edits and no draft. It only narrows.
    Set {
        edits: Vec<Edit>,
        confirm: Option<(String, Timestamp)>,
        review: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_policy.title", "Assistant rules")
}

/// The local pages of a draft.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Page {
    Mode,
    Lists,
    List(List),
    Budget,
    Retention,
    Quiet,
}

/// For each list, None adds no restriction and an empty list allows nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum List {
    Topics,
    Sources,
    Projects,
    Sessions,
}

impl List {
    pub const ALL: [Self; 4] = [Self::Topics, Self::Sources, Self::Projects, Self::Sessions];

    /// More rows than this are refused by the host.
    #[must_use]
    pub const fn max(self) -> usize {
        match self {
            Self::Projects => 16,
            Self::Topics | Self::Sources | Self::Sessions => 32,
        }
    }

    #[must_use]
    pub fn rows(self, settings: &Settings) -> Option<Vec<String>> {
        match self {
            Self::Topics => settings.topics.clone(),
            Self::Sources => settings.sources.clone(),
            Self::Projects => settings.projects.clone(),
            Self::Sessions => settings
                .sessions
                .as_ref()
                .map(|rows| rows.iter().map(|id| id.as_str().to_owned()).collect()),
        }
    }
}

/// Records with an age limit that the host already supports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Keep {
    Research,
    Notices,
}

impl Keep {
    pub const ALL: [Self; 2] = [Self::Research, Self::Notices];

    #[must_use]
    pub const fn days(self, settings: &Settings) -> Option<u16> {
        match self {
            Self::Research => settings.retention.research_days,
            Self::Notices => settings.retention.notice_days,
        }
    }
}

/// The own limit of these settings. None sets none, zero allows nothing.
#[must_use]
pub fn limit(settings: &Settings, resource: Resource) -> Option<u64> {
    let budget = &settings.budget;
    match resource {
        Resource::ModelCalls => budget.model_calls.map(u64::from),
        Resource::Tokens => budget.tokens,
        Resource::CostMicroUsd => budget.cost_micro_usd,
        Resource::WallSeconds => budget.wall_seconds,
        Resource::WebRequests => budget.web_requests.map(u64::from),
        Resource::Wakes => budget.wakes.map(u64::from),
        Resource::Concurrent => budget.concurrent.map(u64::from),
    }
}

/// One new value for one field. The age limit of memories has none, because
/// the host refuses it for now.
#[derive(Clone)]
pub enum Edit {
    Background(Mode),
    MemoryCapture(bool),
    Research(Research),
    Rows(List, Option<Vec<String>>),
    Limit(Resource, Option<u64>),
    Keep(Keep, Option<u64>),
    Quiet(Vec<Kind>),
}

impl Edit {
    /// None if the host would refuse the value.
    #[must_use]
    pub fn apply(&self, settings: &Settings) -> Option<Settings> {
        let mut next = settings.clone();
        match self {
            Self::Background(mode) => next.background = *mode,
            Self::MemoryCapture(on) => next.memory_capture = *on,
            Self::Research(mode) => next.research = *mode,
            Self::Rows(List::Topics, rows) => next.topics.clone_from(rows),
            Self::Rows(List::Sources, rows) => next.sources.clone_from(rows),
            Self::Rows(List::Projects, rows) => next.projects.clone_from(rows),
            Self::Rows(List::Sessions, rows) => {
                next.sessions = match rows {
                    Some(rows) => Some(
                        rows.iter()
                            .map(|id| SessionId::try_from_str(id.as_str()).ok())
                            .collect::<Option<Vec<_>>>()?,
                    ),
                    None => None,
                };
            }
            Self::Limit(resource, value) => {
                let small = || value.map(u32::try_from).transpose().ok();
                let budget = &mut next.budget;
                match resource {
                    Resource::ModelCalls => budget.model_calls = small()?,
                    Resource::Tokens => budget.tokens = *value,
                    Resource::CostMicroUsd => budget.cost_micro_usd = *value,
                    Resource::WallSeconds => budget.wall_seconds = *value,
                    Resource::WebRequests => budget.web_requests = small()?,
                    Resource::Wakes => budget.wakes = small()?,
                    Resource::Concurrent => {
                        budget.concurrent = value.map(u16::try_from).transpose().ok()?;
                    }
                }
            }
            Self::Keep(keep, days) => {
                let days = days.map(u16::try_from).transpose().ok()?;
                match keep {
                    Keep::Research => next.retention.research_days = days,
                    Keep::Notices => next.retention.notice_days = days,
                }
            }
            Self::Quiet(kinds) => next.quiet_notices.clone_from(kinds),
        }
        next.validate().is_ok().then_some(next)
    }
}

/// The order of a list means nothing, so the same rows are no change.
fn settled(mut next: Settings, base: &Settings) -> Settings {
    fn rows<T: Clone + PartialEq>(next: &mut Vec<T>, base: &[T]) {
        if next.len() == base.len()
            && next.iter().all(|row| base.contains(row))
            && base.iter().all(|row| next.contains(row))
        {
            base.clone_into(next);
        }
    }
    fn list<T: Clone + PartialEq>(next: &mut Option<Vec<T>>, base: Option<&Vec<T>>) {
        if let (Some(next), Some(base)) = (next, base) {
            rows(next, base);
        }
    }
    list(&mut next.topics, base.topics.as_ref());
    list(&mut next.sources, base.sources.as_ref());
    list(&mut next.projects, base.projects.as_ref());
    list(&mut next.sessions, base.sessions.as_ref());
    rows(&mut next.quiet_notices, &base.quiet_notices);
    next
}

/// Edits on top of the rules that were read last.
#[derive(Clone, Eq, PartialEq)]
pub struct Draft {
    pub revision: u64,
    pub paused: bool,
    pub base: Settings,
    pub wanted: Settings,
}

impl Draft {
    #[must_use]
    pub fn new(revision: u64, paused: bool, settings: &Settings) -> Self {
        Self {
            revision,
            paused,
            base: settings.clone(),
            wanted: settings.clone(),
        }
    }

    #[must_use]
    pub fn changed(&self) -> bool {
        self.wanted != self.base
    }

    /// None if the host would refuse the value.
    #[must_use]
    pub fn with(&self, edit: &Edit) -> Option<Self> {
        Some(Self {
            wanted: settled(edit.apply(&self.wanted)?, &self.base),
            ..self.clone()
        })
    }

    /// A field the owner did not touch takes the new value, an edited one
    /// stays. Each limit, each age and each list is its own field.
    #[must_use]
    pub fn rebased(&self, revision: u64, paused: bool, next: &Settings) -> Self {
        fn pick<T: Clone + PartialEq>(base: &T, wanted: &T, next: &T) -> T {
            let value = if wanted == base { next } else { wanted };
            value.clone()
        }
        macro_rules! merged {
            ($($field:ident).+) => {
                pick(
                    &self.base.$($field).+,
                    &self.wanted.$($field).+,
                    &next.$($field).+,
                )
            };
        }
        let mut wanted = next.clone();
        wanted.background = merged!(background);
        wanted.memory_capture = merged!(memory_capture);
        wanted.research = merged!(research);
        wanted.topics = merged!(topics);
        wanted.sources = merged!(sources);
        wanted.projects = merged!(projects);
        wanted.sessions = merged!(sessions);
        wanted.budget.model_calls = merged!(budget.model_calls);
        wanted.budget.tokens = merged!(budget.tokens);
        wanted.budget.cost_micro_usd = merged!(budget.cost_micro_usd);
        wanted.budget.wall_seconds = merged!(budget.wall_seconds);
        wanted.budget.web_requests = merged!(budget.web_requests);
        wanted.budget.wakes = merged!(budget.wakes);
        wanted.budget.concurrent = merged!(budget.concurrent);
        wanted.retention.research_days = merged!(retention.research_days);
        wanted.retention.notice_days = merged!(retention.notice_days);
        wanted.quiet_notices = merged!(quiet_notices);
        Self {
            revision,
            paused,
            base: next.clone(),
            wanted: settled(wanted, next),
        }
    }
}

/// Exact decimal dollars, never a float.
#[must_use]
pub fn dollars(micro: u64) -> String {
    let fraction = format!("{:06}", micro % 1_000_000);
    let fraction = fraction.trim_end_matches('0');
    format!("{}.{fraction:0<2}", micro / 1_000_000)
}

/// A whole number, or dollars with at most six decimals for a cost.
fn amount(resource: Resource, text: &str) -> Option<u64> {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if resource != Resource::CostMicroUsd {
        return if digits(text) { text.parse().ok() } else { None };
    }
    let (whole, fraction) = text.split_once(['.', ',']).unwrap_or((text, "0"));
    if !digits(whole) || !digits(fraction) || fraction.len() > 6 {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    let fraction: u64 = format!("{fraction:0<6}").parse().ok()?;
    whole.checked_mul(1_000_000)?.checked_add(fraction)
}

/// A field with a typed value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Field {
    /// One more row.
    Row(List),
    Limit(Resource),
    Days(Keep),
}

#[derive(Clone)]
enum Entry {
    Edit(Field, Box<Draft>),
    /// Confirms a change that allows more.
    Code {
        text: String,
        code: String,
        approval: String,
        draft: Option<Box<Draft>>,
    },
}

/// Editor for one value of a draft, or for the code of a confirmation.
#[derive(Clone)]
pub struct Input {
    entry: Entry,
    review: String,
}

impl Input {
    #[must_use]
    pub fn edit(field: Field, draft: Draft, review: String) -> Self {
        Self {
            entry: Entry::Edit(field, Box::new(draft)),
            review,
        }
    }

    /// `text` is everything that the owner confirms with this code.
    #[must_use]
    pub fn confirm(
        text: String,
        stepup_id: &str,
        approval: String,
        draft: Option<Box<Draft>>,
        review: String,
    ) -> Self {
        Self {
            entry: Entry::Code {
                text,
                code: stepup_id.chars().take(CODE_CHARS).collect(),
                approval,
                draft,
            },
            review,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        match self.entry {
            Entry::Edit(..) => tr(
                "uia_policy.input_line",
                "Single line · Enter Keep in the draft",
            ),
            Entry::Code { .. } => tr("uia_policy.code_line", "Code · Enter Confirm this change"),
        }
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match self.entry {
            Entry::Edit(Field::Row(List::Topics), _) => TOPIC_BYTES,
            Entry::Edit(Field::Row(List::Sources), _) => HOST_BYTES,
            Entry::Edit(Field::Row(List::Projects | List::Sessions), _) => SCOPE_BYTES,
            Entry::Edit(Field::Limit(_) | Field::Days(_), _) | Entry::Code { .. } => 32,
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(String::new());
        let (heading, hint) = match &self.entry {
            Entry::Edit(Field::Row(list), _) => {
                let (key, english) = list_text(*list);
                let hint = match list {
                    List::Topics => tr("uia_policy.hint_topic", "One topic"),
                    List::Sources => tr(
                        "uia_policy.hint_source",
                        "Exact host name, for example docs.example.org",
                    ),
                    List::Projects => tr("uia_policy.hint_project", "ID of one project"),
                    List::Sessions => tr("uia_policy.hint_session", "ID of one session"),
                };
                (tr(key, english), hint)
            }
            Entry::Edit(Field::Limit(resource), form) => {
                if let Some(value) = limit(&form.wanted, *resource) {
                    *draft = Zeroizing::new(if *resource == Resource::CostMicroUsd {
                        dollars(value)
                    } else {
                        value.to_string()
                    });
                }
                let (key, english) = resource_text(*resource);
                let hint = if *resource == Resource::CostMicroUsd {
                    tr(
                        "uia_policy.hint_cost",
                        "Amount in US dollars. An empty entry sets no own limit, 0 allows nothing.",
                    )
                } else {
                    tr(
                        "uia_policy.hint_limit",
                        "Whole number. An empty entry sets no own limit, 0 allows nothing.",
                    )
                };
                (tr(key, english), hint)
            }
            Entry::Edit(Field::Days(keep), form) => {
                if let Some(days) = keep.days(&form.wanted) {
                    *draft = Zeroizing::new(days.to_string());
                }
                let (key, english) = keep_text(*keep);
                let hint = tr(
                    "uia_policy.hint_days",
                    "Days from 1 to 3650. An empty entry keeps them until they are deleted.",
                );
                (tr(key, english), hint)
            }
            Entry::Code { text, code, .. } => {
                let ask = tr_args(
                    "uia_policy.code",
                    "Type {code} to confirm exactly this change.",
                    &[("code", code)],
                );
                return format!("{text}\n\n{ask}");
            }
        };
        format!("{heading}\n{hint}")
    }

    /// None keeps the editor open, so nothing the owner wrote is lost.
    pub(in super::super) fn finish(&self, typed: &str) -> Option<Command> {
        let typed = typed.trim();
        let action = match &self.entry {
            Entry::Edit(field, form) => {
                let (edit, page) = match field {
                    Field::Row(list) => {
                        let mut row = typed.to_owned();
                        if *list == List::Sources {
                            row.make_ascii_lowercase();
                        }
                        let mut rows = list.rows(&form.wanted).unwrap_or_default();
                        rows.push(row);
                        (Edit::Rows(*list, Some(rows)), Page::List(*list))
                    }
                    Field::Limit(resource) => {
                        let value = if typed.is_empty() {
                            None
                        } else {
                            Some(amount(*resource, typed)?)
                        };
                        (Edit::Limit(*resource, value), Page::Budget)
                    }
                    Field::Days(keep) => {
                        let value = if typed.is_empty() {
                            None
                        } else {
                            Some(typed.parse().ok()?)
                        };
                        (Edit::Keep(*keep, value), Page::Retention)
                    }
                };
                Action::Form {
                    draft: Box::new(form.with(&edit)?),
                    page,
                    review: self.review.clone(),
                }
            }
            Entry::Code {
                code,
                approval,
                draft,
                ..
            } => {
                if code.len() != CODE_CHARS || typed != code {
                    return None;
                }
                Action::Apply {
                    approval: approval.clone(),
                    draft: draft.clone(),
                    review: self.review.clone(),
                }
            }
        };
        Some(Command::Domain(Domain::Policy(action)))
    }
}

const fn list_text(list: List) -> (&'static str, &'static str) {
    match list {
        List::Topics => ("uia_policy.topics", "Topics"),
        List::Sources => ("uia_policy.sources", "Web sources"),
        List::Projects => ("uia_policy.projects", "Projects"),
        List::Sessions => ("uia_policy.sessions", "Sessions"),
    }
}

#[must_use]
pub fn list(language: UiLanguage, list: List) -> &'static str {
    let (key, english) = list_text(list);
    tr_for(language, key, english)
}

const fn resource_text(resource: Resource) -> (&'static str, &'static str) {
    match resource {
        Resource::ModelCalls => ("uia_policy.model_calls", "Model calls per day"),
        Resource::Tokens => ("uia_policy.tokens", "Tokens per day"),
        Resource::CostMicroUsd => ("uia_policy.cost", "Cost per day"),
        Resource::WallSeconds => ("uia_policy.wall_seconds", "Running time per day"),
        Resource::WebRequests => ("uia_policy.web_requests", "Web requests per day"),
        Resource::Wakes => ("uia_policy.wakes", "Automatic starts per day"),
        Resource::Concurrent => ("uia_policy.concurrent", "Jobs at the same time"),
    }
}

#[must_use]
pub fn resource(language: UiLanguage, resource: Resource) -> &'static str {
    let (key, english) = resource_text(resource);
    tr_for(language, key, english)
}

const fn keep_text(keep: Keep) -> (&'static str, &'static str) {
    match keep {
        Keep::Research => ("uia_policy.keep_research", "Keep finished research"),
        Keep::Notices => ("uia_policy.keep_notices", "Keep notices"),
    }
}

#[must_use]
pub fn keep(language: UiLanguage, keep: Keep) -> &'static str {
    let (key, english) = keep_text(keep);
    tr_for(language, key, english)
}

#[must_use]
pub fn mode(language: UiLanguage, mode: Mode) -> &'static str {
    let (key, english) = match mode {
        Mode::Off => ("uia_policy.mode_off", "off"),
        Mode::Observe => (
            "uia_policy.mode_observe",
            "only checks and conversation openings",
        ),
        Mode::ApprovedWork => ("uia_policy.mode_approved", "also approved jobs"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn research(language: UiLanguage, mode: Research) -> &'static str {
    let (key, english) = match mode {
        Research::SuggestOnly => ("uia_policy.research_suggest", "only suggest"),
        Research::Authorized => ("uia_policy.research_allowed", "allowed"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn source(language: UiLanguage, source: LimitSource) -> &'static str {
    let (key, english) = match source {
        LimitSource::Policy => ("uia_policy.from_policy", "these rules"),
        LimitSource::BuiltIn => ("uia_policy.from_built_in", "built-in ceiling"),
        LimitSource::Grant => ("uia_policy.from_grant", "release by the owner"),
        LimitSource::OwnerPool => ("uia_policy.from_pool", "shared budget of the owner"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn kind(language: UiLanguage, kind: Kind) -> &'static str {
    let (key, english) = match kind {
        Kind::Reminder => ("uia_policy.kind_reminder", "Reminder"),
        Kind::Research => ("uia_policy.kind_research", "Research"),
        Kind::Outreach => ("uia_policy.kind_outreach", "Message"),
        Kind::Watch => ("uia_policy.kind_watch", "Watch"),
        Kind::Briefing => ("uia_policy.kind_briefing", "Briefing"),
        Kind::Proposal => ("uia_policy.kind_proposal", "Proposal"),
        Kind::Work => ("uia_policy.kind_work", "Work"),
        Kind::Approval => ("uia_policy.kind_approval", "Approval"),
        Kind::Security => ("uia_policy.kind_security", "Security"),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), &'static str>;

    fn settings() -> Result<Settings, &'static str> {
        serde_json::from_value(serde_json::json!({
            "background": "observe", "memory_capture": true, "research": "suggest_only",
            "topics": ["one", "two"], "budget": {"tokens": 5}, "retention": {"memory_days": 9}
        }))
        .map_err(|_| "settings")
    }

    fn draft() -> Result<Draft, &'static str> {
        Ok(Draft::new(3, false, &settings()?))
    }

    #[test]
    fn no_restriction_and_nothing_allowed_stay_apart() -> TestResult {
        let draft = draft()?;
        let rows = |rows| draft.with(&Edit::Rows(List::Topics, rows)).ok_or("rows");
        assert!(rows(None)?.wanted.topics.is_none());
        assert!(rows(Some(Vec::new()))?.wanted.topics.is_some_and(|rows| rows.is_empty()));
        // The order alone is no change.
        assert!(!rows(Some(vec!["two".into(), "one".into()]))?.changed());
        // The hidden age limit travels along.
        assert_eq!(rows(None)?.wanted.retention.memory_days, Some(9));
        assert!(draft.with(&Edit::Keep(Keep::Notices, Some(0))).is_none());
        assert!(draft.with(&Edit::Limit(Resource::Concurrent, Some(65_536))).is_none());
        Ok(())
    }

    #[test]
    fn a_rebase_keeps_edited_fields_and_takes_every_other_one() -> TestResult {
        let draft = draft()?
            .with(&Edit::Limit(Resource::Tokens, Some(4)))
            .ok_or("tokens")?;
        let mut next = settings()?;
        next.budget.tokens = Some(7);
        next.budget.wakes = Some(2);
        next.topics = None;
        let rebased = draft.rebased(4, true, &next);
        assert!(rebased.base == next && rebased.revision == 4 && rebased.paused);
        assert_eq!(rebased.wanted.budget.tokens, Some(4));
        assert_eq!(rebased.wanted.budget.wakes, Some(2));
        assert!(rebased.wanted.topics.is_none());
        next.budget.tokens = Some(4);
        assert!(!draft.rebased(5, true, &next).changed());
        Ok(())
    }

    #[test]
    fn an_amount_is_exact_and_an_empty_entry_is_no_limit() -> TestResult {
        assert_eq!(amount(Resource::CostMicroUsd, "1,5"), Some(1_500_000));
        assert_eq!(dollars(1_500_000), "1.50");
        assert_eq!(dollars(1), "0.000001");
        assert_eq!(amount(Resource::CostMicroUsd, &dollars(u64::MAX)), Some(u64::MAX));
        for wrong in ["-1", "+1", "1.0000001", "1.", "x"] {
            assert!(amount(Resource::CostMicroUsd, wrong).is_none(), "{wrong}");
        }
        for (typed, limit) in [("", None), ("0", Some(0))] {
            let input = Input::edit(Field::Limit(Resource::Tokens), draft()?, "review".into());
            let Some(Command::Domain(Domain::Policy(Action::Form { draft, page, .. }))) =
                input.finish(typed)
            else {
                return Err("no draft");
            };
            assert_eq!((draft.wanted.budget.tokens, page), (limit, Page::Budget));
        }
        Ok(())
    }

    #[test]
    fn a_wrong_row_keeps_the_editor_open() -> TestResult {
        for (list, typed) in [
            (List::Topics, "one"),
            (List::Topics, " "),
            (List::Sources, "*.example.org"),
            (List::Sessions, ""),
        ] {
            let input = Input::edit(Field::Row(list), draft()?, String::new());
            assert!(input.finish(typed).is_none(), "{list:?} {typed}");
        }
        Ok(())
    }

    #[test]
    fn only_the_exact_code_confirms() -> TestResult {
        let mut input = Input::confirm(
            "whole text".into(),
            &"ab12".repeat(8),
            "approval".into(),
            None,
            "review".into(),
        );
        let heading = input.open(&mut Zeroizing::default());
        assert!(heading.starts_with("whole text\n") && heading.contains("ab12ab"));
        for wrong in ["", "ab12a", "ab12ab1", "AB12AB"] {
            assert!(input.finish(wrong).is_none(), "{wrong}");
        }
        assert!(matches!(
            input.finish("ab12ab"),
            Some(Command::Domain(Domain::Policy(Action::Apply { approval, .. })))
                if approval == "approval"
        ));
        Ok(())
    }
}
