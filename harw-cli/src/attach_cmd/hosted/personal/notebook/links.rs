//! Choosing the other end of a link. Every page shows only what this device
//! already sees through the share of that area, so no name is ever typed or
//! guessed. The areas have sharing revisions of their own. The review of the
//! note or topic travels along unchanged and ends the whole choice.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::{
    Command, FullNote, LinkPage, LinkSubject, NoteEditor, NotebookCommand,
    slots::topics::state as topic_state,
};
use harwness_sdk::{
    AssistantAutomationAction, AssistantAutomationReply, AssistantAutomationRequest,
    AssistantAutomationResult as Automated, AssistantEvidenceState as Evidence,
    AssistantMemoryAction, AssistantMemoryReply, AssistantMemoryRequest,
    AssistantMemoryResult as Facts, AssistantMemorySource, AssistantNoteLinkRef as LinkRef,
    AssistantNoteTarget as Target, AssistantNotebook2Action, AssistantNotebook2Change as Change,
    AssistantNotebook2Edit as Edit, AssistantNotebook2Result as Outcome, AssistantPlanningAction,
    AssistantPlanningReply, AssistantPlanningRequest, AssistantPlanningResult as Planned,
    AssistantRunOutcome as Checked, AssistantRunRow, AssistantTopicsAction, AssistantTopicsReply,
    AssistantTopicsRequest, AssistantTopicsResult as Topics, RemoteCallErrorKind, SdkError,
};
use serde_json::json;
use zeroize::Zeroizing;

use super::{
    CHANGED, Capability, Chat, Report, UNAVAILABLE,
    display::option,
    full::{absent, preview, seal},
    review::{Review, Scope},
};

/// This device has no share of the area, or it ended since the first page. A
/// lost connection is never read as a missing share.
fn closed(error: &SdkError) -> bool {
    absent(error)
        || matches!(
            error,
            SdkError::RemoteCall(
                RemoteCallErrorKind::AuthorityDenied | RemoteCallErrorKind::AuthorityRevoked
            )
        )
}

fn subject_scope(subject: &LinkSubject) -> Scope<'_> {
    if subject.topic {
        Scope::TopicLinks(&subject.id, subject.expected)
    } else {
        Scope::FullNote(&subject.id, subject.expected)
    }
}

/// Only a measured result whose source still counts can carry a link.
fn evidence(row: &AssistantRunRow) -> Option<&str> {
    match &row.outcome {
        Checked::Measured {
            url,
            evidence: Evidence::Available,
            ..
        } => Some(url),
        _ => None,
    }
}

/// Spaces that take a new fact of this device, the selected one first.
fn fact_spaces(sources: &[AssistantMemorySource], write: Option<&str>) -> Vec<String> {
    let mut spaces: Vec<String> = sources
        .iter()
        .filter(|row| row.writable && row.online && !row.project)
        .map(|row| row.space.clone())
        .collect();
    spaces.sort_by_key(|space| Some(space.as_str()) != write);
    spaces
}

/// One choice for a note or topic with its unchanged review.
struct Pick<'a> {
    subject: &'a LinkSubject,
    remove: bool,
    review: &'a str,
}

impl Pick<'_> {
    fn preview(&self, edit: Edit, about: &str) -> Command {
        let change = Change {
            id: self.subject.id.clone(),
            expected: self.subject.expected,
            edit,
            schedules: None,
        };
        preview(change, Some(about.to_owned()), self.review.to_owned())
    }

    fn open(&self, page: LinkPage) -> Command {
        Command::Notebook(NotebookCommand::Full(FullNote::Targets {
            subject: self.subject.clone(),
            remove: self.remove,
            page,
            review: self.review.to_owned(),
        }))
    }

    fn menu(&self) -> Command {
        links_menu(self.subject.clone(), self.remove, self.review.to_owned())
    }
}

fn links_menu(subject: LinkSubject, remove: bool, review: String) -> Command {
    Command::Notebook(NotebookCommand::Full(FullNote::Links {
        subject,
        remove,
        review,
    }))
}

/// What one page offers.
#[derive(Default)]
struct Choices {
    rows: Vec<(String, Target)>,
    /// Schedules whose results are on their own page.
    runs: Vec<(String, LinkPage)>,
    next: Option<LinkPage>,
}

