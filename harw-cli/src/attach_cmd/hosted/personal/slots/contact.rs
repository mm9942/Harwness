//! When and how the assistant may reach out. Less contact applies at once.
//! More contact needs a preview of the host and one deliberate confirmation.
//! A message that the assistant started can be explained, muted or answered
//! with a wish for less contact.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::slots::{
    Domain,
    contact::{Action, MessageWish, title},
};
use harw_types::ItemId;
use harwness_sdk::{
    AssistantContactAction, AssistantContactChange as Preference, AssistantContactKind as Kind,
    AssistantContactMode as Mode, AssistantContactReason, AssistantContactReply,
    AssistantContactRequest, AssistantContactResult as Outcome, AssistantContactRule as Rule,
    AssistantContactSource as Source, AssistantContactTarget, AssistantContactView,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

const INTERVALS: [u16; 5] = [24, 48, 72, 168, 720];

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    message,
    run,
    ..Slot::HIDDEN
};

/// Only a message that the assistant started.
fn opening(id: &str) -> Option<ItemId> {
    ItemId::try_from_str(id)
        .ok()
        .filter(harw_protocol::uia::is_personal_interaction_item_id)
}

fn message(chat: &Chat, id: &str) -> Vec<OptionRow> {
    let Some(item) = opening(id) else {
        return Vec::new();
    };
    let row = |label: &str, wish, confirmation: Option<&str>| OptionRow {
        label: label.to_owned(),
        command: Command::Domain(Domain::Contact(Action::Message(wish))),
        confirmation: confirmation.map(str::to_owned),
    };
    vec![
        row(
            chat.label("uia_contact.message_why", "Why this?"),
            MessageWish::Why { item: item.clone() },
            None,
        ),
        row(
            chat.label("uia_contact.message_mute", "Mute this topic"),
            MessageWish::Mute { item },
            Some(chat.label(
                "uia_contact.confirm_mute",
                "The assistant no longer brings up this topic. Waiting messages about it are withdrawn.",
            )),
        ),
        row(
            chat.label("uia_contact.message_less_often", "Less often"),
            MessageWish::LessOften,
            Some(chat.label(
                "uia_contact.confirm_less_often",
                "The minimum time between two messages doubles, up to 720 hours.",
            )),
        ),
    ]
}

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.contact_rules(action))
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum ModeInput {
    Off,
    FollowUps,
    Personal,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

/// Zeigt oder ändert die Kontaktregeln. Weniger Kontakt gilt sofort. Für mehr
/// Kontakt zuerst die Vorschau abrufen und dann dieselbe Änderung mit dem
/// Prüfwert der Vorschau bestätigen.
#[derive(Debug, clap::Args)]
pub(in super::super) struct Arguments {
    /// Kontakt nur nach Anfrage, mit Anschlussfragen oder mit eigener Initiative.
    // The global option --mode is the permission mode of a session.
    #[arg(long = "contact-mode", value_enum, requires = "review",
        conflicts_with_all = ["research", "interval_hours", "after"])]
    mode: Option<ModeInput>,
    /// Eigene Recherche ohne Anfrage teilen.
    #[arg(long, value_enum, requires = "review", conflicts_with_all = ["interval_hours", "after"])]
    research: Option<Switch>,
    /// Mindestabstand in Stunden, 24 bis 720.
    #[arg(long, requires = "review", conflicts_with = "after",
        value_parser = clap::value_parser!(u16).range(24..=720))]
    interval_hours: Option<u16>,
    /// Ein stummgeschaltetes Thema nach Vorschau wieder erlauben.
    #[arg(long, value_name = "TOPIC", requires = "review",
        conflicts_with_all = ["mode", "research", "interval_hours", "after"])]
    unmute: Option<String>,
    /// Zeigt, warum der Assistent diese Nachricht von sich aus geschickt hat.
    #[arg(long, value_name = "MESSAGE", conflicts_with_all = ["mode", "research", "interval_hours",
        "unmute", "after", "review", "mute_message", "less_often"])]
    why: Option<String>,
    /// Schaltet sofort das Thema dieser Nachricht des Assistenten stumm.
    #[arg(long, value_name = "MESSAGE", conflicts_with_all = ["mode", "research", "interval_hours",
        "unmute", "after", "review", "less_often"])]
    mute_message: Option<String>,
    /// Verdoppelt sofort den Mindestabstand, höchstens auf 720 Stunden.
    #[arg(long, conflicts_with_all = ["mode", "research", "interval_hours", "unmute", "after",
        "review"])]
    less_often: bool,
    /// Weitere Themen hinter dieser Stelle.
    #[arg(long, requires = "review")]
    after: Option<String>,
    /// Prüfwert der letzten Anzeige oder Vorschau.
    #[arg(long)]
    review: Option<String>,
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        let item = |id: String| opening(&id).ok_or(CHANGED);
        let wish = match (self.why, self.mute_message, self.less_often) {
            (Some(id), None, false) => Some(MessageWish::Why { item: item(id)? }),
            (None, Some(id), false) => Some(MessageWish::Mute { item: item(id)? }),
            (None, None, true) => Some(MessageWish::LessOften),
            (None, None, false) => None,
            _ => return Err(CHANGED.into()),
        };
        let change = match (self.mode, self.research, self.interval_hours, self.unmute) {
            (Some(mode), None, None, None) => Some(Preference::SetMode {
                mode: match mode {
                    ModeInput::Off => Mode::Off,
                    ModeInput::FollowUps => Mode::FollowUps,
                    ModeInput::Personal => Mode::Personal,
                },
            }),
            (None, Some(value), None, None) => Some(Preference::SetResearch {
                enabled: matches!(value, Switch::On),
            }),
            (None, None, Some(hours), None) => Some(Preference::SetInterval { hours }),
            (None, None, None, Some(topic)) => Some(Preference::Unmute { topic }),
            (None, None, None, None) => None,
            _ => return Err(CHANGED.into()),
        };
        match (wish, change, self.after, self.review) {
            (Some(wish), None, None, None) => Ok(Action::Message(wish)),
            (None, Some(change), None, Some(review)) => Ok(Action::Change { change, review }),
            (None, None, Some(after), Some(review)) => Ok(Action::Page { after, review }),
            (None, None, None, None) => Ok(Action::Open),
            _ => Err(CHANGED.into()),
        }
    }
}

