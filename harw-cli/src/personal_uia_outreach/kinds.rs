//! Evidence of each kind of opening. The host chooses the reason from stored
//! records and checks it again before every effect. The model only words it.
//! No search term, URL, excerpt or page text is ever part of a request.

use std::{collections::BTreeSet, fs::File, num::NonZeroU64, path::Path};

use harw_config::UiLanguage;
use harw_ops::workbench::agenda::{Delta, WakeSource};
use harw_session_host::{AssistantInteractionReceipt, HostError, uia_catalog::PersonalUiaRecord};
use harw_tui::i18n::tr_args_for;
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use zeroize::Zeroizing;

use super::policy::{
    AllowedTopic, Authorization, Basis, Opening, Outbox, OutreachKind, State, Topic,
};
use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::with_outreach_fact,
    personal_uia_workbench::{RECORDED_AGE, Recorded, RecordedContent},
};

/// Second topics offered for one topic in one search.
pub(super) const MAX_PARTNERS: usize = 4;
const MAX_SOURCE_LINE: usize = 600;
/// An older conversation is no reason for a follow-up. This limits only the
/// evidence of an optional message, never an access.
const FOLLOW_UP_AGE: SignedDuration = SignedDuration::from_hours(30 * 24);

/// The second topic of a possible connection, with its own rights.
pub(super) struct Partner {
    pub topic: Topic,
    pub fact_revision: u64,
    pub fact_digest: ContentDigest,
    pub fact_grant_revision: NonZeroU64,
    pub until: Timestamp,
    pub text: Zeroizing<String>,
}

/// Read one second topic. This takes the send grant itself, so it runs before
/// `with_evidence` and never inside it.
pub(super) fn partner(
    home: &Path,
    target: &Target,
    dir: &File,
    record: &PersonalUiaRecord,
    topic: &Topic,
) -> Result<Partner, HostError> {
    with_outreach_fact(
        home,
        target,
        dir,
        record,
        &topic.space,
        &topic.fact,
        |text, fact_revision, fact_digest, until, fact_grant_revision, _| {
            Ok(Partner {
                topic: topic.clone(),
                fact_revision,
                fact_digest,
                fact_grant_revision,
                until,
                text: Zeroizing::new(text.to_owned()),
            })
        },
    )
}

/// Topics that may form a new pair with `row`. Each pair is looked at once,
/// because only the topics after `row` are given. Their rights are not checked
/// here, so the caller applies [`MAX_PARTNERS`] to those it could read.
pub(super) fn pairs<'a>(
    store: &Outbox,
    row: &AllowedTopic,
    later: &[&'a AllowedTopic],
) -> Vec<&'a AllowedTopic> {
    if !store.open_to(OutreachKind::Connection) {
        return Vec::new();
    }
    later
        .iter()
        .copied()
        .filter(|other| {
            other.device == row.device
                && other.owner == row.owner
                && !muted(&store.muted, &other.topic)
                && !paired(store, &row.topic, &other.topic)
        })
        .collect()
}

fn muted(muted: &BTreeSet<ContentDigest>, topic: &Topic) -> bool {
    topic.key().map_or(true, |key| muted.contains(&key))
}

/// Whether both topics were already named together, in either order.
fn paired(store: &Outbox, one: &Topic, two: &Topic) -> bool {
    store.events.iter().any(|event| {
        event.basis.other().is_some_and(|other| {
            let own = &event.authorization.topic;
            (own == one && other == two) || (own == two && other == one)
        })
    })
}

/// What the check of one reason needs besides its records.
pub(super) struct Grounds<'a> {
    pub store: &'a Outbox,
    pub authorization: &'a Authorization,
    pub language: UiLanguage,
    pub now: Timestamp,
}

