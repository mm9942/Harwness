//! `DiaryToolProvider` — das Lese-Werkzeug `diary.read` (Plan D3,
//! `docs/design/knowledge-surfaces.md` §3).
//!
//! # Verantwortung
//! Ein Agent darf sein **eigenes** Tagebuch lesen: die automatischen Einträge
//! (Compaction, Sitzungsende, Traum-Reflexion) und Operator-Notizen in
//! `diary/<agent-id>/`. Die Agent-Id wird beim Bau des Providers von der
//! Montage gebunden (derselbe Agent, unter dem die Runtime die automatischen
//! Einträge schreibt) — nie aus einem Argument. Der
//! [`ToolExecutionContext`] trägt nur die Sitzungs-Id; anders als die
//! sitzungsgebundene Workbench (`workbench_tools.rs`, Autor
//! `model@<session>`) ist das Tagebuch agentengebunden und überdauert
//! Sitzungen, darum kommt die Identität aus der Montage.
//!
//! # Sichtbarkeit
//! Automatische Einträge tragen `OperatorOnly`, damit `/diary` sie dem
//! Operator zeigt; `VisibilityScope::visible_to_caller` ließe einen Agenten
//! (`SelfOnly`) nichts sehen. Das Werkzeug prüft deshalb die Identität selbst
//! (D0-Hinweis „eigene Einträge gegen die Agent-Id"): gelesen wird
//! ausschließlich das Verzeichnis des gebundenen Agenten, und nur Tage, deren
//! Halter ([`harw_knowledge::diary::DiaryDay::agent_id`]) dieser Agent ist.
//! Die reservierte Operator-Id `operator` wird nie gebunden.
//!
//! # Projektgedächtnis (Plan 24)
//! Mit [`ToolMemory`] ([`DiaryToolProvider::with_project_memory`]) liest ein
//! isoliertes Projekt das Tagebuch seines Anteils. Erlaubte fremde Einträge
//! desselben Agenten und Zeitraums stehen getrennt unter `foreign`, mit Quelle
//! und gemeinsamem Turn-Budget; `total` zählt nur die eigenen.
//!
//! # Rechteklasse
//! Lesend, [`Permission::ReadWorkspace`]
//! ([`DiaryToolProvider::TOOL_PERMISSIONS`]). Nur beim Lesen eines
//! freigegebenen Anteils wird die Sitzung dort als Leserin verzeichnet
//! (harness-eigener Zustand).
//!
//! # Deckel
//! Höchstens [`MAX_RANGE_DAYS`] Tage je Aufruf, [`MAX_ENTRIES`] Einträge und
//! [`MAX_OUTPUT_BYTES`] Text; bei Überschreitung gewinnen die jüngsten
//! Einträge und `truncated` ist `true`.
//!
//! # Fehler
//! Kein Aufruf gibt `Err` zurück: ungültige Argumente und Speicherfehler
//! werden als [`ToolOutput::error`] gemeldet.

use std::collections::BTreeMap;
use std::sync::Arc;

use harw_extension_api::{
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput,
    ToolSpec,
};
use harw_home::PartLayout;
use harw_knowledge::diary::{self, DiaryDay, DiaryTrigger};
use harw_knowledge::{AgentId, KnowledgeOrigin, KnowledgeStore};
use harw_tools::args::parse_args_or_default;
use harw_tools::schema_helpers::string_property;
use harw_tools::{AdditionalProperties, FunctionToolSpec, JsonSchema, JsonSchemaType, Permission};
use serde::Deserialize;

use crate::memory_tools::{FoundHits, MemoryCall, ToolMemory, guarded, mark_origin};

/// Name des Lese-Werkzeugs.
pub const DIARY_READ: &str = "diary.read";

/// Größter Datumsbereich eines Aufrufs in Tagen (inklusive beider Enden).
pub const MAX_RANGE_DAYS: i64 = 31;

/// Höchstzahl gelieferter Einträge je Aufruf.
pub const MAX_ENTRIES: usize = 50;

/// Obergrenze der gelieferten Eintragstexte in Bytes.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// Die reservierte Autor-Id des Operators (`harw_ops::knowledge_common`).
const OPERATOR_ID: &str = "operator";

/// Recent own-project diary records, at most MAX_ENTRIES from one day.
/// These are trigger counts, not assertions about completed work, validated
/// facts, or causes. No entry text, date, origin or identity is included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NativeDiaryActivity {
    pub end_session: u16,
    pub compaction: u16,
    pub dream_reflection: u16,
    pub manual: u16,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDiaryRefusal {
    Denied,
    InvalidDate,
    Unreadable,
}

