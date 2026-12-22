//! Rights of a device on its private memory. The host proposes the exact
//! terms, and only a deliberate confirmation of them grants anything. A right
//! for another device stays a proposal until the operator confirms it there.

use super::*;
use harw_types::DeviceId;
use harwness_sdk::{
    AssistantMemoryGrantOffer as Offer, AssistantMemoryGrantRow as Row,
    AssistantMemoryGrantState as State, AssistantMemoryHeldRight as Held,
};

/// Ends that the owner can choose for another device, besides none.
const DAYS: [i64; 4] = [1, 7, 30, 90];

fn rights(action: Rights, token: &str) -> Command {
    Command::Memory {
        action: Fact::Rights { action },
        review: Some(token.to_owned()),
    }
}

fn target(space: &str, fact: Option<&str>) -> String {
    fact.map_or_else(|| space.to_owned(), |fact| format!("{space} / {fact}"))
}

/// The same offer for the command line.
fn flags(offer: &Offer) -> String {
    let mut flags = format!("--space {}", offer.space);
    if let Some(fact) = &offer.fact {
        flags.push_str(&format!(" --fact {fact}"));
    }
    let right = match offer.right {
        GrantRight::Read => "read",
        GrantRight::Inference => "inference",
        GrantRight::Outreach => "outreach",
        GrantRight::Write => "write",
    };
    flags.push_str(&format!(" --right {right}"));
    if let Some(device) = &offer.device {
        flags.push_str(&format!(" --device {device}"));
    }
    if let Some(end) = offer.expires_at {
        flags.push_str(&format!(" --expires-at {end}"));
    }
    flags
}