impl Grounds<'_> {
    /// A finding names a topic by its note or term. A reflection must rest on
    /// exactly this fact and on no muted one.
    fn matches_topic(&self, recorded: &Recorded) -> bool {
        let auth = self.authorization;
        match &recorded.content {
            RecordedContent::Finding { .. } => recorded.labels.iter().any(|label| {
                [&auth.topic.fact, &auth.topic.space]
                    .into_iter()
                    .any(|name| normal(name) == normal(label))
            }),
            RecordedContent::Reflection { sources, .. } => {
                let mut found = false;
                for source in sources {
                    let WakeSource::Memory {
                        space,
                        fact,
                        revision,
                        digest,
                        ..
                    } = source
                    else {
                        continue;
                    };
                    let topic = Topic {
                        space: space.clone(),
                        fact: fact.clone(),
                    };
                    if muted(&self.store.muted, &topic) {
                        return false;
                    }
                    found |= topic == auth.topic
                        && *revision == auth.fact_revision
                        && *digest == auth.fact_digest;
                }
                found
            }
        }
    }

    /// The published opening which the next follow-up continues. A follow-up
    /// is never continued itself. Neither is a finding, because its text holds
    /// the source line, which the model never gets. That the owner answered is
    /// shown by a free conversation horizon, which the caller checks.
    fn follow_up(&self) -> Option<(&Opening, &AssistantInteractionReceipt)> {
        let (row, receipt) = self
            .store
            .events
            .iter()
            .filter(|row| row.authorization.topic == self.authorization.topic)
            .filter_map(|row| match &row.state {
                State::Published { receipt } => Some((row, receipt)),
                _ => None,
            })
            .max_by_key(|(_, receipt)| receipt.sequence)?;
        (!matches!(
            row.kind(),
            OutreachKind::FollowUp | OutreachKind::ResearchFinding
        ) && receipt.recorded_at <= self.now
            && self.now.duration_since(receipt.recorded_at) <= FOLLOW_UP_AGE)
            .then_some((row, receipt))
    }

    /// The basis of a recorded result about this topic, with its source line.
    fn told(&self, recorded: &Recorded) -> Option<(Basis, Option<String>)> {
        if !self.matches_topic(recorded) {
            return None;
        }
        let schedule = recorded.schedule.clone();
        let work = recorded.work.clone();
        let evidence = recorded.evidence;
        match &recorded.content {
            RecordedContent::Finding {
                host,
                url,
                observed_at,
                ..
            } => {
                let quiet = self.store.standing.as_ref()?.quiet.as_ref()?;
                // Without its complete source a finding is never offered.
                let line = source_line(self.language, &quiet.zone, host, url, *observed_at)?;
                let basis = Basis::ResearchFinding {
                    schedule,
                    work,
                    evidence,
                };
                Some((basis, Some(line)))
            }
            RecordedContent::Reflection { .. } => {
                let basis = Basis::ReflectionSummary {
                    schedule,
                    work,
                    evidence,
                };
                Some((basis, None))
            }
        }
    }

    /// Reasons from recorded results that are allowed and still unused, with
    /// the end of their evidence.
    pub fn recorded(&self, records: &[Recorded]) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let found = records
            .iter()
            .filter_map(|row| {
                let (basis, _) = self.told(row)?;
                Some((basis, row.completed_at.checked_add(RECORDED_AGE).ok()?))
            })
            .collect();
        self.unused(found)
    }

    /// Reasons from the topic itself, the most specific one first.
    pub fn chosen(&self, partners: &[Partner]) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let end = self.authorization.expires_at;
        let mut found = Vec::new();
        if let Some((row, receipt)) = self.follow_up()
            && let Ok(until) = receipt.recorded_at.checked_add(FOLLOW_UP_AGE)
        {
            let previous = row.occurrence;
            found.push((Basis::FollowUp { previous }, until.min(end)));
        }
        for partner in partners {
            let basis = Basis::Connection {
                other: partner.topic.clone(),
                fact_revision: partner.fact_revision,
                fact_digest: partner.fact_digest,
                fact_grant_revision: partner.fact_grant_revision,
            };
            found.push((basis, partner.until.min(end)));
        }
        found.push((Basis::TopicQuestion {}, end));
        found.push((Basis::Suggestion {}, end));
        self.unused(found)
    }

    fn unused(&self, found: Vec<(Basis, Timestamp)>) -> Result<Vec<(Basis, Timestamp)>, HostError> {
        let mut open = Vec::new();
        for (basis, until) in found {
            if !self.store.open_to(basis.kind()) {
                continue;
            }
            let occurrence = basis.occurrence(self.authorization)?;
            if self.store.index(occurrence).is_err() {
                open.push((basis, until));
            }
        }
        Ok(open)
    }

    /// Check a stored reason against what is there now. Any difference in ID,
    /// digest, revision or topic means that it was withdrawn.
    pub fn support(
        &self,
        basis: &Basis,
        partner: Option<&Partner>,
        records: &[Recorded],
    ) -> Result<Support, HostError> {
        let mut support = Support::default();
        match basis {
            Basis::TopicQuestion {} | Basis::Suggestion {} => {}
            Basis::FollowUp { previous } => {
                let (row, receipt) = self.follow_up().ok_or(HostError::Revoked)?;
                if row.occurrence != *previous {
                    return Err(HostError::Revoked);
                }
                support.earlier = Some(receipt.clone());
            }
            Basis::Connection {
                other,
                fact_revision,
                fact_digest,
                fact_grant_revision,
            } => {
                let partner = partner
                    .filter(|partner| {
                        partner.topic == *other
                            && partner.fact_revision == *fact_revision
                            && partner.fact_digest == *fact_digest
                            && partner.fact_grant_revision == *fact_grant_revision
                            && self.now < partner.until
                    })
                    .ok_or(HostError::Revoked)?;
                support.text = Some(partner.text.clone());
            }
            Basis::ResearchFinding { .. } | Basis::ReflectionSummary { .. } => {
                let (recorded, source) = records
                    .iter()
                    .find_map(|row| {
                        let (current, source) = self.told(row)?;
                        (current == *basis).then_some((row, source))
                    })
                    .ok_or(HostError::Revoked)?;
                support.text = Some(Zeroizing::new(told_text(&recorded.content)));
                support.source = source;
            }
        }
        Ok(support)
    }
}

