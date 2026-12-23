//! What an open note or a topic can be linked to. The browser gets handles of
//! rows that this device already sees and never names a target itself. Every
//! area has its own release. A closed one leaves the open note as it is.

use harw_types::WorkId;
use harwness_sdk::{
    AssistantAutomationAction as Schedules, AssistantAutomationReply,
    AssistantAutomationResult as Scheduled, AssistantEvidenceState as Evidence,
    AssistantMemoryAction as Memory, AssistantMemoryReply, AssistantMemoryResult as Facts,
    AssistantNoteLink, AssistantNoteLinkRef as LinkRef, AssistantNoteTarget as Target,
    AssistantNotebook2Action as Notes, AssistantNotebook2Edit as Edit, AssistantNotebook2Reply,
    AssistantNotebook2Result as Noted, AssistantPlanningAction as Plan, AssistantPlanningReply,
    AssistantPlanningResult as Planned, AssistantRunOutcome as Run,
    AssistantTopicState as TopicState, AssistantTopicsAction as Topics, AssistantTopicsReply,
    AssistantTopicsResult as Listed,
};

use super::{full::State, *};

/// Handles of one open note. A longer visit drops the oldest ones.
const MAX_NAMED: usize = 256;

/// What a handle of this visit stands for. Names and revisions, never a text.
#[derive(Clone)]
pub(super) enum Named {
    Target(Target),
    Link(LinkRef),
    Space(String),
    /// Runs are read under the release that showed the schedule.
    Schedule {
        id: String,
        release: NonZeroU64,
    },
    Topic {
        id: String,
        revision: u64,
    },
}

/// One page of targets. A later page keeps the release of the first one.
/// Notes and topics share the release of the open note.
#[derive(Clone)]
pub(super) enum Source {
    Notes {
        query: String,
        offset: u16,
    },
    Facts {
        query: String,
        offset: u16,
        release: Option<NonZeroU64>,
    },
    Spaces,
    Plan {
        offset: u16,
        release: Option<NonZeroU64>,
    },
    Schedules {
        offset: u16,
        release: Option<NonZeroU64>,
    },
    Runs {
        schedule: String,
        after: Option<WorkId>,
        release: NonZeroU64,
    },
    Topics {
        offset: u16,
    },
}

impl Source {
    fn name(&self) -> &'static str {
        match self {
            Self::Notes { .. } => "notes",
            Self::Facts { .. } => "facts",
            Self::Spaces => "spaces",
            Self::Plan { .. } => "plan",
            Self::Schedules { .. } => "schedules",
            Self::Runs { .. } => "runs",
            Self::Topics { .. } => "topics",
        }
    }
}

/// The browser's form of the four edits that name something else. The same
/// words with a target in place of a handle are refused.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Chosen {
    Link {
        target: String,
        #[serde(default)]
        source: bool,
        #[serde(default)]
        topic: Option<String>,
    },
    Unlink {
        link: String,
        #[serde(default)]
        topic: Option<String>,
    },
    Remember {
        space: String,
        fact: String,
    },
    Task {
        #[serde(default)]
        objective: Option<String>,
    },
}

/// An older host does not know these edits, and only they can be sent again.
pub(super) fn linking(edit: &Edit) -> bool {
    matches!(
        edit,
        Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. }
    )
}

/// The host cannot tell several withdrawn links of one kind apart.
pub(super) fn link_ref(links: &[AssistantNoteLink], link: &AssistantNoteLink) -> Option<LinkRef> {
    if let Some(target) = &link.target {
        return Some(LinkRef::Row {
            link: link.kind,
            target: target.clone(),
        });
    }
    let alike = links
        .iter()
        .filter(|other| other.kind == link.kind && other.target.is_none())
        .count();
    (alike == 1).then_some(LinkRef::Withdrawn {
        link: Some(link.kind),
    })
}

impl State {
    pub(super) fn name(&mut self, named: Named) -> Result<String> {
        let handle = token()?;
        if self.named.len() >= MAX_NAMED {
            self.named.remove(0);
        }
        self.named.push((handle.clone(), named));
        Ok(handle)
    }