fn mode_code(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "off",
        Mode::FollowUps => "follow-ups",
        Mode::Personal => "personal",
    }
}

/// The arguments that repeat this change after its preview. The two others
/// start at a message and are never previewed.
fn change_code(change: &Preference) -> Option<String> {
    match change {
        Preference::SetMode { mode } => Some(format!("contact-mode {}", mode_code(*mode))),
        Preference::SetResearch { enabled } => {
            Some(format!("research {}", if *enabled { "on" } else { "off" }))
        }
        Preference::SetInterval { hours } => Some(format!("interval-hours {hours}")),
        Preference::Unmute { topic } => Some(format!("unmute {topic}")),
        Preference::LessOften | Preference::Mute { .. } => None,
    }
}

/// What the owner saw before a change.
#[derive(Clone, PartialEq, Eq)]
enum Seen {
    View {
        mode: Mode,
        research: bool,
        hours: u16,
    },
    /// The host previewed exactly this change until this instant.
    Preview {
        change: String,
        review: String,
        until: Timestamp,
    },
}

impl Seen {
    fn encode(&self) -> String {
        match self {
            Self::View {
                mode,
                research,
                hours,
            } => format!("view:{}:{research}:{hours}", mode_code(*mode)),
            Self::Preview {
                change,
                review,
                until,
            } => format!(
                "preview:{}:{review}:{}",
                change.replace(' ', "="),
                until.as_nanosecond()
            ),
        }
    }

    fn decode(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.split(':').collect();
        match parts.as_slice() {
            ["view", mode, research, hours] => Some(Self::View {
                mode: [Mode::Off, Mode::FollowUps, Mode::Personal]
                    .into_iter()
                    .find(|known| mode_code(*known) == *mode)?,
                research: research.parse().ok()?,
                hours: hours.parse().ok()?,
            }),
            ["preview", change, review, until] => Some(Self::Preview {
                change: change.replace('=', " "),
                review: (*review).to_owned(),
                until: Timestamp::from_nanosecond(until.parse().ok()?).ok()?,
            }),
            _ => None,
        }
    }
}

/// Everything a further step depends on.
#[derive(Clone, PartialEq, Eq)]
struct Review {
    sharing: NonZeroU64,
    expected: u64,
    seen: Seen,
}