/// None if this device has no share of the area. The caller already bound
/// `valid_until` to the review in use.
macro_rules! area {
    ($name:ident, $call:ident, $request:ident, $action:ty, $answer:ty, $seen:pat => $reply:ident) => {
        async fn $name(
            &mut self,
            release: Option<NonZeroU64>,
            action: $action,
        ) -> Result<Option<($answer, Review)>, String> {
            let selected = self.require(Capability::ReadConversation)?;
            let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
            let request = $request {
                instance: selected.instance.clone(),
                definition: selected.definition.clone(),
                config_revision: selected.config_revision,
                grant_revision: grant,
                sharing_revision: release,
                action,
            };
            request.validate().map_err(|_| CHANGED)?;
            let deadline = self.valid_until.ok_or(CHANGED)?;
            self.verify().await?;
            self.require_grant(grant)?;
            let start = Instant::now();
            if start >= deadline {
                return Err(CHANGED.into());
            }
            let call = self.client.$call(
                &self.selection,
                grant,
                release,
                request.action.clone(),
                || self.store.check().is_ok() && Instant::now() < deadline,
            );
            let $seen = match tokio::time::timeout_at(deadline.into(), call)
                .await
                .map_err(|_| UNAVAILABLE)?
            {
                Ok(answer) => answer,
                Err(error) if closed(&error) => return Ok(None),
                Err(_) => return Err(UNAVAILABLE.into()),
            };
            self.verify().await?;
            self.require_grant(grant)?;
            if Instant::now() >= deadline {
                return Err(CHANGED.into());
            }
            $reply.validate_for(&request).map_err(|_| UNAVAILABLE)?;
            let review = Review::at(
                $reply.sharing_revision,
                $reply.checked_at,
                $reply.expires_at,
            )?;
            self.valid_until = Some(deadline.min(review.deadline(start)?));
            Ok(Some(($reply, review)))
        }
    };
}

impl Chat {
    area!(
        links_memory,
        memory_if_current,
        AssistantMemoryRequest,
        AssistantMemoryAction,
        AssistantMemoryReply,
        (reply, _) => reply
    );
    area!(
        links_planning,
        planning_if_current,
        AssistantPlanningRequest,
        AssistantPlanningAction,
        AssistantPlanningReply,
        reply => reply
    );
    area!(
        links_automation,
        automation_if_current,
        AssistantAutomationRequest,
        AssistantAutomationAction,
        AssistantAutomationReply,
        reply => reply
    );
    area!(
        links_topics,
        topics_if_current,
        AssistantTopicsRequest,
        AssistantTopicsAction,
        AssistantTopicsReply,
        reply => reply
    );

    pub(super) async fn links(
        &mut self,
        command: FullNote,
        context: &str,
    ) -> Result<Report, String> {
        match command {
            FullNote::Links {
                subject,
                remove,
                review,
            } => {
                self.full_verify(context, &review, subject_scope(&subject))?;
                self.link_menu(&Pick {
                    subject: &subject,
                    remove,
                    review: &review,
                })
            }
            FullNote::Targets {
                subject,
                remove,
                page,
                review,
            } => {
                let sharing = self.full_verify(context, &review, subject_scope(&subject))?;
                let pick = Pick {
                    subject: &subject,
                    remove,
                    review: &review,
                };
                self.link_targets(&pick, page, sharing).await
            }
            FullNote::Spaces { subject, review } => {
                self.full_verify(context, &review, subject_scope(&subject))?;
                self.link_spaces(subject, review).await
            }
            FullNote::Topics {
                note,
                offset,
                review,
            } => {
                let sharing = self.full_verify(context, &review, Scope::FullRead)?;
                self.link_topics(note, offset, review, sharing, context)
                    .await
            }
            _ => Err(CHANGED.into()),
        }
    }

    /// Names the note or topic and the direction of the choice.
    fn link_report(&self, pick: &Pick<'_>) -> Result<Report, String> {
        let LinkSubject {
            id,
            expected,
            topic,
        } = pick.subject;
        let mut report = self.report(
            self.label("personal.link_choose", "Choose what is linked"),
            json!({
                "full":true,"id":id,"revision":expected,"topic":topic,"remove":pick.remove,
            }),
        )?;
        let kind = if *topic {
            self.label("personal.notes_link_topic", "Research topic")
        } else {
            self.label("personal.notes_link_note", "Note")
        };
        report.view.rows.push(format!(
            "{kind} · {id} · v{expected} · {}",
            self.link_label(pick.remove)
        ));
        Ok(report)
    }

    fn link_back(&self, report: &mut Report, pick: &Pick<'_>) {
        report.view.options.push(option(
            self.label("personal.link_choose", "Choose what is linked"),
            pick.menu(),
        ));
        if !pick.subject.topic {
            report
                .view
                .options
                .push(self.reopen_note(pick.subject.id.clone()));
        }
    }