    fn named(&self, handle: &str) -> Result<&Named> {
        self.named
            .iter()
            .find(|(known, _)| known == handle)
            .map(|(_, named)| named)
            .ok_or(Failure::Review)
    }
}

impl Notebook {
    /// The exact edit, and for a topic its ID and shown revision.
    pub(super) fn resolve(&self, edit: Value) -> Result<(Option<(String, u64)>, Edit)> {
        if !matches!(
            edit["kind"].as_str(),
            Some("link" | "unlink" | "remember" | "task")
        ) {
            let edit: Edit = serde_json::from_value(edit).map_err(|_| Failure::Invalid)?;
            return if linking(&edit) {
                Err(Failure::Invalid)
            } else {
                Ok((None, edit))
            };
        }
        let chosen: Chosen = serde_json::from_value(edit).map_err(|_| Failure::Invalid)?;
        let state = self.full.as_ref().ok_or(Failure::Review)?;
        let subject = |topic: Option<String>| -> Result<Option<(String, u64)>> {
            topic
                .map(|handle| match state.named(&handle)? {
                    Named::Topic { id, revision } => Ok((id.clone(), *revision)),
                    _ => Err(Failure::Review),
                })
                .transpose()
        };
        // The open note is a target of its own handle.
        let shown = |handle: &str| {
            self.opened
                .as_ref()
                .filter(|row| row.handle == handle)
                .map(|row| Target::Note { id: row.id.clone() })
        };
        Ok(match chosen {
            Chosen::Link {
                target,
                source,
                topic,
            } => {
                let target = match shown(&target) {
                    Some(note) => note,
                    None => match state.named(&target)? {
                        Named::Target(target) => target.clone(),
                        _ => return Err(Failure::Review),
                    },
                };
                let subject = subject(topic)?;
                let topic = subject.is_some();
                (
                    subject,
                    Edit::Link {
                        target,
                        source,
                        topic,
                    },
                )
            }
            Chosen::Unlink { link, topic } => {
                let link = match shown(&link) {
                    Some(target) => LinkRef::Target { target },
                    None => match state.named(&link)? {
                        Named::Target(target) => LinkRef::Target {
                            target: target.clone(),
                        },
                        Named::Link(link) => link.clone(),
                        _ => return Err(Failure::Review),
                    },
                };
                let subject = subject(topic)?;
                // A row belongs to the note that showed it.
                if subject.is_some() && !matches!(link, LinkRef::Target { .. }) {
                    return Err(Failure::Review);
                }
                let topic = subject.is_some();
                (subject, Edit::Unlink { link, topic })
            }
            Chosen::Remember { space, fact } => {
                let Named::Space(space) = state.named(&space)? else {
                    return Err(Failure::Review);
                };
                (
                    None,
                    Edit::Remember {
                        space: space.clone(),
                        fact,
                    },
                )
            }
            Chosen::Task { objective } => (None, Edit::Task { objective }),
        })
    }

    /// First page of the area the browser asked for.
    fn source(
        &self,
        note: &str,
        from: &str,
        query: Option<&str>,
        schedule: Option<&str>,
    ) -> Result<Source> {
        let state = self.full.as_ref().ok_or(Failure::Review)?;
        if !self
            .opened
            .as_ref()
            .is_some_and(|row| row.handle == note && !row.protected)
        {
            return Err(Failure::Review);
        }
        if query.is_some() && !matches!(from, "notes" | "facts")
            || schedule.is_some() != (from == "runs")
        {
            return Err(Failure::Invalid);
        }
        let query = query.unwrap_or_default().to_owned();
        Ok(match from {
            "notes" => Source::Notes { query, offset: 0 },
            "facts" => Source::Facts {
                query,
                offset: 0,
                release: None,
            },
            "spaces" => Source::Spaces,
            "plan" => Source::Plan {
                offset: 0,
                release: None,
            },
            "schedules" => Source::Schedules {
                offset: 0,
                release: None,
            },
            "runs" => {
                let Named::Schedule { id, release } = state.named(schedule.unwrap_or_default())?
                else {
                    return Err(Failure::Review);
                };
                Source::Runs {
                    schedule: id.clone(),
                    after: None,
                    release: *release,
                }
            }
            "topics" => Source::Topics { offset: 0 },
            _ => return Err(Failure::Invalid),
        })
    }