impl Review {
    /// Bound to the exact selection and grant. Nothing in it is a secret.
    fn token(&self, binding: &str, selection: &str, grant: NonZeroU64) -> Result<String, String> {
        let seen = self.seen.encode();
        let digest = digest(&(
            "harw.cli.personal.contact.v1",
            binding,
            selection,
            grant,
            self.sharing,
            self.expected,
            &seen,
        ))?;
        Ok(format!(
            "{}.{}.{seen}.{digest}",
            self.sharing, self.expected
        ))
    }

    fn parse(
        token: &str,
        binding: &str,
        selection: &str,
        grant: NonZeroU64,
    ) -> Result<Self, String> {
        let parts: Vec<&str> = token.split('.').collect();
        let [sharing, expected, seen, _] = parts.as_slice() else {
            return Err(CHANGED.into());
        };
        let review = Self {
            sharing: sharing.parse().map_err(|_| CHANGED)?,
            expected: expected.parse().map_err(|_| CHANGED)?,
            seen: Seen::decode(seen).ok_or(CHANGED)?,
        };
        if review.token(binding, selection, grant)? != token {
            return Err(CHANGED.into());
        }
        Ok(review)
    }

    /// Less contact goes straight to the host, which checks it again. More
    /// contact is previewed. Only the previewed change itself is applied.
    fn action(self, change: Preference) -> Result<AssistantContactAction, String> {
        let expected = self.expected;
        match self.seen {
            Seen::View {
                mode,
                research,
                hours,
            } => Ok(if raises(&change, mode, research, hours) {
                AssistantContactAction::Preview { expected, change }
            } else {
                AssistantContactAction::Reduce { expected, change }
            }),
            Seen::Preview {
                change: previewed,
                review,
                until,
            } if change_code(&change).as_ref() == Some(&previewed) => {
                Ok(AssistantContactAction::Apply {
                    expected,
                    change,
                    review,
                    review_until: until,
                })
            }
            Seen::Preview { .. } => Err(CHANGED.into()),
        }
    }
}

fn raises(change: &Preference, mode: Mode, research: bool, hours: u16) -> bool {
    let rank = |mode| match mode {
        Mode::Off => 0,
        Mode::FollowUps => 1,
        Mode::Personal => 2,
    };
    match change {
        Preference::SetMode { mode: next } => rank(*next) > rank(mode),
        Preference::SetResearch { enabled } => *enabled && !research,
        Preference::SetInterval { hours: next } => *next < hours,
        Preference::Unmute { .. } => true,
        Preference::LessOften | Preference::Mute { .. } => false,
    }
}

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn offer(report: &mut Report, label: String, action: Action, confirmation: Option<String>) {
    report.view.options.push(OptionRow {
        label,
        command: Command::Domain(Domain::Contact(action)),
        confirmation,
    });
}

impl Chat {
    async fn contact_rules(&mut self, action: Action) -> Result<Report, String> {
        let selected = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let selection = selection_review(selected)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let seen = |review: &str| Review::parse(review, self.store.binding(), &selection, grant);
        let (action, sharing_revision) = match action {
            Action::Message(wish) => return self.contact_message(wish, grant, &selection).await,
            Action::Open => (AssistantContactAction::Inspect { after: None }, None),
            Action::Page { after, review } => (
                AssistantContactAction::Inspect { after: Some(after) },
                Some(seen(&review)?.sharing),
            ),
            Action::Change { change, review } => {
                let seen = seen(&review)?;
                let sharing = seen.sharing;
                (seen.action(change)?, Some(sharing))
            }
        };
        let reply = self
            .contact_exchange(grant, sharing_revision, &action)
            .await?;
        self.contact_rules_report(&action, &reply, &selection, None)
            .map_err(|_| self.contact_failure(&action).to_owned())
    }