    /// `later` means that the share was there for the first page.
    fn link_closed(&self, later: bool) -> String {
        let text = if later {
            self.label(
                "personal.review_changed",
                "Revision changed. Reopen the current view.",
            )
        } else {
            self.label(
                "personal.link_source_closed",
                "This area is not shared with this device.",
            )
        };
        text.to_owned()
    }

    fn link_empty(&self) -> String {
        self.label("personal.notes_empty", "No matching items")
            .to_owned()
    }

    fn link_menu(&self, pick: &Pick<'_>) -> Result<Report, String> {
        let mut report = self.link_report(pick)?;
        let search = |facts| {
            Command::EditNote(NoteEditor::LinkSearch {
                subject: pick.subject.clone(),
                remove: pick.remove,
                facts,
                review: pick.review.to_owned(),
            })
        };
        report.view.options.extend([
            option(
                self.label("personal.notebook", "Notebook"),
                pick.open(LinkPage::Notes {
                    query: Zeroizing::default(),
                    offset: 0,
                }),
            ),
            option(
                self.label("personal.notes_find", "Search notes"),
                search(false),
            ),
            option(
                self.label("personal.notes_link_memory", "Memory fact"),
                pick.open(LinkPage::Facts {
                    query: Zeroizing::default(),
                    offset: 0,
                    release: None,
                }),
            ),
            option(
                self.label("personal.fact_search", "Search memories"),
                search(true),
            ),
            option(
                self.label("personal.planning", "Goals and plans"),
                pick.open(LinkPage::Plan {
                    offset: 0,
                    release: None,
                }),
            ),
            option(
                self.runs_title(),
                pick.open(LinkPage::Schedules {
                    offset: 0,
                    release: None,
                }),
            ),
        ]);
        if !pick.subject.topic {
            report
                .view
                .options
                .push(self.reopen_note(pick.subject.id.clone()));
        }
        Ok(report)
    }

    /// None if the area is not shared with this device.
    async fn link_choices(
        &mut self,
        pick: &Pick<'_>,
        page: LinkPage,
        sharing: NonZeroU64,
    ) -> Result<Option<Choices>, String> {
        let mut found = Choices::default();
        match page {
            LinkPage::Notes { query, offset } => {
                // A link to an archived note can still be removed.
                let list = AssistantNotebook2Action::List {
                    query: query.as_str().to_owned(),
                    archived: pick.remove,
                    offset,
                };
                let visit = self
                    .full_visit(Some(sharing), list)
                    .await?
                    .ok_or(UNAVAILABLE)?;
                let Outcome::Notes { rows, next_offset } = visit.reply.result else {
                    return Err(CHANGED.into());
                };
                for row in rows {
                    if !pick.subject.topic && row.id == pick.subject.id {
                        continue;
                    }
                    let words = row.title.as_deref().unwrap_or(&row.excerpt);
                    let about = format!("{} · {}", words.lines().next().unwrap_or(""), row.id);
                    found.rows.push((about, Target::Note { id: row.id }));
                }
                found.next = next_offset.map(|offset| LinkPage::Notes { query, offset });
            }
            LinkPage::Facts {
                query,
                offset,
                release,
            } => {
                let search = AssistantMemoryAction::Search {
                    query: query.as_str().to_owned(),
                    offset,
                };
                let Some((reply, _)) = self.links_memory(release, search).await? else {
                    return Ok(None);
                };
                let release = Some(reply.sharing_revision);
                let Facts::Records { rows, next_offset } = reply.result else {
                    return Err(CHANGED.into());
                };
                // A project projection is no fact of this notebook's owner.
                for row in rows.into_iter().filter(|row| !row.project) {
                    found.rows.push((
                        format!("{}/{}", row.space, row.fact),
                        Target::Memory {
                            space: row.space.clone(),
                            fact: row.fact.clone(),
                        },
                    ));
                }
                found.next = next_offset.map(|offset| LinkPage::Facts {
                    query,
                    offset,
                    release,
                });
            }
            LinkPage::Plan { offset, release } => {
                let inspect = AssistantPlanningAction::Inspect { offset };
                let Some((reply, _)) = self.links_planning(release, inspect).await? else {
                    return Ok(None);
                };
                let release = Some(reply.sharing_revision);
                let Planned::View {
                    goal,
                    tasks,
                    next_offset,
                    ..
                } = reply.result
                else {
                    return Err(CHANGED.into());
                };
                // Every page repeats the goal.
                if let Some(goal) = goal.filter(|_| offset == 0) {
                    found
                        .rows
                        .push((goal.statement, Target::Goal { id: goal.id }));
                }
                found.rows.extend(
                    tasks
                        .into_iter()
                        .map(|task| (task.objective, Target::Task { id: task.id })),
                );
                found.next = next_offset.map(|offset| LinkPage::Plan { offset, release });
            }
            LinkPage::Schedules { offset, release } => {
                let list = AssistantAutomationAction::Page { offset };
                let Some((reply, _)) = self.links_automation(release, list).await? else {
                    return Ok(None);
                };
                let release = reply.sharing_revision;
                let Automated::Schedules { rows, next_offset } = reply.result else {
                    return Err(CHANGED.into());
                };
                for row in rows.into_iter().filter(|row| row.runs > 0) {
                    let page = LinkPage::Runs {
                        schedule: row.id.clone(),
                        after: None,
                        release,
                    };
                    found.runs.push((row.id, page));
                }
                found.next = next_offset.map(|offset| LinkPage::Schedules {
                    offset,
                    release: Some(release),
                });
            }
            LinkPage::Runs {
                schedule,
                after,
                release,
            } => {
                let list = AssistantAutomationAction::Runs { schedule, after };
                let Some((reply, _)) = self.links_automation(Some(release), list).await? else {
                    return Ok(None);
                };
                let Automated::Runs {
                    schedule,
                    rows,
                    next,
                } = reply.result
                else {
                    return Err(CHANGED.into());
                };
                for row in &rows {
                    let Some(url) = evidence(row) else {
                        continue;
                    };
                    found.rows.push((
                        format!("{} · {url}", row.completed_at),
                        Target::Evidence {
                            schedule: schedule.clone(),
                            run: row.work.clone(),
                        },
                    ));
                }
                found.next = next.map(|after| LinkPage::Runs {
                    schedule,
                    after: Some(after),
                    release,
                });
            }
        }
        Ok(Some(found))
    }