    /// The shown rows with fresh handles. The open note itself is no target.
    fn targets(&mut self, page: Page, from: &str) -> Result<Value> {
        let opened = self.opened.as_ref().ok_or(Failure::Changed)?;
        let id = opened.id.clone();
        let full = self.full.as_mut().ok_or(Failure::Changed)?;
        let mut rows = Vec::with_capacity(page.rows.len());
        for (named, label, detail) in page.rows {
            if matches!(&named, Named::Target(Target::Note { id: other }) if *other == id) {
                continue;
            }
            let mut row = json!({"label":label,"detail":detail});
            if let Named::Topic { id, revision } = &named {
                row["id"] = json!(id);
                row["revision"] = json!(revision.to_string());
            }
            row["handle"] = json!(full.name(named)?);
            rows.push(row);
        }
        full.pages = page
            .next
            .map(|next| token().map(|handle| (handle, next)))
            .transpose()?;
        let more = full.pages.as_ref().map(|(handle, _)| handle);
        Ok(
            json!({"status":"targets","full":true,"id":id,"from":from,"supported":true,
            "rows":rows,"more":more}),
        )
    }
}

/// One answer of an area. Labels and details go to the browser only.
struct Page {
    rows: Vec<(Named, String, Option<String>)>,
    next: Option<Source>,
    grant: NonZeroU64,
    release: NonZeroU64,
    checked_at: jiff::Timestamp,
    expires_at: jiff::Timestamp,
}

macro_rules! page {
    ($reply:expr, $rows:expr, $next:expr) => {
        Page {
            rows: $rows,
            next: $next,
            grant: $reply.grant_revision,
            release: $reply.sharing_revision,
            checked_at: $reply.checked_at,
            expires_at: $reply.expires_at,
        }
    };
}

fn notes(reply: AssistantNotebook2Reply, query: String) -> Result<Page> {
    let Noted::Notes { rows, next_offset } = &reply.result else {
        return Err(Failure::Changed);
    };
    let rows = rows
        .iter()
        .map(|row| {
            let words = row.title.as_deref().unwrap_or(&row.excerpt);
            let archived = if row.archived { " · Archiviert" } else { "" };
            (
                Named::Target(Target::Note { id: row.id.clone() }),
                words.lines().next().unwrap_or_default().to_owned(),
                Some(format!("{}{archived}", row.id)),
            )
        })
        .collect();
    let next = next_offset.map(|offset| Source::Notes { query, offset });
    Ok(page!(reply, rows, next))
}

/// Without any text of a fact.
fn facts(reply: AssistantMemoryReply, query: String) -> Result<Page> {
    let Facts::Records { rows, next_offset } = &reply.result else {
        return Err(Failure::Changed);
    };
    let rows = rows
        .iter()
        .filter(|row| !row.project)
        .map(|row| {
            let target = Target::Memory {
                space: row.space.clone(),
                fact: row.fact.clone(),
            };
            let label = format!("{}/{}", row.space, row.fact);
            (Named::Target(target), label, None)
        })
        .collect();
    let next = next_offset.map(|offset| Source::Facts {
        query,
        offset,
        release: Some(reply.sharing_revision),
    });
    Ok(page!(reply, rows, next))
}

/// Spaces that take a new fact of this device, the selected one first.
fn spaces(reply: AssistantMemoryReply) -> Result<Page> {
    let Facts::Overview { sources, write, .. } = &reply.result else {
        return Err(Failure::Changed);
    };
    let mut names: Vec<_> = sources
        .iter()
        .filter(|row| reply.access.save && row.writable && row.online && !row.project)
        .map(|row| row.space.clone())
        .collect();
    names.sort_by_key(|space| Some(space) != write.as_ref());
    let rows = names
        .into_iter()
        .map(|space| (Named::Space(space.clone()), space, None))
        .collect();
    Ok(page!(reply, rows, None))
}

