//! Keep metadata, individual fact bodies, save controls and withdrawal
//! reviews separate. A right has its own revision independent of the fact.

use super::*;
use harwness_sdk::{
    AssistantMemoryAccess as Access, AssistantMemoryRow as Row, AssistantMemorySource as Source,
};
use serde_json::Value;
use zeroize::Zeroizing;

struct Menu<'a> {
    chat: &'a Chat,
    review: Review,
    context: &'a str,
    access: Access,
    sharing: NonZeroU64,
    /// End of this page on the host. It is later than the end of the review.
    until: Instant,
    targets: Vec<Value>,
}

impl Chat {
    pub(super) fn memory_report(
        &self,
        action: &Fact,
        reply: &Reply,
        context: &str,
        review: Review,
        until: Instant,
    ) -> Result<Report, String> {
        let mut menu = Menu {
            chat: self,
            review,
            context,
            access: reply.access,
            sharing: reply.sharing_revision,
            until,
            targets: Vec::new(),
        };
        let mut report = self.report(self.label("personal.memories","Memories"),json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,"access":reply.access,"partial":reply.partial,
        }))?;
        report.view.rows.push(format!(
            "v{} · {}",
            reply.sharing_revision, reply.expires_at
        ));
        if reply.partial {
            report.view.rows.push(
                self.label(
                    "personal.fact_partial",
                    "Partial results. Some approved sources are temporarily unavailable.",
                )
                .to_owned(),
            );
        }
        match &reply.result {
            Outcome::Overview {
                sources,
                can_select,
                revision,
                read,
                write,
            } => {
                menu.sources(&mut report, sources, *can_select, *revision, read, write)?;
            }
            Outcome::Records { rows, next_offset } => {
                if rows.is_empty() && !reply.partial {
                    report.view.rows.push(
                        self.label("personal.review_empty", "No eligible entries")
                            .into(),
                    );
                }
                for row in rows {
                    menu.record(&mut report, row, None)?;
                }
                if let Some(offset) = next_offset {
                    let Fact::Search { query, .. } = action else {
                        return Err(CHANGED.into());
                    };
                    let token = review.token(context, Scope::Memory)?;
                    report.json["data"]["next_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {token}"));
                    offer(
                        &mut report,
                        self.label("personal.notes_next", "Next page"),
                        Command::Memory {
                            action: Fact::Search {
                                query: query.clone(),
                                offset: *offset,
                            },
                            review: Some(token),
                        },
                        None,
                    );
                }
            }
            Outcome::Record { row, text } => menu.record(&mut report, row, Some(text))?,
            Outcome::Changed { revision, replay } => {
                let state = if *replay {
                    self.label("personal.notes_replayed", "Earlier change already recorded")
                } else {
                    self.label("personal.review_done", "Change saved")
                };
                report.view.rows.push(format!("{state} · v{revision}"));
            }
            Outcome::Conflict { .. } => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
            // Neither of them answers a request of this report.
            Outcome::Shared { .. } | Outcome::Profile { .. } => return Err(CHANGED.into()),
        }
        report.json["data"]["targets"] = json!(menu.targets);
        if !matches!(&reply.result, Outcome::Overview { .. }) {
            offer(
                &mut report,
                self.label("personal.memories", "Memories"),
                Command::memory(),
                None,
            );
        }
        Ok(report)
    }
}