    async fn link_targets(
        &mut self,
        pick: &Pick<'_>,
        page: LinkPage,
        sharing: NonZeroU64,
    ) -> Result<Report, String> {
        let later = match &page {
            LinkPage::Notes { .. } => false,
            LinkPage::Facts { release, .. }
            | LinkPage::Plan { release, .. }
            | LinkPage::Schedules { release, .. } => release.is_some(),
            LinkPage::Runs { .. } => true,
        };
        let found = self.link_choices(pick, page, sharing).await?;
        let mut report = self.link_report(pick)?;
        let Some(found) = found else {
            report.view.rows.push(self.link_closed(later));
            self.link_back(&mut report, pick);
            return Ok(report);
        };
        if found.rows.is_empty() && found.runs.is_empty() {
            report.view.rows.push(self.link_empty());
        }
        for (about, target) in found.rows {
            self.link_offer(&mut report, pick, &about, target);
        }
        for (schedule, page) in found.runs {
            report.view.options.push(option(
                &format!("{} · {schedule}", self.runs_title()),
                pick.open(page),
            ));
        }
        if let Some(page) = found.next {
            report.view.options.push(option(
                self.label("personal.notes_next", "Next page"),
                pick.open(page),
            ));
        }
        self.link_back(&mut report, pick);
        Ok(report)
    }

    fn link_offer(&self, report: &mut Report, pick: &Pick<'_>, about: &str, target: Target) {
        let topic = pick.subject.topic;
        let options = &mut report.view.options;
        if pick.remove {
            let edit = Edit::Unlink {
                link: LinkRef::Target { target },
                topic,
            };
            options.push(option(about, pick.preview(edit, about)));
            return;
        }
        let link = |target, source| Edit::Link {
            target,
            source,
            topic,
        };
        options.push(option(
            about,
            pick.preview(link(target.clone(), false), about),
        ));
        // A goal or a task is no source of a text, and a topic has none.
        if !topic && !matches!(target, Target::Goal { .. } | Target::Task { .. }) {
            options.push(option(
                &format!(
                    "{} · {about}",
                    self.label("personal.link_as_source", "Use as a source")
                ),
                pick.preview(link(target, true), about),
            ));
        }
    }

