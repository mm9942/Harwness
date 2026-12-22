//! Only restrictive contact changes and the current device's foreground
//! indication are available. No raw topic or message is read by this visit.
use super::*;
use harwness_sdk::{
    AssistantOutreachReply as Reply, AssistantOutreachRequest, AssistantOutreachResult as Outcome,
};

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}
fn scope(action: &Contact) -> Scope<'_> {
    match action {
        Contact::Inspect => Scope::Outreach,
        Contact::Preview { expected, change } => match change {
            Preference::QuietHours { id, .. } | Preference::Withdraw { id } => {
                Scope::Contact(id, *expected)
            }
            _ => Scope::ContactPolicy(*expected),
        },
        Contact::Apply { review, .. } => Scope::ContactApply(review),
    }
}

impl Chat {
    pub(in super::super) async fn outreach(
        &mut self,
        action: Contact,
        token: Option<&str>,
    ) -> Result<Report, String> {
        let access = self.review_authority(token, scope(&action))?;
        let selected = self.selected()?;
        let request = AssistantOutreachRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let failure = self.review_failure(request.action.writes());
        let call = self.client.outreach_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < access.deadline,
        );
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match reply.result {
            Outcome::Review { review_until, .. } => review_until.min(reply.expires_at),
            _ => reply.expires_at,
        };
        let review = self
            .reviewed_until(reply.sharing_revision, start, reply.checked_at, expires)
            .map_err(|_| failure)?;
        let inbox = if matches!(
            reply.result,
            Outcome::View {
                watching: true,
                can_watch: true,
                ..
            }
        ) {
            self.unread()
                .await?
                .filter(|inbox| reply.watches_inbox(inbox, inbox.checked_at))
        } else {
            None
        };
        let mut report = self.contact_report(&request.action, &reply, &access.context, review)?;
        if let Some(inbox) = inbox {
            self.badge(&mut report, &inbox)?;
        }
        Ok(report)
    }

    fn contact_report(
        &self,
        action: &Contact,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let mut report=self.report(self.label("personal.outreach","Contact preferences"),json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,"policy_revision":reply.policy_revision,
        }))?;
        let pause = self.label("personal.outreach_pause", "Pause contact until");
        let watch = self.label(
            "personal.outreach_watch",
            "Watch unread events on this device",
        );
        let stop = self.label("personal.outreach_stop", "Stop proactive contact");
        let withdraw = self.label("personal.outreach_withdraw", "Withdraw this contact");
        let quiet = self.label("personal.outreach_quiet", "Extend quiet hours");
        let yes = |flag: bool| {
            if flag {
                self.label("personal.yes", "Yes")
            } else {
                self.label("personal.no", "No")
            }
        };
        let expected = reply.policy_revision;
        match &reply.result {
            Outcome::View {
                enabled,
                paused_until,
                watching,
                can_watch,
                contacts,
            } => {
                report.view.rows.push(format!(
                    "{} · {} · v{expected}",
                    self.label("personal.outreach_contact", "Proactive contact"),
                    yes(*enabled)
                ));
                if let Some(until) = paused_until {
                    report.view.rows.push(format!("{pause} · {until}"));
                }
                if *can_watch {
                    report.view.rows.push(format!(
                        "{watch} · {}\n{}",
                        yes(*watching),
                        self.label(
                            "personal.outreach_foreground",
                            "Unread count in the foreground only. No system notifications."
                        )
                    ));
                }
                report.view.status = if reply.writable {
                    self.label("personal.notes_access", "Editing allowed")
                } else {
                    self.label("personal.notes_read", "Read only")
                }
                .into();
                let mut refs = vec![];
                if reply.writable && (*can_watch || *enabled) {
                    let token = review.token(context, Scope::ContactPolicy(expected))?;
                    report.json["data"]["policy_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--revision {expected} --review {token}"));
                    let preview = |change| Command::Outreach {
                        action: Contact::Preview { expected, change },
                        review: Some(token.clone()),
                    };
                    if *can_watch {
                        offer(
                            &mut report,
                            format!("{watch} · {}", yes(!*watching)),
                            preview(Preference::Watch {
                                enabled: !*watching,
                            }),
                            None,
                        );
                    }
                    if *enabled {
                        offer(
                            &mut report,
                            pause,
                            edit(OwnerEditor::Timing(TimingEditor::Pause {
                                expected,
                                review: token.clone(),
                            })),
                            None,
                        );
                        offer(&mut report, stop, preview(Preference::Stop), None);
                    }
                }
                for contact in contacts {
                    let id = &contact.id;
                    let hours = format!(
                        "{}–{} · {}",
                        clock(contact.from_minute),
                        clock(contact.until_minute),
                        contact.time_zone
                    );
                    report
                        .view
                        .rows
                        .push(format!("{id}\n{hours} · {}", contact.expires_at));
                    if !reply.writable {
                        continue;
                    }
                    let token = review.token(context, Scope::Contact(id, expected))?;
                    refs.push(json!({"id":id,"revision":expected,"review":token}));
                    report
                        .cli_notes
                        .push(format!("--id {id} --revision {expected} --review {token}"));
                    let tag = id.get(..8).ok_or(CHANGED)?;
                    offer(
                        &mut report,
                        format!("{quiet} · {hours} · {tag}"),
                        edit(OwnerEditor::Timing(TimingEditor::Quiet {
                            contact: contact.clone(),
                            expected,
                            review: token.clone(),
                        })),
                        None,
                    );
                    offer(
                        &mut report,
                        format!("{withdraw} · {hours} · {tag}"),
                        Command::Outreach {
                            action: Contact::Preview {
                                expected,
                                change: Preference::Withdraw { id: id.clone() },
                            },
                            review: Some(token),
                        },
                        None,
                    );
                }
                report.json["data"]["targets"] = json!(refs);
            }
            Outcome::Review {
                review: confirmation,
                review_until,
            } => {
                let Contact::Preview { change, .. } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::ContactApply(confirmation))?;
                let summary = match change {
                    Preference::Watch { enabled } => format!(
                        "{watch} · {}\n{}",
                        yes(*enabled),
                        self.label(
                            "personal.outreach_foreground",
                            "Unread count in the foreground only. No system notifications."
                        )
                    ),
                    Preference::QuietHours {
                        id,
                        from_minute,
                        until_minute,
                    } => format!(
                        "{quiet} · {id}\n{}–{}",
                        clock(*from_minute),
                        clock(*until_minute)
                    ),
                    Preference::Withdraw { id } => format!("{withdraw} · {id}"),
                    Preference::Pause { until } => format!("{pause} · {until}"),
                    Preference::Stop => format!(
                        "{stop}\n{}",
                        self.label(
                            "personal.outreach_stopped",
                            "Restarting requires new approval on the host."
                        )
                    ),
                };
                report
                    .view
                    .rows
                    .extend([summary.clone(), review_until.to_string()]);
                report.json["data"]["apply_review"] = json!(token);
                report.json["data"]["change"] = json!(change);
                report.cli_notes.push(format!("Mit denselben Daten bestätigen · --review {token} --confirm {confirmation} --until {review_until}"));
                let apply = self.label("personal.review_apply", "Apply");
                offer(
                    &mut report,
                    apply,
                    Command::Outreach {
                        action: Contact::Apply {
                            change: change.clone(),
                            expected,
                            review: confirmation.clone(),
                            review_until: *review_until,
                        },
                        review: Some(token),
                    },
                    Some(format!(
                        "{summary}\n\nv{expected} · {review_until} · {apply}?"
                    )),
                );
            }
            Outcome::Applied { revision } => report.view.rows.push(format!(
                "{} · v{revision}",
                self.label("personal.review_done", "Change saved")
            )),
            Outcome::Protected => report.view.rows.push(
                self.label(
                    "personal.review_denied",
                    "Protected · Local owner review required",
                )
                .into(),
            ),
            Outcome::Conflict => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
        }
        Ok(report)
    }
}
