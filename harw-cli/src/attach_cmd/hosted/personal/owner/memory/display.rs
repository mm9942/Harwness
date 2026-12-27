//! Keep metadata, individual fact bodies, save controls and withdrawal
//! reviews separate. A right has its own revision independent of the fact.

use super::*;
use harw_tui::hosted::personal::slots::Domain;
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

/// One offered change of the profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Choice<'a> {
    Follow,
    Without(&'a str),
    /// Keeps every source, but new entries go nowhere.
    NoTarget(&'a str),
    Nothing,
}

/// Every choice that differs from the current profile. Only the spaces in use
/// can stay, because the host lists approved spaces that this device never
/// selected. Leaving out the last one is the choice of no memory.
fn choices(profile: &ProfileView) -> Vec<(Choice<'_>, Option<Narrowing>)> {
    let mut choices = Vec::new();
    if profile.narrowed.is_some() {
        choices.push((Choice::Follow, None));
    }
    let limit = |read: Vec<String>, write: Option<String>| Some(Narrowing { read, write });
    for space in &profile.read {
        let rest = profile.read.iter().filter(|name| *name != space);
        let rest: Vec<String> = rest.cloned().collect();
        if !rest.is_empty() || profile.write.is_some() {
            choices.push((Choice::Without(space), limit(rest, profile.write.clone())));
        }
    }
    if let Some(space) = &profile.write
        && !profile.read.is_empty()
    {
        choices.push((Choice::NoTarget(space), limit(profile.read.clone(), None)));
    }
    if memory_profile::reach(profile.narrowed.as_ref(), false) != memory_profile::Reach::Nothing {
        choices.push((Choice::Nothing, limit(Vec::new(), None)));
    }
    choices
}

/// The same choice for the command line.
fn flags(narrowed: Option<&Narrowing>) -> String {
    let Some(limit) = narrowed else {
        return "--follow".into();
    };
    let read = limit.read.iter().map(|space| format!("--read {space}"));
    let write = limit.write.iter().map(|space| format!("--write {space}"));
    let flags: Vec<String> = read.chain(write).collect();
    if flags.is_empty() {
        "--no-memory".into()
    } else {
        flags.join(" ")
    }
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
        let inspected = matches!(&reply.result, Outcome::Profile { .. });
        let title = if inspected {
            memory_profile::title(self.language)
        } else {
            self.label("personal.memories", "Memories")
        };
        let mut report = self.report(title,json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,"access":reply.access,"partial":reply.partial,
        }))?;
        report.view.rows.push(format!(
            "v{} · {}",
            reply.sharing_revision, reply.expires_at
        ));
        // The profile has its own words for it.
        if reply.partial && !inspected {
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
            Outcome::Conflict { .. } if profile_change(action).is_some() => report.view.rows.push(
                self.label(
                    "uia_memory_profile.conflict",
                    "The profile was changed meanwhile. Load it again.",
                )
                .into(),
            ),
            Outcome::Conflict { .. } => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
            Outcome::Profile { profile } => menu.profile(&mut report, profile, reply.partial)?,
            // The shared view, the rights, the settings and the suggestions
            // have own reports. A release belongs to a chat on the phone, and
            // the terminal offers no rescan.
            Outcome::Shared { .. }
            | Outcome::Rights { .. }
            | Outcome::Settings { .. }
            | Outcome::Candidates { .. }
            | Outcome::Release { .. }
            | Outcome::RescanPreview { .. }
            | Outcome::RescanPending { .. }
            | Outcome::Rescanned { .. }
            | Outcome::BroadRescanPreview { .. }
            | Outcome::BroadRescanPending { .. }
            | Outcome::BroadRescanned { .. } => {
                return Err(CHANGED.into());
            }
        }
        report.json["data"]["targets"] = json!(menu.targets);
        if profile_change(action).is_some() {
            offer(
                &mut report,
                memory_profile::title(self.language),
                Command::Domain(Domain::MemoryProfile(memory_profile::Action::Open)),
                None,
            );
        }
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

    /// The profile and every change this device can make to it.
    fn profile(
        &self,
        report: &mut Report,
        profile: &ProfileView,
        partial: bool,
    ) -> Result<(), String> {
        let chat = self.chat;
        let rows = memory_profile::summary(chat.language, profile, partial);
        report.view.rows.extend(rows);
        if !profile.can_change || !self.access.select {
            report.view.rows.push(
                chat.label(
                    "uia_memory_profile.read_only",
                    "This device can only view the profile.",
                )
                .to_owned(),
            );
            return Ok(());
        }
        let revision = profile.revision;
        let token = self.token(Scope::Memory)?;
        report.json["data"]["select_review"] = json!(token);
        if profile.narrowed.is_some() {
            let hint = memory_profile::add_again(chat.language);
            report.view.rows.push(hint.to_owned());
        }
        let named = |key: &str, english: &'static str, space: &str| {
            chat.translated(key, english, &[("space", space)])
        };
        for (choice, narrowed) in choices(profile) {
            let label = match choice {
                Choice::Follow => chat
                    .label(
                        "uia_memory_profile.choose_follow",
                        "Follow the device selection",
                    )
                    .to_owned(),
                Choice::Without(space) => named(
                    "uia_memory_profile.choose_without",
                    "Without {space}",
                    space,
                ),
                Choice::NoTarget(space) => named(
                    "uia_memory_profile.choose_no_target",
                    "No new entries in {space}",
                    space,
                ),
                Choice::Nothing => chat
                    .label("uia_memory_profile.choose_none", "No memory")
                    .to_owned(),
            };
            let mut prompt = vec![format!("{label} · v{revision}")];
            if let Some(limit) = &narrowed {
                prompt.push(format!(
                    "{} · {}\n{} · {}",
                    chat.label("personal.fact_read", "Read"),
                    if limit.read.is_empty() {
                        "—".to_owned()
                    } else {
                        limit.read.join(", ")
                    },
                    chat.label("personal.fact_write", "Write"),
                    limit.write.as_deref().unwrap_or("—")
                ));
            }
            prompt.extend(memory_profile::effect(chat.language, narrowed.as_ref()));
            report.cli_notes.push(format!(
                "profile select --revision {revision} --review {token} {}{}",
                flags(narrowed.as_ref()),
                if profile.automatic_recall {
                    " --automatic-recall"
                } else {
                    ""
                }
            ));
            offer(
                report,
                label,
                Command::Memory {
                    action: Fact::Profile {
                        action: ProfileAction::Select {
                            expected: revision,
                            // Both go back exactly as the host showed them.
                            preset: profile.preset,
                            automatic_recall: profile.automatic_recall,
                            narrowed,
                        },
                    },
                    review: Some(token.clone()),
                },
                Some(prompt.join("\n")),
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantConversationClass, AssistantMemoryDisclosure, AssistantMemoryPreset,
        AssistantMemoryProfileSource, AssistantMemoryRetention, AssistantMemorySourceKind,
        AssistantMemorySourceResidence, AssistantMemoryTranscript, AssistantTranscriptResidence,
    };

    fn limit(read: &[&str], write: Option<&str>) -> Option<Narrowing> {
        Some(Narrowing {
            read: read.iter().map(|name| (*name).to_owned()).collect(),
            write: write.map(str::to_owned),
        })
    }

    fn view(read: &[&str], write: Option<&str>, narrowed: Option<Narrowing>) -> ProfileView {
        let source = |name: &str| AssistantMemoryProfileSource {
            space: name.to_owned(),
            kind: AssistantMemorySourceKind::Personal,
            residence: AssistantMemorySourceResidence::Host,
            online: true,
            writable: true,
            locked: None,
            verified_at: None,
        };
        ProfileView {
            preset: AssistantMemoryPreset::CloudPersonal,
            class: AssistantConversationClass::Cloud,
            revision: 4,
            pinned: true,
            automatic_recall: false,
            automatic_recall_available: false,
            narrowed,
            selection_revision: 2,
            read: read.iter().map(|name| (*name).to_owned()).collect(),
            write: write.map(str::to_owned),
            // Approved, but not selected by the device.
            sources: ["a", "b", "other"].map(source).to_vec(),
            runtime_node: "gateway".into(),
            processor: None,
            transcript: AssistantMemoryTranscript {
                residence: AssistantTranscriptResidence::Host,
                synced: true,
            },
            disclosure: AssistantMemoryDisclosure::PerApproval,
            retention: AssistantMemoryRetention::Unknown,
            capture: None,
            allowed_presets: vec![AssistantMemoryPreset::CloudPersonal],
            can_change: true,
        }
    }

    #[test]
    fn only_spaces_in_use_and_real_changes_are_offered() {
        // Following the device already applies.
        let open = view(&["a", "b"], Some("b"), None);
        assert_eq!(
            choices(&open),
            [
                (Choice::Without("a"), limit(&["b"], Some("b"))),
                (Choice::Without("b"), limit(&["a"], Some("b"))),
                (Choice::NoTarget("b"), limit(&["a", "b"], None)),
                (Choice::Nothing, limit(&[], None)),
            ]
        );
        // The last source is given up only as the choice of no memory.
        let one = view(&["a"], None, limit(&["a"], None));
        assert_eq!(
            choices(&one),
            [(Choice::Follow, None), (Choice::Nothing, limit(&[], None))]
        );
        let target = view(&[], Some("b"), limit(&[], Some("b")));
        assert_eq!(
            choices(&target),
            [(Choice::Follow, None), (Choice::Nothing, limit(&[], None))]
        );
        let nothing = view(&[], None, limit(&[], None));
        assert_eq!(choices(&nothing), [(Choice::Follow, None)]);
    }

    #[test]
    fn the_command_line_names_the_same_choice() {
        assert_eq!(flags(None), "--follow");
        assert_eq!(flags(limit(&[], None).as_ref()), "--no-memory");
        assert_eq!(
            flags(limit(&["a", "b"], Some("b")).as_ref()),
            "--read a --read b --write b"
        );
    }
}