impl Chat {
    pub(super) fn rights_title(&self) -> &'static str {
        self.label("uia_memory_grants.title", "Memory rights")
    }

    fn device_right(&self, right: GrantRight) -> &'static str {
        match right {
            GrantRight::Read => self.label("personal.fact_read", "Read"),
            GrantRight::Inference => self.label("personal.fact_inference", "Model access"),
            GrantRight::Outreach => self.label("personal.fact_outreach", "Initiative"),
            GrantRight::Write => self.label("personal.fact_write", "Write"),
        }
    }

    fn right_state(&self, state: State) -> &'static str {
        match state {
            State::Active => self.label("personal.shared_active", "Active"),
            State::Expired => self.label("personal.shared_expired", "Expired"),
            State::Ended => self.label(
                "uia_memory_grants.ended",
                "Ended, because the entry or a right below it changed",
            ),
            State::ModelChanged => self.label(
                "personal.shared_model_changed",
                "Model changed. Grant again to continue.",
            ),
        }
    }

    /// What a right means beyond its name. Reading and writing need no more.
    fn consequence(&self, right: GrantRight) -> Vec<String> {
        let mut lines = Vec::new();
        if right.discloses() {
            lines.push(
                self.label(
                    "uia_memory_grants.inference",
                    "The text goes to this model and stays readable in the main conversation.",
                )
                .to_owned(),
            );
        }
        if right == GrantRight::Outreach {
            lines.push(
                self.label(
                    "uia_memory_grants.outreach",
                    "It is also used in the background for contacting you.",
                )
                .to_owned(),
            );
        }
        lines
    }

    fn ends_below(&self) -> String {
        self.label(
            "uia_memory_grants.ends_below",
            "This also ends the rights and derived entries that depend on it.",
        )
        .to_owned()
    }

    /// Entry, right and effect of a change in plain words.
    pub(super) fn rights_change(&self, action: &Rights) -> Vec<String> {
        match action {
            Rights::Approve { offer, .. } => {
                let mut lines = vec![format!(
                    "{} · {}",
                    target(&offer.space, offer.fact.as_deref()),
                    self.device_right(offer.right)
                )];
                lines.extend(self.consequence(offer.right));
                if let Some(device) = &offer.device {
                    lines.push(format!(
                        "{} · {}",
                        self.for_device(device),
                        self.shared_term(offer.expires_at)
                    ));
                    lines.push(
                        self.label(
                            "uia_memory_grants.only_proposal",
                            "This is only a proposal. It takes effect after you confirm it on the host within 7 days.",
                        )
                        .to_owned(),
                    );
                }
                lines
            }
            Rights::Withdraw {
                space, fact, right, ..
            } => {
                let mut lines = vec![format!(
                    "{} · {} · {}",
                    target(space, fact.as_deref()),
                    self.device_right(*right),
                    self.label("personal.fact_revoke", "Revoke")
                )];
                if *right == GrantRight::Read {
                    lines.push(self.ends_below());
                }
                lines
            }
            Rights::List { .. } | Rights::Propose { .. } => Vec::new(),
        }
    }

    fn for_device(&self, device: &DeviceId) -> String {
        self.translated(
            "uia_memory_grants.for_device",
            "For device {device}",
            &[("device", device.as_str())],
        )
    }

    /// First page of the rights, from the overview or after an edit.
    pub(super) fn offer_rights(&self, report: &mut Report, label: &'static str, token: &str) {
        report.json["data"]["rights_review"] = json!(token);
        report
            .cli_notes
            .push(format!("rights list --review {token}"));
        offer(
            report,
            label,
            rights(Rights::List { offset: 0 }, token),
            None,
        );
    }

    pub(super) fn rights_report(
        &self,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let token = review.token(context, Scope::Memory)?;
        let title = self.rights_title();
        let mut report = self.report(
            title,
            json!({
                "result":reply.result,"grant_revision":reply.grant_revision,
                "sharing_revision":reply.sharing_revision,"checked_at":reply.checked_at,
                "expires_at":reply.expires_at,"access":reply.access,"rights_review":token,
            }),
        )?;
        report.view.rows.push(format!(
            "v{} · {}",
            reply.sharing_revision, reply.expires_at
        ));
        let mut listed = false;
        match &reply.result {
            Outcome::Rights { result } => match result.as_ref() {
                RightsView::List {
                    can_grant,
                    rows,
                    next_offset,
                    devices,
                    proposals,
                } => {
                    listed = true;
                    if rows.is_empty() {
                        report.view.rows.push(
                            self.label("personal.review_empty", "No eligible entries")
                                .to_owned(),
                        );
                    }
                    if !can_grant {
                        report.view.rows.push(
                            self.label(
                                "uia_memory_grants.host_only",
                                "New rights are granted on the host.",
                            )
                            .to_owned(),
                        );
                    }
                    for row in proposals {
                        report.view.rows.push(format!(
                            "{} · {} · {} · {}",
                            target(&row.offer.space, row.offer.fact.as_deref()),
                            self.device_right(row.offer.right),
                            row.offer
                                .device
                                .as_ref()
                                .map(|device| self.for_device(device))
                                .unwrap_or_default(),
                            self.translated(
                                "uia_memory_grants.waiting",
                                "Waits for confirmation on the host until {expiry}",
                                &[("expiry", &row.valid_until.to_string())],
                            )
                        ));
                    }
                    for row in rows {
                        self.right_row(&mut report, row, reply.access.revoke, &token);
                    }
                    self.right_choices(&mut report, rows, devices, reply.checked_at, &token);
                    if let Some(offset) = next_offset {
                        report
                            .cli_notes
                            .push(format!("rights list --offset {offset} --review {token}"));
                        offer(
                            &mut report,
                            self.label("personal.notes_next", "Next page"),
                            rights(Rights::List { offset: *offset }, &token),
                            None,
                        );
                    }
                }
                RightsView::Proposal {
                    offer,
                    shared,
                    provider,
                    model,
                    expires_at,
                    replaces,
                    proof,
                    ..
                } => {
                    let approve = Rights::Approve {
                        offer: offer.clone(),
                        acknowledged: offer.right.discloses(),
                        proof: *proof,
                    };
                    let mut lines = self.rights_change(&approve);
                    if offer.right.discloses() {
                        lines.insert(1, self.shared_model(provider.as_ref(), model.as_ref()));
                    }
                    if offer.device.is_none() {
                        lines.push(self.shared_term(*expires_at));
                    }
                    if *shared {
                        lines.push(self.label("personal.fact_shared", "Shared").to_owned());
                    }
                    if let Some(revision) = replaces {
                        lines.push(self.translated(
                            "uia_memory_grants.replaces",
                            "Replaces the current right, revision {revision}.",
                            &[("revision", &revision.to_string())],
                        ));
                        if offer.right == GrantRight::Read && offer.device.is_none() {
                            lines.push(self.ends_below());
                        }
                    }
                    self.approval(&mut report, offer, approve, lines, &token);
                }
            },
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
            _ => return Err(CHANGED.into()),
        }
        if !listed {
            self.offer_rights(&mut report, title, &token);
        }
        offer(
            &mut report,
            self.label("personal.memories", "Memories"),
            Command::memory(),
            None,
        );
        Ok(report)
    }

    /// The only way to a new right: the unchanged offer with its own proof.
    fn approval(
        &self,
        report: &mut Report,
        terms: &Offer,
        approve: Rights,
        mut lines: Vec<String>,
        token: &str,
    ) {
        let title = self.label("personal.shared_grant", "Grant this access");
        if let Rights::Approve {
            acknowledged,
            proof,
            ..
        } = &approve
        {
            report.cli_notes.push(format!(
                "rights approve {}{} --proof {proof} --review {token}",
                flags(terms),
                if *acknowledged { " --acknowledge" } else { "" }
            ));
        }
        let prompt = format!("{title}\n{}", lines.join("\n"));
        report.view.rows.append(&mut lines);
        offer(report, title, rights(approve, token), Some(prompt));
    }

    fn right_row(&self, report: &mut Report, row: &Row, revoke: bool, token: &str) {
        let name = target(&row.space, row.fact.as_deref());
        if row.held.is_empty() {
            report.view.rows.push(name.clone());
        }
        for held in &row.held {
            report.view.rows.push(self.held_right(&name, held));
            if !revoke {
                continue;
            }
            let label = format!(
                "{} · {name} · {} · v{}",
                self.label("personal.fact_revoke", "Revoke"),
                self.device_right(held.right),
                held.revision
            );
            let mut prompt = format!("{label}?");
            if held.right == GrantRight::Read {
                prompt = format!("{prompt}\n{}", self.ends_below());
            }
            let action = Rights::Withdraw {
                space: row.space.clone(),
                fact: row.fact.clone(),
                right: held.right,
                expected: held.revision,
            };
            offer(report, label, rights(action, token), Some(prompt));
        }
        if !row.selected && row.held.iter().any(|held| held.state == State::Active) {
            report.view.rows.push(format!(
                "{name} · {}",
                self.label(
                    "uia_memory_grants.not_selected",
                    "Not in the memory selection of this device, so this has no effect yet.",
                )
            ));
        }
    }

    fn held_right(&self, name: &str, held: &Held) -> String {
        let mut line = format!(
            "{name} · {} · {} · {}",
            self.device_right(held.right),
            self.right_state(held.state),
            self.shared_term(held.expires_at)
        );
        if held.provider.is_some() {
            line = format!(
                "{line} · {}",
                self.shared_model(held.provider.as_ref(), held.model.as_ref())
            );
        }
        format!("{line} · v{}", held.revision)
    }

    /// Proposals that this page can open. Rights that an edit ended come
    /// first, then other rights of this device, then those for other devices.
    fn right_choices(
        &self,
        report: &mut Report,
        rows: &[Row],
        devices: &[DeviceId],
        checked: Timestamp,
        token: &str,
    ) {
        let choice = |row: &Row, right, device, expires_at| Offer {
            space: row.space.clone(),
            fact: row.fact.clone(),
            right,
            device,
            expires_at,
        };
        let mut choices = Vec::new();
        for again in [true, false] {
            for row in rows {
                let name = target(&row.space, row.fact.as_deref());
                for right in &row.available {
                    if row.renew.contains(right) != again {
                        continue;
                    }
                    let mut label = format!("+ {} · {name}", self.device_right(*right));
                    if again {
                        label = format!(
                            "{label} · {}",
                            self.label("uia_memory_grants.again", "approve again")
                        );
                    }
                    choices.push((label, choice(row, *right, None, None)));
                }
            }
        }
        for device in devices {
            for row in rows {
                let name = target(&row.space, row.fact.as_deref());
                let held = row.held.iter().filter(|held| held.state == State::Active);
                for right in row
                    .available
                    .iter()
                    .copied()
                    .chain(held.map(|row| row.right))
                {
                    let ends = DAYS.into_iter().map(Some).chain([None]);
                    for days in ends {
                        let end = days.map(|days| {
                            checked.checked_add(jiff::SignedDuration::from_hours(24 * days))
                        });
                        let Ok(end) = end.transpose() else { continue };
                        let term = days.map_or_else(
                            || self.shared_term(None),
                            |days| {
                                self.translated(
                                    "uia_memory_grants.days",
                                    "Days: {days}",
                                    &[("days", &days.to_string())],
                                )
                            },
                        );
                        choices.push((
                            format!(
                                "+ {} · {name} · {} · {term}",
                                self.device_right(right),
                                self.for_device(device)
                            ),
                            choice(row, right, Some(device.clone()), end),
                        ));
                    }
                }
            }
        }
        let more = choices.len() > MAX_GRANT_OFFERS;
        for (label, choice) in choices.into_iter().take(MAX_GRANT_OFFERS) {
            offer(
                report,
                label,
                rights(Rights::Propose { offer: choice }, token),
                None,
            );
        }
        if more {
            report.cli_notes.push(format!(
                "rights propose --space SPACE --fact FACT --right RIGHT --device DEVICE --expires-at TIME --review {token}"
            ));
            report.view.rows.push(
                self.label(
                    "personal.shared_more",
                    "More grants are available in the command line.",
                )
                .to_owned(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_repeats_every_part_of_an_offer() -> Result<(), harw_types::InvalidId> {
        let mut terms = Offer {
            space: "house".into(),
            fact: None,
            right: GrantRight::Write,
            device: None,
            expires_at: None,
        };
        assert_eq!(flags(&terms), "--space house --right write");
        terms = Offer {
            fact: Some("heating".into()),
            right: GrantRight::Outreach,
            device: Some(DeviceId::try_from_str("phone")?),
            expires_at: Some(Timestamp::UNIX_EPOCH),
            ..terms
        };
        assert_eq!(
            flags(&terms),
            "--space house --fact heating --right outreach --device phone --expires-at 1970-01-01T00:00:00Z"
        );
        Ok(())
    }
}