/// What a checked reason adds to its topic.
#[derive(Default)]
pub(super) struct Support {
    /// For the model.
    pub text: Option<Zeroizing<String>>,
    /// Only for the reader. The host adds it after the model call.
    pub source: Option<String>,
    /// The earlier message of a follow-up. Its text is read only for a request.
    pub earlier: Option<AssistantInteractionReceipt>,
}

/// The change of a source without its name, address or content.
fn told_text(content: &RecordedContent) -> String {
    match content {
        RecordedContent::Finding {
            observed_at,
            change,
            ..
        } => {
            let change = match change {
                Delta::Appeared => "a match appeared",
                Delta::Removed => "the match is gone",
                Delta::Changed | Delta::Baseline | Delta::NoMatch | Delta::Unchanged => "changed",
            };
            format!(
                "Watched source: {change}, observed {}",
                observed_at.strftime("%Y-%m-%d")
            )
        }
        RecordedContent::Reflection { progress, .. } => progress.clone(),
    }
}

fn normal(label: &str) -> String {
    label.trim().to_lowercase()
}

/// Name, address, time and uncertainty of a finding, only from the stored
/// measurement. None if this is not one short plain line.
fn source_line(
    language: UiLanguage,
    zone: &str,
    host: &str,
    url: &str,
    observed_at: Timestamp,
) -> Option<String> {
    let local = observed_at.to_zoned(TimeZone::get(zone).ok()?);
    let date = format!("{} {zone}", local.strftime("%Y-%m-%d %H:%M"));
    let line = tr_args_for(
        language,
        "uia_contact.finding_line",
        "Source: {name}, {url}, observed {date}. This is one automatically read source and not independently confirmed.",
        &[("name", host), ("url", url), ("date", date.as_str())],
    );
    let plain = harw_knowledge::workbench::assistant::valid_text(&line, MAX_SOURCE_LINE, false);
    (plain && line.trim() == line).then_some(line)
}

#[cfg(test)]
mod tests {
    use harw_types::WorkId;