    /// Read the rules, then send exactly one action for the message. A lost
    /// answer to the read changes nothing, so only the second one can be
    /// unconfirmed.
    async fn contact_message(
        &mut self,
        wish: MessageWish,
        grant: NonZeroU64,
        selection: &str,
    ) -> Result<Report, String> {
        let inspect = AssistantContactAction::Inspect { after: None };
        let mut rules = self.contact_exchange(grant, None, &inspect).await?;
        let Outcome::View { view } = &rules.result else {
            return Err(UNAVAILABLE.into());
        };
        let seen = Seen::View {
            mode: view.mode,
            research: view.research_initiative,
            hours: view.interval_hours,
        };
        let expected = rules.policy_revision;
        let reduce = |change| AssistantContactAction::Reduce { expected, change };
        let action = match wish {
            MessageWish::Why { item } => AssistantContactAction::Why { message: item },
            MessageWish::Mute { item } => reduce(Preference::Mute {
                target: AssistantContactTarget::Message { item },
            }),
            MessageWish::LessOften => reduce(Preference::LessOften),
        };
        if action.writes() && !rules.writable {
            rules.result = Outcome::Protected;
            return self.contact_rules_report(&action, &rules, selection, None);
        }
        let reply = self
            .contact_exchange(grant, Some(rules.sharing_revision), &action)
            .await?;
        // The values belong to the policy that was read.
        let seen = (reply.policy_revision == expected).then_some(seen);
        self.contact_rules_report(&action, &reply, selection, seen)
            .map_err(|_| self.contact_failure(&action).to_owned())
    }