impl Menu<'_> {
    fn token(&self, scope: Scope<'_>) -> Result<String, String> {
        self.review.token(self.context, scope)
    }

    fn sources(
        &mut self,
        report: &mut Report,
        sources: &[Source],
        can_select: bool,
        revision: u64,
        read: &[String],
        write: &Option<String>,
    ) -> Result<(), String> {
        let chat = self.chat;
        let search = self.token(Scope::Memory)?;
        offer(
            report,
            chat.label("personal.fact_search", "Search memories"),
            edit(OwnerEditor::Search {
                review: search.clone(),
            }),
            None,
        );
        offer(
            report,
            chat.label("personal.memories", "Memories"),
            Command::Memory {
                action: Fact::Search {
                    query: String::new(),
                    offset: 0,
                },
                review: Some(search.clone()),
            },
            None,
        );
        report.json["data"]["search_review"] = json!(search);
        let editable = self.access.select && can_select;
        let selector = self.token(Scope::MemorySelection(revision))?;
        let read_label = chat.label("personal.fact_read", "Read");
        let write_label = chat.label("personal.fact_write", "Write");
        report.view.rows.push(format!(
            "{read_label} · {}\n{write_label} · {}",
            read.join(", "),
            write.as_deref().unwrap_or("—")
        ));
        if editable {
            report.json["data"]["select_review"] = json!(selector);
            report
                .cli_notes
                .push(format!("select --revision {revision} --review {selector}"));
        }
        for source in sources {
            let space = &source.space;
            let availability = if source.online {
                chat.label("personal.available", "Available")
            } else {
                chat.label("personal.offline", "Offline")
            };
            let sharing = if source.project {
                chat.label("personal.fact_project", "Project · read only")
            } else if source.shared {
                chat.label("personal.fact_shared", "Shared")
            } else {
                chat.label("personal.fact_private", "Private")
            };
            report
                .view
                .rows
                .push(format!("{space}  ·  {sharing} · {availability}"));
            if !source.project
                && source.writable
                && self.access.save
                && write.as_ref() == Some(space)
            {
                let review = self.token(Scope::MemoryCreate(space))?;
                self.targets
                    .push(json!({"space":space,"create_review":review}));
                report.cli_notes.push(format!(
                    "save --space {space} --revision 0 --review {review}"
                ));
                offer(
                    report,
                    format!(
                        "{} · {space}",
                        chat.label("personal.fact_new", "New memory")
                    ),
                    edit(OwnerEditor::Create {
                        space: space.clone(),
                        review,
                    }),
                    None,
                );
            }
            if !editable || source.project {
                continue;
            }
            let mut select = |name: String, next: Vec<String>, destination: Option<String>| {
                let prompt = format!(
                    "{} · v{revision}\n{read_label} · {}\n{write_label} · {}",
                    chat.label("personal.review_change", "Review this change"),
                    next.join(", "),
                    destination.as_deref().unwrap_or("—")
                );
                offer(
                    report,
                    name,
                    Command::Memory {
                        action: Fact::Select {
                            read: next,
                            write: destination,
                            expected: revision,
                        },
                        review: Some(selector.clone()),
                    },
                    Some(prompt),
                );
            };
            let mut next = read.to_vec();
            if read.contains(space) {
                next.retain(|candidate| candidate != space);
                select(format!("− {read_label} · {space}"), next, write.clone());
            } else if next.len() < 8 {
                next.push(space.clone());
                select(format!("+ {read_label} · {space}"), next, write.clone());
            }
            if write.as_ref() == Some(space) {
                select(format!("− {write_label} · {space}"), read.to_vec(), None);
            } else if source.writable {
                select(
                    format!("+ {write_label} · {space}"),
                    read.to_vec(),
                    Some(space.clone()),
                );
            }
        }
        Ok(())
    }

    fn record(&mut self, report: &mut Report, row: &Row, body: Option<&str>) -> Result<(), String> {
        let chat = self.chat;
        let (space, fact, revision) = (&row.space, &row.fact, row.revision);
        let title = if row.project {
            format!(
                "{space} / {fact} · {}",
                chat.label("personal.fact_project", "Project · read only")
            )
        } else {
            format!("{space} / {fact}")
        };
        let mut target =
            json!({"space":space,"fact":fact,"revision":revision,"project":row.project});
        let yes = chat.label("personal.yes", "Yes");
        let no = chat.label("personal.no", "No");
        let infer = chat.label("personal.fact_inference", "Model access");
        let reach = chat.label("personal.fact_outreach", "Initiative");
        report.view.rows.push(format!(
            "{title} · v{revision} · {}\n{infer} · {} · {reach} · {}",
            row.updated,
            if row.inference { yes } else { no },
            if row.outreach { yes } else { no }
        ));
        if let Some(body) = body {
            report.view.rows.push(body.to_owned());
        } else if self.access.view {
            let token = self.token(Scope::MemoryGet(space, fact))?;
            target["get_review"] = json!(token);
            report
                .cli_notes
                .push(format!("{title} · get --review {token}"));
            offer(
                report,
                format!("{} · {title}", chat.label("personal.fact_read", "Read")),
                Command::Memory {
                    action: Fact::Get {
                        space: space.clone(),
                        fact: fact.clone(),
                    },
                    review: Some(token),
                },
                None,
            );
        }
        if row.project {
            self.targets.push(target);
            return Ok(());
        }
        // The pane only shows the reason for a fact without the approval.
        let mut label = format!(
            "{} · {title}",
            chat.label("personal.recall_use", "Use in the next message")
        );
        if row.inference {
            target["recall"] = json!(format!("{space}:{fact}"));
            report
                .cli_notes
                .push(format!("{title} · send: /recall-spaces {space}:{fact} …"));
        } else {
            label.push_str(" · ");
            label.push_str(chat.label("personal.recall_denied", "Not approved for the assistant"));
        }
        offer(
            report,
            label,
            Command::PickFact(FactPick {
                row: row.clone(),
                context: self.context.to_owned(),
                sharing: self.sharing,
                until: self.until,
            }),
            None,
        );
        let save = self.access.save && row.can_save;
        if save || self.access.forget {
            let review = self.token(Scope::MemoryRecord(space, fact, revision))?;
            target["record_review"] = json!(review);
            report
                .cli_notes
                .push(format!("{title} · --revision {revision} --review {review}"));
            if save {
                offer(
                    report,
                    format!(
                        "{} · {title}",
                        chat.label("personal.notes_edit", "Edit text")
                    ),
                    edit(OwnerEditor::Replace {
                        space: space.clone(),
                        fact: fact.clone(),
                        expected: revision,
                        text: Zeroizing::new(body.unwrap_or_default().into()),
                        review: review.clone(),
                    }),
                    None,
                );
            }
            if self.access.forget {
                let label = format!(
                    "{} · {title} · v{revision}",
                    chat.label("personal.fact_forget", "Forget memory")
                );
                offer(
                    report,
                    label.clone(),
                    Command::Memory {
                        action: Fact::Forget {
                            space: space.clone(),
                            fact: fact.clone(),
                            expected: revision,
                        },
                        review: Some(review),
                    },
                    Some(format!("{label}?")),
                );
            }
        }
        if self.access.revoke {
            let revoke = chat.label("personal.fact_revoke", "Revoke");
            for (right, name, expected) in [
                (
                    Right::Read,
                    chat.label("personal.fact_read", "Read"),
                    Some(row.read_revision),
                ),
                (Right::Inference, infer, row.inference_revision),
                (Right::Outreach, reach, row.outreach_revision),
            ] {
                let Some(expected) = expected else {
                    continue;
                };
                let token = self.token(Scope::MemoryRight(space, fact, expected, right))?;
                let key = slug(&right)?;
                target[format!("{key}_review")] = json!(token);
                let label = format!("{revoke} · {name} · {title} · v{expected}");
                report.cli_notes.push(format!(
                    "{title} · revoke --right {key} --revision {expected} --review {token}"
                ));
                offer(
                    report,
                    label.clone(),
                    Command::Memory {
                        action: Fact::Revoke {
                            space: space.clone(),
                            fact: fact.clone(),
                            right,
                            expected,
                        },
                        review: Some(token),
                    },
                    Some(format!("{label}?")),
                );
            }
        }
        self.targets.push(target);
        Ok(())
    }
}