    use super::super::{
        policy::{Quiet, Rule, Update},
        tests::{approved, fixture, timing},
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn now() -> TestResult<Timestamp> {
        Ok("2026-05-01T10:00:00Z".parse()?)
    }

    /// Personal contact with every kind and the research switch on.
    fn open() -> TestResult<Outbox> {
        use harw_ops::proactive::ContactMode;
        let mut store = Outbox::default();
        store.change(Update::Quiet(Some(Quiet {
            zone: "Europe/Berlin".into(),
            from: "22:00".parse()?,
            until: "08:00".parse()?,
        })))?;
        store.change(Update::Mode(ContactMode::Personal))?;
        for kind in [
            OutreachKind::FollowUp,
            OutreachKind::Connection,
            OutreachKind::ResearchFinding,
            OutreachKind::Suggestion,
            OutreachKind::ReflectionSummary,
        ] {
            store.change(Update::Kind(kind, true))?;
        }
        Ok(store)
    }

    fn standing(fact: &str, now: Timestamp) -> TestResult<AllowedTopic> {
        let auth = approved(fact, now)?;
        Ok(AllowedTopic {
            topic: auth.topic,
            device: auth.device,
            owner: auth.owner,
        })
    }

    fn recorded(at: Timestamp, labels: &[&str], content: RecordedContent) -> TestResult<Recorded> {
        Ok(Recorded {
            schedule: WorkId::try_from_str("check")?,
            work: WorkId::try_from_str("run")?,
            completed_at: at,
            evidence: ContentDigest::of(b"evidence"),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            content,
        })
    }

    fn finding(at: Timestamp, labels: &[&str]) -> TestResult<Recorded> {
        let content = RecordedContent::Finding {
            host: "docs.example.org".into(),
            url: "https://docs.example.org/page".into(),
            observed_at: at,
            change: Delta::Appeared,
        };
        recorded(at, labels, content)
    }

    fn memory(auth: &Authorization) -> WakeSource {
        WakeSource::Memory {
            space: auth.topic.space.clone(),
            fact: auth.topic.fact.clone(),
            revision: auth.fact_revision,
            digest: auth.fact_digest,
            grant_revision: auth.fact_grant_revision,
            processor: ContentDigest::of(b"route"),
        }
    }

    fn grounds<'a>(store: &'a Outbox, auth: &'a Authorization, now: Timestamp) -> Grounds<'a> {
        Grounds {
            store,
            authorization: auth,
            language: UiLanguage::English,
            now,
        }
    }

    #[test]
    fn a_finding_needs_a_label_of_the_topic_and_the_research_switch() -> TestResult {
        let now = now()?;
        let auth = approved("garden", now)?;
        let mut store = open()?;
        let cases: [(&[&str], bool); 4] = [
            (&[" Garden "], true),
            (&["travel", "IDEAS"], true),
            (&["my garden"], false),
            (&[], false),
        ];
        for (labels, found) in cases {
            let rows = [finding(now, labels)?];
            let reasons = grounds(&store, &auth, now).recorded(&rows)?;
            assert_eq!(reasons.len(), usize::from(found), "{labels:?}");
        }
        let rows = [finding(now, &["garden"])?];
        let here = grounds(&store, &auth, now);
        let (basis, until) = here.recorded(&rows)?.remove(0);
        assert_eq!(until, now.checked_add(RECORDED_AGE)?);
        let support = here.support(&basis, None, &rows)?;
        let text = support.text.ok_or("no support")?;
        assert_eq!(
            text.as_str(),
            "Watched source: a match appeared, observed 2026-05-01"
        );
        let source = support.source.ok_or("no source")?;
        assert!(source.contains("docs.example.org, https://docs.example.org/page"));

        // Withdrawn or changed evidence ends the reason.
        assert!(here.support(&basis, None, &[]).is_err());
        let mut changed = finding(now, &["garden"])?;
        changed.evidence = ContentDigest::of(b"other");
        assert!(here.support(&basis, None, &[changed]).is_err());
        store.change(Update::Kind(OutreachKind::ResearchFinding, false))?;
        assert!(grounds(&store, &auth, now).recorded(&rows)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_reflection_needs_exactly_this_fact_and_no_muted_one() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let other = approved("garden", now)?;
        let mut store = open()?;
        let row = |sources| {
            let progress = "Two offers remain.".to_owned();
            recorded(now, &[], RecordedContent::Reflection { progress, sources })
        };
        let both = [row(vec![memory(&other), memory(&auth)])?];
        let here = grounds(&store, &auth, now);
        let (basis, _) = here.recorded(&both)?.remove(0);
        let support = here.support(&basis, None, &both)?;
        assert_eq!(
            support.text.ok_or("no support")?.as_str(),
            "Two offers remain."
        );
        assert!(support.source.is_none());
        assert!(here.recorded(&[row(vec![memory(&other)])?])?.is_empty());
        assert!(here.recorded(&[row(Vec::new())?])?.is_empty());
        let mut edited = auth.clone();
        edited.fact_revision += 1;
        assert!(grounds(&store, &edited, now).recorded(&both)?.is_empty());
        store.mute(&other.topic)?;
        assert!(grounds(&store, &auth, now).recorded(&both)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_follow_up_continues_only_the_newest_opening_and_never_a_follow_up() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let mut store = open()?;
        store.issue(auth.clone(), timing(now)?, now)?;
        assert!(grounds(&store, &auth, now).follow_up().is_none());
        let previous = store.events[0].occurrence;
        store.events[0].attempted_at = Some(now);
        store.events[0].state = State::Published {
            receipt: AssistantInteractionReceipt {
                id: AssistantInteractionReceipt::event_id(&fixture()?.0, previous)?,
                sequence: 1,
                recorded_at: now,
                text_digest: ContentDigest::of(b"text"),
            },
        };
        let basis = Basis::FollowUp { previous };
        let here = grounds(&store, &auth, now);
        let (first, until) = here.chosen(&[])?.remove(0);
        assert!(first == basis && until == auth.expires_at);
        let support = here.support(&basis, None, &[])?;
        assert!(support.text.is_none() && support.earlier.is_some());
        let unknown = Basis::FollowUp {
            previous: ContentDigest::of(b"unknown"),
        };
        assert!(here.support(&unknown, None, &[]).is_err());
        let end = now.checked_add(FOLLOW_UP_AGE)?;
        assert!(grounds(&store, &auth, end).follow_up().is_some());
        let later = end.checked_add(SignedDuration::from_secs(1))?;
        assert!(grounds(&store, &auth, later).follow_up().is_none());
        assert!(
            grounds(&store, &approved("garden", now)?, now)
                .follow_up()
                .is_none()
        );

        store.events[0].basis = basis;
        assert!(grounds(&store, &auth, now).follow_up().is_none());

        // The text of a finding names its source.
        store.events[0].rule = Some(Rule::ResearchInitiative);
        store.events[0].basis = Basis::ResearchFinding {
            schedule: WorkId::try_from_str("check")?,
            work: WorkId::try_from_str("run")?,
            evidence: ContentDigest::of(b"evidence"),
        };
        let here = grounds(&store, &auth, now);
        assert!(here.follow_up().is_none());
        assert!(
            here.support(&Basis::FollowUp { previous }, None, &[])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_pair_of_topics_is_looked_at_once() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let row = standing("sketch", now)?;
        let others = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|fact| standing(fact, now))
            .collect::<TestResult<Vec<_>>>()?;
        let later: Vec<&AllowedTopic> = others.iter().collect();
        let mut store = open()?;
        let names = |store: &Outbox| -> Vec<String> {
            pairs(store, &row, &later)
                .into_iter()
                .map(|row| row.topic.fact.clone())
                .collect()
        };
        // All of them, because the first ones may have no right any more.
        assert_eq!(names(&store), ["a", "b", "c", "d", "e"]);
        store.mute(&others[0].topic)?;
        store.issue(auth.clone(), timing(now)?, now)?;
        store.events[0].basis = Basis::Connection {
            other: others[1].topic.clone(),
            fact_revision: 1,
            fact_digest: ContentDigest::of(b"b"),
            fact_grant_revision: NonZeroU64::MIN,
        };
        assert_eq!(names(&store), ["c", "d", "e"]);
        store.change(Update::Kind(OutreachKind::Connection, false))?;
        assert!(names(&store).is_empty());

        let found = Partner {
            topic: others[2].topic.clone(),
            fact_revision: 1,
            fact_digest: ContentDigest::of(b"c"),
            fact_grant_revision: NonZeroU64::MIN,
            until: auth.expires_at,
            text: Zeroizing::new("The third topic".to_owned()),
        };
        let store = open()?;
        let here = grounds(&store, &auth, now);
        let partners = [found];
        let (basis, _) = here.chosen(&partners)?.remove(0);
        assert_eq!(basis.other(), Some(&others[2].topic));
        assert!(here.support(&basis, partners.first(), &[]).is_ok());
        assert!(here.support(&basis, None, &[]).is_err());
        let mut edited = partners;
        edited[0].fact_revision = 2;
        assert!(here.support(&basis, edited.first(), &[]).is_err());
        Ok(())
    }

    #[test]
    fn a_source_line_is_one_short_line_with_name_address_time_and_doubt() -> TestResult {
        let at = now()?;
        let line =
            |zone, url: &str| source_line(UiLanguage::English, zone, "docs.example.org", url, at);
        let text = line("Europe/Berlin", "https://docs.example.org/page").ok_or("no line")?;
        for part in [
            "docs.example.org",
            "https://docs.example.org/page",
            "2026-05-01 12:00 Europe/Berlin",
            "not independently confirmed",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.len() <= MAX_SOURCE_LINE && !text.contains('\n'));
        assert!(line("never/a-zone", "https://docs.example.org/").is_none());
        assert!(line("UTC", "https://docs.example.org/\u{202e}").is_none());
        let long = format!("https://docs.example.org/{}", "x".repeat(MAX_SOURCE_LINE));
        assert!(line("UTC", &long).is_none());
        Ok(())
    }
}