    async fn link_spaces(
        &mut self,
        subject: LinkSubject,
        review: String,
    ) -> Result<Report, String> {
        let found = self
            .links_memory(None, AssistantMemoryAction::Overview)
            .await?;
        let mut report = self.report(
            self.label("personal.link_remember", "Save as fact"),
            json!({"full":true,"id":subject.id,"revision":subject.expected}),
        )?;
        report
            .view
            .rows
            .push(format!("{} · v{}", subject.id, subject.expected));
        report.view.rows.push(
            self.label(
                "personal.link_remember_needs",
                "Needs the memory share of this device with saving for this space.",
            )
            .to_owned(),
        );
        match found {
            Some((reply, _)) => {
                let Facts::Overview { sources, write, .. } = &reply.result else {
                    return Err(CHANGED.into());
                };
                let spaces = if reply.access.save {
                    fact_spaces(sources, write.as_deref())
                } else {
                    Vec::new()
                };
                if spaces.is_empty() {
                    report.view.rows.push(
                        self.label(
                            "personal.link_no_space",
                            "This device cannot save facts in any space at the moment.",
                        )
                        .to_owned(),
                    );
                }
                for space in spaces {
                    let label = space.clone();
                    report.view.options.push(option(
                        &label,
                        Command::EditNote(NoteEditor::FactName {
                            subject: subject.clone(),
                            space,
                            review: review.clone(),
                        }),
                    ));
                }
            }
            None => report.view.rows.push(self.link_closed(false)),
        }
        report.view.options.push(self.reopen_note(subject.id));
        Ok(report)
    }

    /// Notes and topics share one sharing revision. The review is only for
    /// reading, every topic gets its own value for a change.
    async fn link_topics(
        &mut self,
        note: Option<String>,
        offset: u16,
        review: String,
        sharing: NonZeroU64,
        context: &str,
    ) -> Result<Report, String> {
        let page = AssistantTopicsAction::Page {
            offset,
            closed: false,
        };
        let found = self.links_topics(Some(sharing), page).await?;
        let mut report = self.report(
            self.label("personal.link_topics", "Links of research topics"),
            json!({"full":true,"topics":[]}),
        )?;
        if let Some(note) = &note {
            report.view.rows.push(format!(
                "{} · {note}",
                self.label("personal.notes_link_note", "Note")
            ));
        }
        report.view.rows.push(
            self.label(
                "personal.link_topic_hint",
                "The links of a topic are not listed here. The references of a note show which topics point to it.",
            )
            .to_owned(),
        );
        match found {
            Some((reply, fresh)) => {
                let Topics::Topics { rows, next_offset } = &reply.result else {
                    return Err(CHANGED.into());
                };
                if rows.is_empty() {
                    report.view.rows.push(self.link_empty());
                }
                if !reply.writable {
                    report
                        .view
                        .rows
                        .push(self.label("personal.notes_read", "Read only").to_owned());
                }
                let mut listed = Vec::new();
                for row in rows {
                    report.view.rows.push(format!(
                        "{} · v{} · {} · {}",
                        row.id,
                        row.revision,
                        topic_state(self.language, row.state),
                        row.title
                    ));
                    let mut entry = json!({
                        "id":row.id,"revision":row.revision,"title":row.title,"state":row.state,
                    });
                    if reply.writable {
                        let token = seal(fresh, context, Scope::TopicLinks(&row.id, row.revision))?;
                        entry["review"] = json!(token);
                        report.cli_notes.push(format!(
                            "link|unlink --topic --id {} --revision {} --review {token}",
                            row.id, row.revision
                        ));
                        let subject = LinkSubject {
                            id: row.id.clone(),
                            expected: row.revision,
                            topic: true,
                        };
                        self.topic_offers(&mut report, &subject, &row.title, note.as_ref(), &token);
                    }
                    listed.push(entry);
                }
                report.json["data"]["topics"] = json!(listed);
                if let Some(offset) = next_offset {
                    report
                        .cli_notes
                        .push(format!("link-topics --offset {offset} --review {review}"));
                    report.view.options.push(option(
                        self.label("personal.notes_next", "Next page"),
                        Command::Notebook(NotebookCommand::Full(FullNote::Topics {
                            note: note.clone(),
                            offset: *offset,
                            review,
                        })),
                    ));
                }
            }
            None => report.view.rows.push(self.link_closed(offset > 0)),
        }
        report.view.options.push(match note {
            Some(id) => self.reopen_note(id),
            None => option(
                self.label("personal.notebook", "Notebook"),
                Command::Notebook(NotebookCommand::first_page()),
            ),
        });
        Ok(report)
    }