    fn contact_failure(&self, action: &AssistantContactAction) -> &'static str {
        if action.writes() {
            self.label(
                "uia_contact.unconfirmed",
                "Not confirmed. Open the contact rules again and check them.",
            )
        } else {
            UNAVAILABLE
        }
    }

    /// Failure after dispatch never schedules a retry. A lost change is
    /// reported as unconfirmed.
    async fn contact_exchange(
        &mut self,
        grant: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: &AssistantContactAction,
    ) -> Result<AssistantContactReply, String> {
        let selected = self.require(Capability::ReadConversation)?;
        let request = AssistantContactRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action: action.clone(),
        };
        request.validate().map_err(|_| CHANGED)?;
        let failure = self.contact_failure(action);
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.contact_if_current(
            &self.selection,
            grant,
            sharing_revision,
            action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(reply.grant_revision)
            .map_err(|_| failure)?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        self.valid_until = Some(deadline.min(until));
        Ok(reply)
    }

    /// `seen` are the values read before a reason, so that the topic can be
    /// allowed again from there.
    fn contact_rules_report(
        &self,
        action: &AssistantContactAction,
        reply: &AssistantContactReply,
        selection: &str,
        seen: Option<Seen>,
    ) -> Result<Report, String> {
        let mut report = self.report(
            title(self.language),
            json!({
                "sharing_revision": reply.sharing_revision,
                "policy_revision": reply.policy_revision,
                "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "writable": reply.writable,
            }),
        )?;
        let token = |seen| {
            Review {
                sharing: reply.sharing_revision,
                expected: reply.policy_revision,
                seen,
            }
            .token(self.store.binding(), selection, reply.grant_revision)
        };
        let text = match &reply.result {
            Outcome::View { view } => {
                let review = token(Seen::View {
                    mode: view.mode,
                    research: view.research_initiative,
                    hours: view.interval_hours,
                })?;
                report.json["data"]["view"] = json!(view);
                // Null means no limit was reported. That is not zero.
                report.json["data"]["view"]["daily_limit"] = json!(view.daily_limit);
                report.json["data"]["view"]["weekly_limit"] = json!(view.weekly_limit);
                report.json["data"]["review"] = json!(review);
                self.contact_rules_view(&mut report, view, reply.writable, &review);
                return Ok(report);
            }
            Outcome::Review {
                review,
                review_until,
                ..
            } => {
                let AssistantContactAction::Preview { change, .. } = action else {
                    return Err(CHANGED.into());
                };
                let code = change_code(change).ok_or(CHANGED)?;
                let token = token(Seen::Preview {
                    change: code.clone(),
                    review: review.clone(),
                    until: *review_until,
                })?;
                let effect = self.contact_effect(change).ok_or(CHANGED)?;
                report.view.rows.push(format!(
                    "{}\n{effect}\n{review_until}",
                    self.label("uia_contact.review_title", "Allow more contact?")
                ));
                report.json["data"]["result"] = json!(reply.result);
                report.json["data"]["review"] = json!(token);
                report
                    .cli_notes
                    .push(format!("contact --{code} --review {token}"));
                offer(
                    &mut report,
                    self.label("uia_contact.confirm", "Allow this").into(),
                    Action::Change {
                        change: change.clone(),
                        review: token,
                    },
                    Some(effect),
                );
                self.contact_back(&mut report);
                return Ok(report);
            }
            Outcome::Applied { withdrawn, .. } => {
                let mut text = self
                    .label("uia_contact.applied", "The contact rules were changed.")
                    .to_owned();
                if let Some(count) = withdrawn {
                    text.push('\n');
                    text.push_str(&self.translated(
                        "uia_contact.withdrawn",
                        "Withdrawn waiting messages: {count}",
                        &[("count", &count.to_string())],
                    ));
                }
                text
            }
            Outcome::Unchanged => self
                .label("uia_contact.unchanged", "This already applies.")
                .into(),
            Outcome::Conflict => self
                .label(
                    "uia_contact.conflict",
                    "The contact rules changed in the meantime. Open them again.",
                )
                .into(),
            Outcome::Protected => self
                .label(
                    "uia_contact.protected",
                    "Not allowed for this device, or a step is missing. Set quiet hours and release this device on the server first.",
                )
                .into(),
            Outcome::Topics { .. } => return Err(CHANGED.into()),
            Outcome::Reason { reason } => {
                report.json["data"]["reason"] = json!(reason);
                report.view.rows.extend(self.contact_reason(reason));
                let topic = reason.topic.as_ref().filter(|topic| topic.can_unmute);
                if let (Some(topic), Some(seen)) = (topic, seen) {
                    let review = token(seen)?;
                    report.json["data"]["review"] = json!(review);
                    report
                        .cli_notes
                        .push(format!("contact --unmute {} --review {review}", topic.id));
                    offer(
                        &mut report,
                        self.label("uia_contact.unmute_topic", "Allow this topic again")
                            .into(),
                        Action::Change {
                            change: Preference::Unmute {
                                topic: topic.id.clone(),
                            },
                            review,
                        },
                        None,
                    );
                }
                self.contact_back(&mut report);
                return Ok(report);
            }
        };
        report.json["data"]["result"] = json!(reply.result);
        report.view.rows.push(text);
        self.contact_back(&mut report);
        Ok(report)
    }

    /// A withdrawn source names neither itself nor the topic.
    fn contact_reason(&self, reason: &AssistantContactReason) -> Vec<String> {
        let kind = match reason.contact {
            Kind::TopicQuestion => {
                self.label("uia_contact.kind_topic_question", "Question about a topic")
            }
            Kind::FollowUp => self.label("uia_contact.kind_follow_up", "Follow-up question"),
            Kind::Connection => {
                self.label("uia_contact.kind_connection", "Connection between topics")
            }
            Kind::ResearchFinding => {
                self.label("uia_contact.kind_research_finding", "Research finding")
            }
            Kind::Suggestion => self.label("uia_contact.kind_suggestion", "Suggestion"),
            Kind::ReflectionSummary => self.label(
                "uia_contact.kind_reflection_summary",
                "Summary of its reflection",
            ),
        };
        let rule = match reason.rule {
            Rule::SingleApproval => self.label(
                "uia_contact.rule_single_approval",
                "Your approval of this topic",
            ),
            Rule::FollowUps => self.contact_mode(Mode::FollowUps),
            Rule::Personal => self.contact_mode(Mode::Personal),
            Rule::ResearchInitiative => {
                self.label("uia_contact.research", "Research without a request")
            }
        };
        let topic = reason.topic.as_ref().and_then(|topic| topic.label.as_ref());
        let topic = match topic {
            Some(name) => {
                self.translated("uia_contact.topic", "Topic: {topic}", &[("topic", name)])
            }
            None => self
                .label(
                    "uia_contact.topic_unavailable",
                    "Topic: no longer available",
                )
                .into(),
        };
        let source = match &reason.source {
            Source::Unavailable => self
                .label(
                    "uia_contact.source_unavailable",
                    "Source: no longer available",
                )
                .into(),
            Source::Memory { label, revision } => self.translated(
                "uia_contact.source_memory",
                "Source: memory “{name}”, revision {revision}",
                &[("name", label), ("revision", &revision.to_string())],
            ),
            Source::Conversation { recorded_at } => self.translated(
                "uia_contact.source_conversation",
                "Source: conversation of {time}",
                &[("time", &recorded_at.to_string())],
            ),
            Source::Web {
                name,
                url,
                observed_at,
            } => self.translated(
                "uia_contact.source_web",
                "Source: {name}, {url}, read {time}",
                &[
                    ("name", name),
                    ("url", url),
                    ("time", &observed_at.to_string()),
                ],
            ),
        };
        vec![
            format!("{}: {kind}", self.label("uia_contact.kind", "Occasion")),
            topic,
            source,
            format!("{}: {rule}", self.label("uia_contact.rule", "Allowed by")),
            self.translated(
                "uia_contact.sent_at",
                "Sent: {time}",
                &[("time", &reason.sent_at.to_string())],
            ),
        ]
    }

    fn contact_back(&self, report: &mut Report) {
        let back = self.label("uia_contact.back", "Back to the contact rules");
        offer(report, back.into(), Action::Open, None);
    }

    /// The exact effect of a change that allows more contact.
    fn contact_effect(&self, change: &Preference) -> Option<String> {
        let text = match change {
            Preference::SetMode {
                mode: Mode::Personal,
            } => self.label(
                "uia_contact.confirm_personal",
                "The assistant may start a conversation about the topics you allowed. Quiet hours and limits still apply.",
            ),
            Preference::SetMode {
                mode: Mode::FollowUps,
            } => self.label(
                "uia_contact.confirm_follow_ups",
                "The assistant may ask about topics you approved one by one. Quiet hours and limits still apply.",
            ),
            Preference::SetResearch { enabled: true } => self.label(
                "uia_contact.confirm_research",
                "The assistant may share its research without a request. This gives it no new access.",
            ),
            Preference::SetInterval { hours } => {
                return Some(self.translated(
                    "uia_contact.confirm_interval",
                    "The assistant may reach out again after {hours} hours. That is sooner than before.",
                    &[("hours", &hours.to_string())],
                ));
            }
            Preference::Unmute { .. } => self.label(
                "uia_contact.confirm_unmute",
                "The assistant may bring up this topic again. Withdrawn messages do not come back. Quiet hours and limits still apply.",
            ),
            _ => return None,
        };
        Some(text.to_owned())
    }

    fn contact_mode(&self, mode: Mode) -> &'static str {
        match mode {
            Mode::Off => self.label("uia_contact.mode_off", "Only on request"),
            Mode::FollowUps => self.label("uia_contact.mode_follow_ups", "Approved questions"),
            Mode::Personal => self.label("uia_contact.mode_personal", "Own initiative"),
        }
    }

    fn contact_rules_view(
        &self,
        report: &mut Report,
        view: &AssistantContactView,
        writable: bool,
        review: &str,
    ) {
        let limit = |limit: Option<u8>| {
            limit.map_or_else(
                || self.label("uia_contact.no_limit", "not set").to_owned(),
                |limit| limit.to_string(),
            )
        };
        let hours = view.interval_hours.to_string();
        let mut rows = vec![
            format!(
                "{}: {}",
                self.label("uia_contact.mode", "Contact"),
                self.contact_mode(view.mode)
            ),
            format!(
                "{}: {}",
                self.label("uia_contact.research", "Research without a request"),
                if view.research_initiative {
                    self.label("uia_contact.research_on", "allowed")
                } else {
                    self.label("uia_contact.research_off", "off")
                }
            ),
            self.translated(
                "uia_contact.interval",
                "At least {hours} hours between two messages",
                &[("hours", &hours)],
            ),
            self.translated(
                "uia_contact.daily_limit",
                "Messages per day: {count}",
                &[("count", &limit(view.daily_limit))],
            ),
            self.translated(
                "uia_contact.weekly_limit",
                "Messages per week: {count}",
                &[("count", &limit(view.weekly_limit))],
            ),
        ];
        rows.push(match &view.quiet {
            Some(quiet) => format!(
                "{}: {}–{} · {}",
                self.label("uia_contact.quiet", "Quiet hours"),
                clock(quiet.from_minute),
                clock(quiet.until_minute),
                quiet.time_zone
            ),
            None => self
                .label(
                    "uia_contact.quiet_missing",
                    "No standing quiet hours. Set them on the server.",
                )
                .into(),
        });
        if let Some(until) = view.paused_until {
            rows.push(self.translated(
                "uia_contact.paused",
                "Paused until {time}",
                &[("time", &until.to_string())],
            ));
        }
        let muted = view.topics.iter().filter(|topic| topic.muted).count();
        rows.push(if view.topics.is_empty() {
            self.label(
                "uia_contact.no_topics",
                "No topics. You allow topics on the server.",
            )
            .into()
        } else {
            self.translated(
                "uia_contact.topics",
                "Topics on this page: {count}, muted: {muted}",
                &[
                    ("count", &view.topics.len().to_string()),
                    ("muted", &muted.to_string()),
                ],
            )
        });
        rows.push(
            self.label(
                "uia_contact.reminders_independent",
                "Reminders you asked for arrive independently of these rules.",
            )
            .into(),
        );
        if !writable {
            rows.push(
                self.label(
                    "uia_contact.read_only",
                    "This device may only read the rules.",
                )
                .into(),
            );
        }
        report.view.rows.extend(rows);

        if let Some(after) = &view.next {
            offer(
                report,
                self.label("uia_contact.more", "More topics").into(),
                Action::Page {
                    after: after.clone(),
                    review: review.to_owned(),
                },
                None,
            );
            report
                .cli_notes
                .push(format!("contact --after {after} --review {review}"));
        }
        if writable {
            for (label, change) in self.contact_choices(view) {
                if let Some(code) = change_code(&change) {
                    report
                        .cli_notes
                        .push(format!("contact --{code} --review {review}"));
                }
                let review = review.to_owned();
                offer(report, label, Action::Change { change, review }, None);
            }
        }
        offer(
            report,
            self.label("uia_contact.refresh", "Refresh").into(),
            Action::Open,
            None,
        );
    }

    /// Every other value of the three settings that a device can change, and
    /// each muted topic that can come back. The host withholds its name here.
    fn contact_choices(&self, view: &AssistantContactView) -> Vec<(String, Preference)> {
        let mut choices = Vec::new();
        for mode in [Mode::Off, Mode::FollowUps, Mode::Personal] {
            if mode != view.mode {
                let label = self.translated(
                    "uia_contact.set_mode",
                    "Contact: {mode}",
                    &[("mode", self.contact_mode(mode))],
                );
                choices.push((label, Preference::SetMode { mode }));
            }
        }
        let research = if view.research_initiative {
            self.label(
                "uia_contact.set_research_off",
                "Turn off research without a request",
            )
        } else {
            self.label(
                "uia_contact.set_research_on",
                "Allow research without a request",
            )
        };
        choices.push((
            research.to_owned(),
            Preference::SetResearch {
                enabled: !view.research_initiative,
            },
        ));
        for hours in INTERVALS {
            if hours != view.interval_hours {
                let label = self.translated(
                    "uia_contact.set_interval",
                    "Wait at least {hours} hours",
                    &[("hours", &hours.to_string())],
                );
                choices.push((label, Preference::SetInterval { hours }));
            }
        }
        let muted = view.topics.iter().filter(|topic| topic.can_unmute);
        for (number, topic) in (1_u32..).zip(muted) {
            let label = self.translated(
                "uia_contact.unmute_numbered",
                "Allow muted topic {number} again",
                &[("number", &number.to_string())],
            );
            let topic = topic.id.clone();
            choices.push((label, Preference::Unmute { topic }));
        }
        choices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Line {
        #[command(flatten)]
        arguments: Arguments,
    }

    const PERSONAL: Preference = Preference::SetMode {
        mode: Mode::Personal,
    };

    fn view() -> Review {
        Review {
            sharing: NonZeroU64::MIN,
            expected: 4,
            seen: Seen::View {
                mode: Mode::FollowUps,
                research: false,
                hours: 72,
            },
        }
    }

    fn action(arguments: &[&str]) -> Result<Action, String> {
        Line::try_parse_from(std::iter::once("contact").chain(arguments.iter().copied()))
            .map_err(|error| error.to_string())?
            .arguments
            .action()
    }

    #[test]
    fn a_token_is_bound_to_selection_grant_revision_and_content() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let preview = Review {
            seen: Seen::Preview {
                change: change_code(&PERSONAL).ok_or("code")?,
                review: "ab".repeat(32),
                until: Timestamp::from_nanosecond(1_700_000_000_123_456_789)
                    .map_err(|error| error.to_string())?,
            },
            ..view()
        };
        let unmute = Review {
            seen: Seen::Preview {
                change: change_code(&Preference::Unmute {
                    topic: "cd".repeat(32),
                })
                .ok_or("code")?,
                review: "ab".repeat(32),
                until: Timestamp::UNIX_EPOCH,
            },
            ..view()
        };
        for review in [view(), preview, unmute] {
            let token = review.token("binding", "selection", first)?;
            assert!(!token.contains(char::is_whitespace));
            assert!(Review::parse(&token, "binding", "selection", first)? == review);
            assert!(Review::parse(&token, "binding", "selection", second).is_err());
            assert!(Review::parse(&token, "binding", "other", first).is_err());
            assert!(Review::parse(&token, "other", "selection", first).is_err());
            for changed in [
                token.replacen("1.4.", "2.4.", 1),
                token.replacen("1.4.", "1.5.", 1),
                token.replacen("personal", "off", 1),
                token.replacen(":72.", ":24.", 1),
                format!("{token}.1"),
            ] {
                assert!(
                    changed == token
                        || Review::parse(&changed, "binding", "selection", first).is_err()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn only_more_contact_is_previewed_and_only_the_previewed_change_applies() -> Result<(), String>
    {
        let reduces = [
            Preference::SetMode { mode: Mode::Off },
            Preference::SetInterval { hours: 168 },
            Preference::SetResearch { enabled: false },
        ];
        for change in reduces {
            assert!(matches!(
                view().action(change)?,
                AssistantContactAction::Reduce { expected: 4, .. }
            ));
        }
        for change in [
            PERSONAL,
            Preference::SetInterval { hours: 24 },
            Preference::SetResearch { enabled: true },
            Preference::Unmute {
                topic: "cd".repeat(32),
            },
        ] {
            assert!(matches!(
                view().action(change)?,
                AssistantContactAction::Preview { expected: 4, .. }
            ));
        }
        let mode = Mode::Personal;
        assert!(!raises(&Preference::LessOften, mode, true, 24));
        let target = AssistantContactTarget::Topic {
            id: "cd".repeat(32),
        };
        assert!(!raises(&Preference::Mute { target }, mode, true, 24));
        let previewed = Review {
            seen: Seen::Preview {
                change: change_code(&PERSONAL).ok_or("code")?,
                review: "ab".repeat(32),
                until: Timestamp::UNIX_EPOCH,
            },
            ..view()
        };
        assert!(matches!(
            previewed.clone().action(PERSONAL)?,
            AssistantContactAction::Apply { expected: 4, .. }
        ));
        let other = Preference::SetResearch { enabled: true };
        assert!(previewed.action(other).is_err());
        Ok(())
    }

    #[test]
    fn a_change_names_one_setting_and_its_review() -> Result<(), String> {
        assert!(matches!(action(&[])?, Action::Open));
        assert!(matches!(
            action(&["--contact-mode", "personal", "--review", "token"])?,
            Action::Change { change, review } if change == PERSONAL && review == "token"
        ));
        assert!(matches!(
            action(&["--interval-hours", "48", "--review", "token"])?,
            Action::Change { .. }
        ));
        assert!(matches!(
            action(&["--after", "x", "--review", "token"])?,
            Action::Page { .. }
        ));
        for wrong in [
            &["--contact-mode", "personal"][..],
            &["--review", "token"],
            &["--interval-hours", "23", "--review", "token"],
            &[
                "--contact-mode",
                "off",
                "--research",
                "off",
                "--review",
                "token",
            ],
        ] {
            assert!(action(wrong).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_message_is_named_alone_and_an_unmute_with_its_review() -> Result<(), String> {
        let id = format!("uia-opening-v1-{}", "ab".repeat(32));
        assert!(matches!(
            action(&["--why", &id])?,
            Action::Message(MessageWish::Why { item }) if item.as_str() == id
        ));
        assert!(matches!(
            action(&["--mute-message", &id])?,
            Action::Message(MessageWish::Mute { item }) if item.as_str() == id
        ));
        assert!(matches!(
            action(&["--less-often"])?,
            Action::Message(MessageWish::LessOften)
        ));
        assert!(matches!(
            action(&["--unmute", "topic", "--review", "token"])?,
            Action::Change { change: Preference::Unmute { topic }, review }
                if topic == "topic" && review == "token"
        ));
        for wrong in [
            &["--unmute", "topic"][..],
            &[
                "--unmute",
                "topic",
                "--contact-mode",
                "off",
                "--review",
                "token",
            ],
            &["--why", "assistant-1"],
            &["--why", &id, "--review", "token"],
            &["--why", &id, "--less-often"],
            &["--mute-message", &id, "--why", &id],
            &["--less-often", "--review", "token"],
            &["--less-often", "--interval-hours", "48"],
        ] {
            assert!(action(wrong).is_err());
        }
        Ok(())
    }
}