/// Das Diary-Lese-Werkzeug über einem geteilten Wissensspeicher, gebunden an
/// einen Agenten.
#[derive(Debug, Clone)]
pub struct DiaryToolProvider {
    store: Arc<KnowledgeStore>,
    agent: AgentId,
    memory: Option<ToolMemory>,
}

impl DiaryToolProvider {
    /// Baut den Provider.
    ///
    /// # Argumente
    /// - `store` (`Arc<KnowledgeStore>`): derselbe Speicher wie
    ///   `RuntimeServices::knowledge_store`.
    /// - `agent` (`AgentId`): der Agent der Montage, dessen Tagebuch gelesen
    ///   werden darf (dieselbe Id, unter der die Runtime automatische
    ///   Einträge schreibt).
    #[must_use]
    pub fn new(store: Arc<KnowledgeStore>, agent: AgentId) -> Self {
        Self {
            store,
            agent,
            memory: None,
        }
    }

    /// Bindet das aufgelöste Projektgedächtnis der Sitzung; `None` ändert
    /// nichts.
    #[must_use]
    pub fn with_project_memory(mut self, memory: Option<ToolMemory>) -> Self {
        self.memory = memory;
        self
    }

    /// Observe the real mounted diary's own explicitly labelled project
    /// entries. The host must authenticate the owning session and current
    /// ReadWorkspace permission for this actual provider in `current`;
    /// an agent label alone is not authorization. No new tool is registered.
    /// No generic visibility rule is changed: like diary.read only the
    /// mounted agent's own diary is eligible. Shared/released entries and
    /// legacy unknown origins are deliberately not included.
    pub fn native_diary_activity(
        &self,
        date: &str,
        mut current: impl FnMut(&AgentId) -> bool,
    ) -> Result<Option<NativeDiaryActivity>, NativeDiaryRefusal> {
        if parse_day(date).is_none() {
            return Err(NativeDiaryRefusal::InvalidDate);
        }
        if self.agent.as_str() == OPERATOR_ID
            || diary::validate_agent_id(&self.agent).is_err()
            || !current(&self.agent)
        {
            return Err(NativeDiaryRefusal::Denied);
        }
        let memory = self.memory.as_ref().ok_or(NativeDiaryRefusal::Denied)?;
        let filter = memory.native_diary_filter(&self.store)
            .map_err(|_| NativeDiaryRefusal::Denied)?;
        let day = diary::read_day_entries_from_origins(
            &self.store, &self.agent, date, &filter,
        ).map_err(|_| NativeDiaryRefusal::Unreadable)?;
        // Recheck even on absence, and never attach foreign knowledge.
        if !current(&self.agent)
            || memory.native_diary_filter(&self.store).ok().as_ref() != Some(&filter)
        {
            return Err(NativeDiaryRefusal::Denied);
        }
        let Some(day) = day else { return Ok(None); };
        // Do not infer a trigger category from the legacy Markdown fallback
        // (unknown triggers can be represented as Manual there).
        if day.agent_id != self.agent || day.date != date || !day.structured {
            return Ok(None);
        }
        let mut activity = NativeDiaryActivity {
            truncated: day.entries.len() > MAX_ENTRIES,
            ..Default::default()
        };
        for entry in day.entries.into_iter().rev().take(MAX_ENTRIES) {
            match entry.trigger {
                DiaryTrigger::EndOfSession => activity.end_session += 1,
                DiaryTrigger::Compaction => activity.compaction += 1,
                DiaryTrigger::DreamReflection => activity.dream_reflection += 1,
                DiaryTrigger::Manual => activity.manual += 1,
            }
        }
        Ok(Some(activity))
    }
}

// `diary.read` liest nur das eigene Tagebuch (`ReadWorkspace`); der Provider
// deklariert keine Parallelitäts-Zusage (Standard `none`).
harw_tools::tool_provider! {
    impl for DiaryToolProvider as provider {
        DIARY_READ => {
            spec: read_spec(),
            permission: Permission::ReadWorkspace,
            executor: DiaryReadExecutor {
                store: Arc::clone(&provider.store),
                agent: provider.agent.clone(),
                memory: provider.memory.clone(),
            },
        },
    }
}