    fn topic_offers(
        &self,
        report: &mut Report,
        subject: &LinkSubject,
        title: &str,
        note: Option<&String>,
        review: &str,
    ) {
        let options = &mut report.view.options;
        if let Some(id) = note {
            let target = Target::Note { id: id.clone() };
            for remove in [false, true] {
                let pick = Pick {
                    subject,
                    remove,
                    review,
                };
                let edit = if remove {
                    Edit::Unlink {
                        link: LinkRef::Target {
                            target: target.clone(),
                        },
                        topic: true,
                    }
                } else {
                    Edit::Link {
                        target: target.clone(),
                        source: false,
                        topic: true,
                    }
                };
                options.push(option(
                    &format!("{} · {id} · {title}", self.link_label(remove)),
                    pick.preview(edit, id),
                ));
            }
        }
        for remove in [false, true] {
            options.push(option(
                &format!("{}: … · {title}", self.link_label(remove)),
                links_menu(subject.clone(), remove, review.to_owned()),
            ));
        }
        let withdrawn = self.withdrawn_text(None);
        let pick = Pick {
            subject,
            remove: true,
            review,
        };
        let edit = Edit::Unlink {
            link: LinkRef::Withdrawn { link: None },
            topic: true,
        };
        options.push(option(
            &format!("{} · {withdrawn} · {title}", self.link_label(true)),
            pick.preview(edit, &withdrawn),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::{ContentDigest, WorkId};
    use harwness_sdk::AssistantRunChange;
    use jiff::Timestamp;

    fn source(space: &str) -> AssistantMemorySource {
        AssistantMemorySource {
            space: space.into(),
            shared: false,
            project: false,
            online: true,
            writable: true,
        }
    }

    #[test]
    fn only_a_writable_space_takes_a_fact_and_the_selected_one_comes_first() {
        let mut offline = source("offline");
        offline.online = false;
        let mut read = source("read");
        read.writable = false;
        let mut project = source("project");
        project.project = true;
        let sources = [source("a"), offline, read, project, source("b")];
        assert_eq!(fact_spaces(&sources, Some("b")), ["b", "a"]);
        assert_eq!(fact_spaces(&sources, Some("read")), ["a", "b"]);
        assert_eq!(fact_spaces(&sources, None), ["a", "b"]);
    }

    #[test]
    fn only_a_result_whose_source_still_counts_is_offered() -> Result<(), Box<dyn std::error::Error>>
    {
        let row = |state| -> Result<AssistantRunRow, Box<dyn std::error::Error>> {
            Ok(AssistantRunRow {
                work: WorkId::try_from_str("work:1")?,
                due_at: Timestamp::UNIX_EPOCH,
                completed_at: Timestamp::UNIX_EPOCH,
                outcome: Checked::Measured {
                    url: "https://example.org/news".into(),
                    observed_at: Timestamp::UNIX_EPOCH,
                    change: AssistantRunChange::Baseline,
                    compared_with: None,
                    digest: ContentDigest::of(b"page"),
                    evidence: state,
                    excerpt: None,
                },
                report: None,
                saved_note: None,
            })
        };
        assert_eq!(
            evidence(&row(Evidence::Available)?),
            Some("https://example.org/news")
        );
        assert!(evidence(&row(Evidence::Withdrawn)?).is_none());
        assert!(evidence(&row(Evidence::Expired)?).is_none());
        Ok(())
    }

    #[test]
    fn a_missing_share_is_not_a_lost_connection() {
        for (kind, missing) in [
            (RemoteCallErrorKind::AuthorityDenied, true),
            (RemoteCallErrorKind::AuthorityRevoked, true),
            (RemoteCallErrorKind::Transport, false),
            (RemoteCallErrorKind::Protocol, false),
            (RemoteCallErrorKind::Busy, false),
        ] {
            assert_eq!(closed(&SdkError::RemoteCall(kind)), missing);
        }
    }

    #[test]
    fn a_topic_and_a_note_with_one_name_need_their_own_review() -> Result<(), String> {
        let subject = |topic| LinkSubject {
            id: "trip".into(),
            expected: 2,
            topic,
        };
        let review = Review::at(
            NonZeroU64::MIN,
            Timestamp::UNIX_EPOCH,
            Timestamp::from_second(30).map_err(|error| error.to_string())?,
        )?;
        let note = seal(review, "alice", subject_scope(&subject(false)))?;
        assert_eq!(note, seal(review, "alice", Scope::FullNote("trip", 2))?);
        assert_ne!(note, seal(review, "alice", subject_scope(&subject(true)))?);
        Ok(())
    }
}