fn plan(reply: AssistantPlanningReply, offset: u16) -> Result<Page> {
    let Planned::View {
        goal,
        tasks,
        next_offset,
        ..
    } = &reply.result
    else {
        return Err(Failure::Changed);
    };
    // Every page repeats the goal.
    let goal = goal.iter().filter(|_| offset == 0).map(|row| {
        (
            Named::Target(Target::Goal { id: row.id.clone() }),
            row.statement.clone(),
            Some("Ziel".to_owned()),
        )
    });
    let tasks = tasks.iter().map(|row| {
        (
            Named::Target(Target::Task { id: row.id.clone() }),
            row.objective.clone(),
            Some("Aufgabe".to_owned()),
        )
    });
    let rows = goal.chain(tasks).collect();
    let next = next_offset.map(|offset| Source::Plan {
        offset,
        release: Some(reply.sharing_revision),
    });
    Ok(page!(reply, rows, next))
}

fn schedules(reply: AssistantAutomationReply) -> Result<Page> {
    let Scheduled::Schedules { rows, next_offset } = &reply.result else {
        return Err(Failure::Changed);
    };
    let release = reply.sharing_revision;
    let rows = rows
        .iter()
        .filter(|row| row.runs > 0)
        .map(|row| {
            let id = row.id.clone();
            let detail = format!("Ausführungen: {}", row.runs);
            (
                Named::Schedule { id, release },
                row.id.clone(),
                Some(detail),
            )
        })
        .collect();
    let next = next_offset.map(|offset| Source::Schedules {
        offset,
        release: Some(release),
    });
    Ok(page!(reply, rows, next))
}

/// Only a measured result whose source still counts can carry a link.
fn runs(reply: AssistantAutomationReply) -> Result<Page> {
    let Scheduled::Runs {
        schedule,
        rows,
        next,
    } = &reply.result
    else {
        return Err(Failure::Changed);
    };
    let rows = rows
        .iter()
        .filter_map(|row| match &row.outcome {
            Run::Measured {
                url,
                evidence: Evidence::Available,
                ..
            } => {
                let target = Target::Evidence {
                    schedule: schedule.clone(),
                    run: row.work.clone(),
                };
                let label = row.completed_at.to_string();
                Some((Named::Target(target), label, Some(url.clone())))
            }
            _ => None,
        })
        .collect();
    let next = next.clone().map(|after| Source::Runs {
        schedule: schedule.clone(),
        after: Some(after),
        release: reply.sharing_revision,
    });
    Ok(page!(reply, rows, next))
}

fn topics(reply: AssistantTopicsReply) -> Result<Page> {
    let Listed::Topics { rows, next_offset } = &reply.result else {
        return Err(Failure::Changed);
    };
    // The open note was shown as editable under this same release.
    if !reply.writable {
        return Err(Failure::Changed);
    }
    let rows = rows
        .iter()
        .map(|row| {
            let state = match row.state {
                TopicState::Active => "Aktiv",
                TopicState::Paused => "Pausiert",
                TopicState::Closed => "Geschlossen",
            };
            let named = Named::Topic {
                id: row.id.clone(),
                revision: row.revision,
            };
            (named, row.title.clone(), Some(state.to_owned()))
        })
        .collect();
    let next = next_offset.map(|offset| Source::Topics { offset });
    Ok(page!(reply, rows, next))
}