fn read_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "from".to_owned(),
        string_property("Erster Tag (YYYY-MM-DD, UTC). Ohne Angabe: heute bzw. `to`."),
    );
    props.insert(
        "to".to_owned(),
        string_property("Letzter Tag (YYYY-MM-DD, UTC). Ohne Angabe: heute."),
    );
    let mut trigger = string_property("Nur Einträge dieses Auslösers.");
    trigger.enum_values = Some(
        [
            DiaryTrigger::EndOfSession,
            DiaryTrigger::Compaction,
            DiaryTrigger::DreamReflection,
            DiaryTrigger::Manual,
        ]
        .into_iter()
        .map(|trigger| serde_json::json!(trigger.label()))
        .collect(),
    );
    props.insert("trigger".to_owned(), trigger);
    let parameters = JsonSchema {
        schema_type: Some(JsonSchemaType::Object),
        properties: Some(props),
        required: Some(Vec::new()),
        additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
        ..Default::default()
    }
    .into_strict();
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(DIARY_READ),
        description: format!(
            "Liest DEIN eigenes Tagebuch (Zusammenfassungen nach Verdichtungen, \
             Sitzungsenden, Reflexionen, Operator-Notizen) für einen Datumsbereich; \
             ohne Angaben heute. Höchstens {MAX_RANGE_DAYS} Tage, {MAX_ENTRIES} Einträge \
             und {} KiB je Aufruf, die jüngsten gewinnen. Nur lesend.",
            MAX_OUTPUT_BYTES / 1024
        ),
        parameters,
        strict: true,
    })
}

struct DiaryReadExecutor {
    store: Arc<KnowledgeStore>,
    agent: AgentId,
    memory: Option<ToolMemory>,
}