impl Session {
    /// Hands every other operation back. The open note, its observation and
    /// all handles stay, whether or not the area answers.
    pub(super) async fn notebook_targets(
        &mut self,
        book: &mut Notebook,
        operation: Op,
        home: &Path,
    ) -> Result<ControlFlow<Value, Op>> {
        let source = match &operation {
            Op::Targets {
                note,
                from,
                query,
                schedule,
            } => Some(book.source(note, from, query.as_deref(), schedule.as_deref())?),
            Op::More { cursor } => book
                .full
                .as_mut()
                .and_then(|full| full.pages.take_if(|(handle, _)| *handle == *cursor))
                .map(|(_, source)| source),
            _ => None,
        };
        let Some(source) = source else {
            return Ok(ControlFlow::Continue(operation));
        };
        let start = Instant::now();
        let share = book
            .share
            .clone()
            .filter(|share| share.writable && share.until > start)
            .ok_or(Failure::Page)?;
        let id = book
            .opened
            .as_ref()
            .map(|row| row.id.clone())
            .ok_or(Failure::Page)?;
        // Reading on gives up the preceding proposal, like every other step.
        book.full.as_mut().ok_or(Failure::Page)?.retire();
        let Some(grant) = &self.permissions else {
            return Ok(ControlFlow::Break(json!({"status":"unavailable"})));
        };
        let revision = grant.grant_revision;
        let from = source.name();
        let current = || {
            self.source.verify().is_ok()
                && self.binding.current(home)
                && self.expires > Instant::now()
                && self.grant_until.is_some_and(|until| until > Instant::now())
                && share.until > Instant::now()
        };
        let (client, selected) = (&self.client, &self.selection);
        let (release, reply) = match source {
            Source::Notes { query, offset } => {
                let action = Notes::List {
                    query: query.clone(),
                    archived: true,
                    offset,
                };
                let release = Some(share.revision);
                let reply = client
                    .notebook2_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(|reply| notes(reply, query)))
            }
            Source::Facts {
                query,
                offset,
                release,
            } => {
                let action = Memory::Search {
                    query: query.clone(),
                    offset,
                };
                let reply = client
                    .memory_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(|(reply, _)| facts(reply, query)))
            }
            Source::Spaces => {
                let reply = client
                    .memory_if_current(selected, revision, None, Memory::Overview, current)
                    .await;
                (None, reply.map(|(reply, _)| spaces(reply)))
            }
            Source::Plan { offset, release } => {
                let action = Plan::Inspect { offset };
                let reply = client
                    .planning_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(|reply| plan(reply, offset)))
            }
            Source::Schedules { offset, release } => {
                let action = Schedules::Page { offset };
                let reply = client
                    .automation_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(schedules))
            }
            Source::Runs {
                schedule,
                after,
                release,
            } => {
                let action = Schedules::Runs { schedule, after };
                let release = Some(release);
                let reply = client
                    .automation_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(runs))
            }
            Source::Topics { offset } => {
                let action = Topics::Page {
                    offset,
                    closed: false,
                };
                let release = Some(share.revision);
                let reply = client
                    .topics_if_current(selected, revision, release, action, current)
                    .await;
                (release, reply.map(topics))
            }
        };
        let page = match reply {
            Ok(page) => page?,
            Err(error) => {
                let reason = Failure::from(error);
                if !matches!(
                    reason,
                    Failure::Denied | Failure::Unsupported | Failure::Invalid
                ) {
                    return Err(reason);
                }
                // A closed area is no withdrawn device. Whether this device
                // still has its access is asked separately.
                self.refresh_permissions().await?;
                let left = share.until.saturating_duration_since(start).as_millis();
                self.notebook = std::mem::take(book);
                return Ok(ControlFlow::Break(json!({
                    "status":"targets","full":true,"id":id,"from":from,"supported":false,
                    "rows":[],"more":null,"writable":true,"valid_ms":left,
                })));
            }
        };
        if page.grant != revision || release.is_some_and(|held| held != page.release) {
            return Err(Failure::Changed);
        }
        let deadline =
            grant_deadline(start, page.checked_at, page.expires_at).map_err(|_| Failure::Page)?;
        self.grant_until = Some(deadline.min(self.grant_until.ok_or(Failure::Changed)?));
        // This answer does not confirm the open note again.
        let until = deadline
            .min(self.expires)
            .min(start + LEASE)
            .min(share.until);
        if until <= Instant::now() {
            return Err(Failure::Page);
        }
        let mut data = book.targets(page, from)?;
        data["writable"] = json!(true);
        data["valid_ms"] = json!(until.saturating_duration_since(start).as_millis());
        self.notebook = std::mem::take(book);
        Ok(ControlFlow::Break(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), &'static str>;

    fn opened(protected: bool) -> Notebook {
        Notebook {
            opened: Some(Entry {
                id: "trip".into(),
                revision: 3,
                handle: "open".into(),
                protected,
            }),
            full: Some(State::default()),
            ..Notebook::default()
        }
    }

    fn page(rows: Vec<Named>, next: Option<Source>) -> Page {
        Page {
            rows: rows
                .into_iter()
                .map(|named| (named, "label".to_owned(), None))
                .collect(),
            next,
            grant: NonZeroU64::MIN,
            release: NonZeroU64::MIN,
            checked_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_page_gives_out_handles_but_never_the_open_note_itself() -> TestResult {
        let mut book = opened(false);
        let note = |id: &str| Named::Target(Target::Note { id: id.into() });
        let next = Source::Notes {
            query: String::new(),
            offset: 20,
        };
        let data = book
            .targets(page(vec![note("trip"), note("hotel")], Some(next)), "notes")
            .map_err(|_| "page")?;
        assert_eq!(data["rows"].as_array().map(Vec::len), Some(1));
        let handle = data["rows"][0]["handle"].as_str().ok_or("handle")?;
        let (topic, edit) = book
            .resolve(json!({"kind":"link","target":handle}))
            .map_err(|_| "resolve")?;
        assert!(topic.is_none() && linking(&edit));
        assert!(data["more"].is_string() && book.full.is_some_and(|full| full.pages.is_some()));
        Ok(())
    }

    #[test]
    fn a_topic_shows_the_revision_that_its_change_expects() -> TestResult {
        let mut book = opened(false);
        let topic = Named::Topic {
            id: "coast".into(),
            revision: u64::MAX - 4,
        };
        let data = book
            .targets(page(vec![topic], None), "topics")
            .map_err(|_| "page")?;
        assert_eq!(data["rows"][0]["id"], "coast");
        assert_eq!(
            data["rows"][0]["revision"],
            json!((u64::MAX - 4).to_string())
        );
        assert!(data["more"].is_null());
        Ok(())
    }

    #[test]
    fn an_area_opens_only_for_the_editable_note_and_runs_need_a_shown_schedule() -> TestResult {
        let mut book = opened(false);
        assert!(book.source("open", "notes", Some("sea"), None).is_ok());
        assert!(book.source("open", "spaces", None, None).is_ok());
        assert!(book.source("other", "notes", None, None).is_err());
        assert!(book.source("open", "files", None, None).is_err());
        assert!(book.source("open", "plan", Some("sea"), None).is_err());
        assert!(book.source("open", "runs", None, None).is_err());
        assert!(book.source("open", "runs", None, Some("watch")).is_err());
        let release = NonZeroU64::MIN.saturating_add(4);
        let handle = book
            .full
            .as_mut()
            .ok_or("full")?
            .name(Named::Schedule {
                id: "watch".into(),
                release,
            })
            .map_err(|_| "handle")?;
        assert!(matches!(
            book.source("open", "runs", None, Some(&handle)),
            Ok(Source::Runs { schedule, after: None, release: held })
                if schedule == "watch" && held == release
        ));
        let locked = opened(true);
        assert!(locked.source("open", "notes", None, None).is_err());
        Ok(())
    }

    #[test]
    fn a_long_visit_forgets_only_the_oldest_handles() -> TestResult {
        let mut state = State::default();
        let name = |state: &mut State| {
            state
                .name(Named::Space("private".into()))
                .map_err(|_| "handle")
        };
        let first = name(&mut state)?;
        let second = name(&mut state)?;
        for _ in 2..=MAX_NAMED {
            name(&mut state)?;
        }
        assert_eq!(state.named.len(), MAX_NAMED);
        assert!(state.named(&first).is_err() && state.named(&second).is_ok());
        Ok(())
    }
}