impl ToolExecutor for DiaryReadExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let arguments = call.arguments.clone();
        let session = context.session_id().to_string();
        let turn = context.turn_id().to_string();
        Box::pin(async move {
            let now = jiff::Timestamp::now();
            Ok(match &self.memory {
                None => execute_read(&self.store, &self.agent, arguments, now),
                Some(memory) => read_in_context(
                    memory.call(&session, &turn),
                    &self.store,
                    &self.agent,
                    arguments,
                    now,
                ),
            })
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    trigger: Option<String>,
}

/// Ein gelieferter Eintrag.
struct Found {
    date: String,
    time: String,
    trigger: &'static str,
    text: String,
    origin: KnowledgeOrigin,
}

impl Found {
    fn into_json(self) -> serde_json::Value {
        serde_json::json!({
            "date": self.date,
            "time": self.time,
            "trigger": self.trigger,
            "text": self.text,
        })
    }
}

/// Die Einträge von `agent` mit dem gewünschten Auslöser, aufsteigend.
fn entries_of(days: Vec<DiaryDay>, agent: &AgentId, trigger: Option<DiaryTrigger>) -> Vec<Found> {
    days.into_iter()
        // Identitätsprüfung statt Sichtbarkeit (Moduldoku).
        .filter(|day| &day.agent_id == agent)
        .flat_map(|day| {
            let date = day.date;
            day.entries.into_iter().map(move |entry| Found {
                date: date.clone(),
                time: entry.recorded_at.strftime("%H:%M:%S").to_string(),
                trigger: entry.trigger.label(),
                text: entry.text,
                origin: entry.origin,
            })
        })
        .filter(|entry| trigger.is_none_or(|wanted| entry.trigger == wanted.label()))
        .collect()
}

/// Hängt die fremden Einträge desselben Agenten und Zeitraums an `output`.
/// Angeboten werden die jüngsten zuerst, ausgegeben wird aufsteigend.
fn attach_foreign(
    call: MemoryCall<'_>,
    agent: &AgentId,
    (from, to): (&str, &str),
    trigger: Option<DiaryTrigger>,
    output: &mut serde_json::Value,
) -> Result<(), String> {
    const TEXT: &str = "text";
    let mut foreign = call.foreign(MAX_ENTRIES);
    foreign.add_shared(TEXT, |store, filter| {
        let days = diary::read_range_from_origins(store, agent, from, to, filter)
            .map_err(|error| error.to_string())?;
        let hits = entries_of(days, agent, trigger)
            .into_iter()
            .rev()
            .map(|entry| {
                let origin = entry.origin.clone();
                let mut hit = entry.into_json();
                mark_origin(&mut hit, &origin);
                hit
            })
            .collect();
        Ok(FoundHits {
            hits,
            truncated: false,
        })
    });
    foreign.add_released(TEXT, |dir| {
        let store = KnowledgeStore::new(&PartLayout::at(dir.to_path_buf()).knowledge);
        let days = diary::read_range(&store, agent, from, to).map_err(|error| error.to_string())?;
        let hits = entries_of(days, agent, trigger)
            .into_iter()
            .rev()
            .map(Found::into_json)
            .collect();
        Ok(FoundHits {
            hits,
            truncated: false,
        })
    });
    foreign.arrange(|hits| {
        let time = |hit: &serde_json::Value| {
            let text = |key: &str| hit[key].as_str().unwrap_or_default().to_owned();
            (text("date"), text("time"))
        };
        // Das Umdrehen erhält die Schreibreihenfolge gleicher Zeitpunkte.
        hits.reverse();
        hits.sort_by_key(time);
    });
    foreign.attach(output)
}

/// `diary.read` mit aufgelöstem Projektgedächtnis.
fn read_in_context(
    call: MemoryCall<'_>,
    store: &KnowledgeStore,
    agent: &AgentId,
    arguments: serde_json::Value,
    now: jiff::Timestamp,
) -> ToolOutput {
    guarded(
        Some(call.memory),
        DIARY_READ,
        |memory| memory.check_knowledge_read(store),
        || read_with(store, agent, Some(call), arguments, now),
    )
}

/// Kern von `diary.read` (testbar ohne Sandbox-Kontext).
fn execute_read(
    store: &KnowledgeStore,
    agent: &AgentId,
    arguments: serde_json::Value,
    now: jiff::Timestamp,
) -> ToolOutput {
    read_with(store, agent, None, arguments, now)
}

fn read_with(
    store: &KnowledgeStore,
    agent: &AgentId,
    call: Option<MemoryCall<'_>>,
    arguments: serde_json::Value,
    now: jiff::Timestamp,
) -> ToolOutput {
    let fail = |detail: String| ToolOutput::error(format!("{DIARY_READ}: {detail}"));
    if agent.as_str() == OPERATOR_ID || diary::validate_agent_id(agent).is_err() {
        return fail("kein Agenten-Tagebuch für diese Sitzung".to_owned());
    }
    let args: ReadArgs = match parse_args_or_default(DIARY_READ, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    let today = now.strftime("%Y-%m-%d").to_string();
    let to = args.to.unwrap_or_else(|| today.clone());
    let from = args.from.unwrap_or_else(|| to.clone());
    let (from_date, to_date) = match (parse_day(&from), parse_day(&to)) {
        (Some(from_date), Some(to_date)) => (from_date, to_date),
        _ => return fail(format!("ungültiges Datum '{from}'/'{to}' (YYYY-MM-DD)")),
    };
    if from_date > to_date {
        return fail(format!("'from' ({from}) liegt nach 'to' ({to})"));
    }
    let span = from_date.until(to_date).map(|span| span.get_days());
    if !matches!(span, Ok(days) if i64::from(days) < MAX_RANGE_DAYS) {
        return fail(format!("Bereich größer als {MAX_RANGE_DAYS} Tage"));
    }
    let trigger = match args.trigger.as_deref() {
        None => None,
        Some(label) => match DiaryTrigger::from_label(label) {
            Some(trigger) => Some(trigger),
            None => return fail(format!("unbekannter trigger '{label}'")),
        },
    };
    let days = match diary::read_range(store, agent, &from, &to) {
        Ok(days) => days,
        Err(error) => return fail(error.to_string()),
    };
    let mut found = entries_of(days, agent, trigger);
    let total = found.len();
    // Die jüngsten Einträge gewinnen: von hinten füllen, dann umdrehen.
    let mut kept: Vec<Found> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    while let Some(mut entry) = found.pop() {
        if kept.len() >= MAX_ENTRIES || bytes >= MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        let budget = MAX_OUTPUT_BYTES - bytes;
        if entry.text.len() > budget {
            entry.text = diary::truncate_entry_text(&entry.text, budget);
            truncated = true;
        }
        bytes += entry.text.len();
        kept.push(entry);
    }
    kept.reverse();
    let entries: Vec<serde_json::Value> = kept.into_iter().map(Found::into_json).collect();
    let mut output = serde_json::json!({
        "agent": agent.as_str(),
        "from": from,
        "to": to,
        "total": total,
        "truncated": truncated,
        "entries": entries,
    });
    if let Some(call) = call
        && let Err(error) = attach_foreign(call, agent, (&from, &to), trigger, &mut output)
    {
        return fail(error);
    }
    ToolOutput::json(output)
}

/// Parst `YYYY-MM-DD` streng (Ziffernform plus gültiges Kalenderdatum).
fn parse_day(raw: &str) -> Option<jiff::civil::Date> {
    if !diary::is_day_key(raw) {
        return None;
    }
    raw.parse::<jiff::civil::Date>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_extension_api::contributors::ToolProvider;

    fn temporary_store(label: &str) -> TestResult<Arc<KnowledgeStore>> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("system clock is after epoch"))?
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harw-registry-diary-{label}-{}-{nonce}",
            std::process::id()
        ));
        Ok(Arc::new(KnowledgeStore::new(&root)))
    }

    fn noon() -> TestResult<jiff::Timestamp> {
        // 2025-09-24T12:00:00Z
        jiff::Timestamp::from_second(1_758_715_200).map_err(ctx("valid timestamp"))
    }

    fn days_before(now: jiff::Timestamp, days: i64) -> TestResult<jiff::Timestamp> {
        now.checked_sub(jiff::SignedDuration::from_secs(days * 86_400))
            .map_err(ctx("timestamp in range"))
    }

    fn json(output: ToolOutput) -> TestResult<serde_json::Value> {
        match output {
            ToolOutput::Json { content } => Ok(content),
            other => Err(TestError::Unexpected(format!("expected json: {other:?}"))),
        }
    }

    fn texts(content: &serde_json::Value) -> Vec<String> {
        content["entries"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry["text"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn provider_lists_exactly_one_read_only_tool() {
        let provider = DiaryToolProvider::new(
            Arc::new(KnowledgeStore::new(std::path::Path::new("/x"))),
            AgentId::new("explorer"),
        );
        let names: Vec<String> = provider
            .tools()
            .iter()
            .map(|spec| {
                let ToolSpec::Function(function) = spec;
                function.name.as_str().to_owned()
            })
            .collect();
        assert_eq!(names, vec![DIARY_READ.to_owned()]);
        assert!(provider.executor(&ToolName::new(DIARY_READ)).is_some());
        assert!(provider.executor(&ToolName::new("diary.note")).is_none());
        assert_eq!(
            DiaryToolProvider::TOOL_PERMISSIONS,
            &[Some(Permission::ReadWorkspace)]
        );
    }

    #[test]
    fn defaults_to_today_and_filters_by_trigger() -> TestResult {
        let store = temporary_store("today")?;
        let me = AgentId::new("explorer");
        let now = noon()?;
        diary::record(&store, &me, DiaryTrigger::Compaction, "verdichtet", now)
            .map_err(ctx("compaction entry"))?;
        diary::record(&store, &me, DiaryTrigger::EndOfSession, "Ende", now)
            .map_err(ctx("end entry"))?;
        diary::record(
            &store,
            &me,
            DiaryTrigger::Manual,
            "gestern",
            days_before(now, 1)?,
        )
        .map_err(ctx("yesterday entry"))?;

        let content = json(execute_read(&store, &me, serde_json::Value::Null, now))?;
        assert_eq!(texts(&content), vec!["verdichtet", "Ende"]);
        assert_eq!(content["from"], "2025-09-24");

        let filtered = json(execute_read(
            &store,
            &me,
            serde_json::json!({ "trigger": "compaction", "from": null, "to": null }),
            now,
        ))?;
        assert_eq!(texts(&filtered), vec!["verdichtet"]);

        let range = json(execute_read(
            &store,
            &me,
            serde_json::json!({ "from": "2025-09-23", "to": "2025-09-24" }),
            now,
        ))?;
        assert_eq!(texts(&range), vec!["gestern", "verdichtet", "Ende"]);
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn foreign_agent_entries_are_invisible() -> TestResult {
        let store = temporary_store("foreign")?;
        let now = noon()?;
        let me = AgentId::new("explorer");
        diary::record(
            &store,
            &AgentId::new("writer"),
            DiaryTrigger::Manual,
            "fremd",
            now,
        )
        .map_err(ctx("foreign entry"))?;
        diary::record(&store, &me, DiaryTrigger::Manual, "eigen", now).map_err(ctx("own entry"))?;

        let content = json(execute_read(&store, &me, serde_json::json!({}), now))?;
        assert_eq!(texts(&content), vec!["eigen"]);

        // Kein Argument wählt einen anderen Agenten.
        let smuggled = execute_read(&store, &me, serde_json::json!({ "agent": "writer" }), now);
        assert!(matches!(smuggled, ToolOutput::Error { .. }));

        // Das Operator-Tagebuch ist nie bindbar.
        diary::record(
            &store,
            &AgentId::new("operator"),
            DiaryTrigger::Manual,
            "op",
            now,
        )
        .map_err(ctx("operator entry"))?;
        let operator = execute_read(
            &store,
            &AgentId::new("operator"),
            serde_json::json!({}),
            now,
        );
        assert!(matches!(operator, ToolOutput::Error { .. }));
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn output_is_capped_and_keeps_the_newest_entries() -> TestResult {
        let store = temporary_store("cap")?;
        let me = AgentId::new("explorer");
        let now = noon()?;
        for index in 0..(MAX_ENTRIES + 5) {
            let at = now
                .checked_add(jiff::SignedDuration::from_secs(
                    i64::try_from(index).unwrap_or(0),
                ))
                .map_err(ctx("timestamp in range"))?;
            diary::record(&store, &me, DiaryTrigger::Manual, &format!("e{index}"), at)
                .map_err(ctx("entry"))?;
        }
        let content = json(execute_read(&store, &me, serde_json::json!({}), now))?;
        let found = texts(&content);
        assert_eq!(found.len(), MAX_ENTRIES);
        assert_eq!(content["truncated"], true);
        assert_eq!(content["total"], MAX_ENTRIES + 5);
        assert_eq!(found.last().map(String::as_str), Some("e54"));
        assert_eq!(found.first().map(String::as_str), Some("e5"));
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn invalid_ranges_and_triggers_are_errors() -> TestResult {
        let store = temporary_store("invalid")?;
        let me = AgentId::new("explorer");
        let now = noon()?;
        for arguments in [
            serde_json::json!({ "from": "gestern" }),
            serde_json::json!({ "from": "2025-02-30" }),
            serde_json::json!({ "from": "2025-09-25", "to": "2025-09-24" }),
            serde_json::json!({ "from": "2025-01-01", "to": "2025-09-24" }),
            serde_json::json!({ "trigger": "unknown" }),
        ] {
            let output = execute_read(&store, &me, arguments.clone(), now);
            assert!(
                matches!(output, ToolOutput::Error { .. }),
                "{arguments} → {output:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn native_diary_activity_is_bound_to_own_agent_and_current_project() -> TestResult {
        use crate::memory_tools::fixture::{Reads, World};
        use harw_knowledge::OriginProjectId;
        let world = World::new()?;
        let project = world.isolate("native-diary", Reads { general: true, unknown: true, projects: true }, false)?;
        let own_origin = KnowledgeOrigin::Project(OriginProjectId::parse(project.id.as_str())
            .ok_or(TestError::Missing("own project"))?);
        let other_origin = KnowledgeOrigin::Project(OriginProjectId::parse(&"a".repeat(32))
            .ok_or(TestError::Missing("other project"))?);
        let own = Arc::new(KnowledgeStore::new(&PartLayout::at(world.part_dir(&project)?).knowledge)
            .with_write_origin(own_origin));
        let agent = AgentId::new("explorer");
        let foreign = AgentId::new("foreign");
        let now = noon()?;
        let date = now.strftime("%Y-%m-%d").to_string();
        diary::record(&own, &agent, DiaryTrigger::Compaction, "own synthetic", now).map_err(ctx("own compaction"))?;
        diary::record(&own, &agent, DiaryTrigger::DreamReflection, "own reflection", now).map_err(ctx("own reflection"))?;
        diary::record(&own, &foreign, DiaryTrigger::Manual, "other agent", now).map_err(ctx("foreign agent"))?;
        diary::record(&own.as_ref().clone().with_write_origin(other_origin), &agent, DiaryTrigger::Manual, "other project", now).map_err(ctx("other project"))?;
        diary::record(&own.as_ref().clone().with_write_origin(KnowledgeOrigin::Unknown), &agent, DiaryTrigger::Manual, "unknown origin", now).map_err(ctx("unknown origin"))?;
        diary::record(&world.shared_knowledge(), &agent, DiaryTrigger::Manual, "shared", now).map_err(ctx("shared entry"))?;
        let provider = DiaryToolProvider::new(own.clone(), agent.clone()).with_project_memory(Some(world.memory("native-diary")?));
        let expected = NativeDiaryActivity { end_session: 0, compaction: 1, dream_reflection: 1, manual: 0, truncated: false };
        assert_eq!(provider.native_diary_activity(&date, |bound| bound == &agent), Ok(Some(expected)));
        assert_eq!(provider.native_diary_activity("2025-01-01", |_| true), Ok(None));
        for _ in 0..=MAX_ENTRIES {
            diary::record(&own, &agent, DiaryTrigger::Manual, "new own record", now)
                .map_err(ctx("bounded activity record"))?;
        }
        assert_eq!(
            provider.native_diary_activity(&date, |_| true),
            Ok(Some(NativeDiaryActivity {
                manual: u16::try_from(MAX_ENTRIES).map_err(ctx("bounded count"))?,
                truncated: true,
                ..Default::default()
            }))
        );

        assert_eq!(provider.native_diary_activity(&date, |_| false), Err(NativeDiaryRefusal::Denied));
        let mut checks = 0;
        assert_eq!(provider.native_diary_activity(&date, |_| { checks += 1; checks == 1 }), Err(NativeDiaryRefusal::Denied));
        assert_eq!(provider.native_diary_activity("2025-02-30", |_| true), Err(NativeDiaryRefusal::InvalidDate));
        let unbound = DiaryToolProvider::new(own.clone(), agent.clone());
        assert_eq!(unbound.native_diary_activity(&date, |_| true), Err(NativeDiaryRefusal::Denied));
        let wrong = DiaryToolProvider::new(Arc::new(world.shared_knowledge()), agent.clone()).with_project_memory(Some(world.memory("native-diary")?));
        assert_eq!(wrong.native_diary_activity(&date, |_| true), Err(NativeDiaryRefusal::Denied));
        let operator = DiaryToolProvider::new(own, AgentId::new("operator")).with_project_memory(Some(world.memory("native-diary")?));
        assert_eq!(operator.native_diary_activity(&date, |_| true), Err(NativeDiaryRefusal::Denied));
        Ok(())
    }

    #[test]
    fn an_isolated_project_reads_foreign_entries_only_by_origin() -> TestResult {
        use crate::memory_tools::fixture::{Reads, World, error_of, json_of, values};
        use harw_knowledge::OriginProjectId;
        let world = World::new()?;
        let me = AgentId::new("explorer");
        let now = noon()?;
        const NONE: &[&str] = &[];
        let project =
            OriginProjectId::parse(&"a".repeat(32)).ok_or(TestError::Missing("project id"))?;
        for (text, origin) in [
            ("unbekannt", KnowledgeOrigin::Unknown),
            ("allgemein", KnowledgeOrigin::General),
            ("projekt", KnowledgeOrigin::Project(project)),
        ] {
            let store = world.shared_knowledge().with_write_origin(origin);
            diary::record(&store, &me, DiaryTrigger::Manual, text, now)
                .map_err(ctx("shared entry"))?;
        }
        for (name, general, unknown, projects, expected) in [
            ("none", false, false, false, NONE),
            ("general", true, false, false, &["allgemein"][..]),
            (
                "unknown",
                true,
                true,
                false,
                &["allgemein", "unbekannt"][..],
            ),
            ("projects", false, false, true, &["projekt"][..]),
        ] {
            let reads = Reads {
                general,
                unknown,
                projects,
            };
            let record = world.isolate(name, reads, false)?;
            let own = KnowledgeStore::new(&PartLayout::at(world.part_dir(&record)?).knowledge);
            diary::record(&own, &me, DiaryTrigger::Manual, "eigen", now)
                .map_err(ctx("own entry"))?;
            let memory = world.memory(name)?;
            let read = |store: &KnowledgeStore| {
                read_in_context(
                    memory.call("s", "t"),
                    store,
                    &me,
                    serde_json::Value::Null,
                    now,
                )
            };
            let output = json_of(read(&own))?;
            assert_eq!(texts(&output), ["eigen"]);
            assert_eq!(output["total"], 1);
            assert_eq!(values(&output, "foreign", "text"), expected);
            assert_eq!(output.get("foreign").is_none(), expected.is_empty());
            let wrong = error_of(read(&world.shared_knowledge()))?;
            assert!(wrong.contains("gehört nicht"), "{wrong}");
        }
        Ok(())
    }
}
