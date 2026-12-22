//! What one local assistant takes on for other gateways, and when. An entry is
//! a further ceiling below the approved grant and never a permission by itself.
use std::num::{NonZeroU32, NonZeroU64};

use harw_plan_bridge::team_contribution::{MAX_WORK_TOKENS, MAX_WORK_WALL_SECS};
use harw_protocol::{
    internal_probe::peer_work::{DeclineReason, PeerWorkTerms},
    uia::{AssistantContributionKind, AssistantInstanceId},
};
use jiff::{
    Timestamp,
    civil::{DateTime, Time, Weekday},
    tz::TimeZone,
};
use serde::Deserialize;

const MAX_WINDOWS: usize = 16;
/// As many as one instance can hold in the journal.
const MAX_ACTIVE: u32 = 4;

fn one() -> NonZeroU32 {
    NonZeroU32::MIN
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Accept {
    pub(crate) assistant: AssistantInstanceId,
    pub(crate) purpose: AssistantContributionKind,
    max_tokens: NonZeroU64,
    max_wall_secs: NonZeroU32,
    /// All artifacts of one request together.
    max_bytes: NonZeroU32,
    #[serde(default)]
    max_cost_micro_usd: Option<NonZeroU64>,
    /// Highest price of the assistant's model per million tokens.
    #[serde(default)]
    cost_per_mtok_micro_usd: Option<NonZeroU64>,
    #[serde(default = "one")]
    max_parallel: NonZeroU32,
    /// IANA name for the windows, otherwise UTC.
    #[serde(default)]
    time_zone: Option<String>,
    /// Empty means at any time.
    #[serde(default)]
    available: Vec<Window>,
}

/// A window that ends before it starts spans midnight. It then belongs to the
/// day on which it opens.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    /// Empty means every day.
    #[serde(default)]
    days: Vec<Day>,
    from: Time,
    until: Time,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Day {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Day {
    fn weekday(self) -> Weekday {
        match self {
            Self::Monday => Weekday::Monday,
            Self::Tuesday => Weekday::Tuesday,
            Self::Wednesday => Weekday::Wednesday,
            Self::Thursday => Weekday::Thursday,
            Self::Friday => Weekday::Friday,
            Self::Saturday => Weekday::Saturday,
            Self::Sunday => Weekday::Sunday,
        }
    }
}

impl Window {
    fn contains(&self, local: DateTime) -> bool {
        let time = local.time();
        let today = local.weekday();
        let opens = |day: Weekday| {
            self.days.is_empty() || self.days.iter().any(|open| open.weekday() == day)
        };
        if self.from < self.until {
            opens(today) && (self.from..self.until).contains(&time)
        } else {
            (opens(today) && time >= self.from) || (opens(today.previous()) && time < self.until)
        }
    }
}

impl Accept {
    pub(crate) fn valid(&self) -> bool {
        self.purpose != AssistantContributionKind::VerifyArtifact
            && self.max_tokens.get() <= MAX_WORK_TOKENS
            && self.max_wall_secs.get() <= MAX_WORK_WALL_SECS
            && self.max_parallel.get() <= MAX_ACTIVE
            && self
                .time_zone
                .as_deref()
                .is_none_or(|zone| TimeZone::get(zone).is_ok())
            && self.available.len() <= MAX_WINDOWS
            && self
                .available
                .iter()
                .all(|window| window.from != window.until)
    }

    pub(super) fn max_parallel(&self) -> usize {
        self.max_parallel.get() as usize
    }

    pub(super) fn open(&self, now: Timestamp) -> bool {
        if self.available.is_empty() {
            return true;
        }
        let zone = match self.time_zone.as_deref() {
            Some(name) => TimeZone::get(name),
            None => Ok(TimeZone::UTC),
        };
        zone.is_ok_and(|zone| {
            let local = zone.to_datetime(now);
            self.available.iter().any(|window| window.contains(local))
        })
    }

    /// The first limit of this entry that the terms exceed.
    pub(super) fn refuses(&self, terms: &PeerWorkTerms) -> Option<DeclineReason> {
        if terms.max_tokens > self.max_tokens {
            return Some(DeclineReason::TokenLimit);
        }
        if terms.wall_secs > self.max_wall_secs {
            return Some(DeclineReason::TimeLimit);
        }
        let bytes = terms
            .resources
            .iter()
            .map(|row| u64::from(row.max_bytes.get()))
            .try_fold(0_u64, u64::checked_add);
        if bytes.is_none_or(|bytes| bytes > u64::from(self.max_bytes.get())) {
            return Some(DeclineReason::SizeLimit);
        }
        let limits = [self.max_cost_micro_usd, terms.max_cost_micro_usd];
        if limits.iter().all(Option::is_none) {
            return None;
        }
        // Without a price the cost is unknown, which is not the same as free.
        let Some(price) = self.cost_per_mtok_micro_usd else {
            return Some(DeclineReason::CostUnknown);
        };
        let cost =
            (u128::from(terms.max_tokens.get()) * u128::from(price.get())).div_ceil(1_000_000);
        limits
            .into_iter()
            .flatten()
            .any(|limit| cost > u128::from(limit.get()))
            .then_some(DeclineReason::CostLimit)
    }
}

#[cfg(test)]
impl Accept {
    pub(super) fn fixture(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::internal_probe::peer_work::{EgressTarget, PeerEgress, PeerResource};
    use harw_types::ContentDigest;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const BASE: &str = "assistant = \"second\"\npurpose = \"review\"\nmax_tokens = 4000\nmax_wall_secs = 60\nmax_bytes = 64\n";

    fn entry(more: &str) -> Result<Accept, toml::de::Error> {
        Accept::fixture(&format!("{BASE}{more}"))
    }

    fn terms() -> Result<PeerWorkTerms, Box<dyn std::error::Error>> {
        Ok(PeerWorkTerms {
            purpose: AssistantContributionKind::Review,
            brief: "Compare both notes.".into(),
            acceptance: Vec::new(),
            resources: vec![PeerResource {
                digest: ContentDigest::of(b"note"),
                max_bytes: NonZeroU32::new(64).ok_or("bytes")?,
            }],
            egress: PeerEgress {
                to: EgressTarget::RecipientModel,
                max_bytes: NonZeroU64::new(1000).ok_or("egress")?,
            },
            max_tokens: NonZeroU64::new(4000).ok_or("tokens")?,
            max_cost_micro_usd: None,
            wall_secs: NonZeroU32::new(60).ok_or("wall")?,
            deadline: Timestamp::from_second(4_000_000_000)?,
            depth: 0,
            ancestry: Vec::new(),
        })
    }

    #[test]
    fn a_window_across_midnight_belongs_to_the_day_it_opens_on() -> TestResult {
        let accept =
            entry("[[available]]\ndays = [\"friday\"]\nfrom = \"22:00\"\nuntil = \"06:00\"\n")?;
        assert!(accept.valid());
        // 2026-01-02 is a Friday.
        for (instant, open) in [
            ("2026-01-02T05:59:59Z", false),
            ("2026-01-02T21:59:59Z", false),
            ("2026-01-02T22:00:00Z", true),
            ("2026-01-03T05:59:59Z", true),
            ("2026-01-03T06:00:00Z", false),
            ("2026-01-03T23:00:00Z", false),
        ] {
            assert_eq!(accept.open(instant.parse()?), open, "{instant}");
        }
        let empty = "[[available]]\nfrom = \"06:00\"\nuntil = \"06:00\"\n";
        assert!(!entry(empty)?.valid());
        assert!(!entry("time_zone = \"Nowhere/Here\"\n")?.valid());
        assert!(entry("")?.open(Timestamp::now()));
        Ok(())
    }

    #[test]
    fn an_unknown_cost_is_neither_free_nor_over_the_limit() -> TestResult {
        let mut request = terms()?;
        assert_eq!(entry("")?.refuses(&request), None);
        request.max_cost_micro_usd = NonZeroU64::new(8000);
        assert_eq!(
            entry("")?.refuses(&request),
            Some(DeclineReason::CostUnknown)
        );
        // 4000 tokens at two dollars per million cost 8000 micro-dollars.
        let exact = "cost_per_mtok_micro_usd = 2000000\n";
        assert_eq!(entry(exact)?.refuses(&request), None);
        let above = "cost_per_mtok_micro_usd = 2000001\n";
        assert_eq!(
            entry(above)?.refuses(&request),
            Some(DeclineReason::CostLimit)
        );
        request.max_cost_micro_usd = None;
        assert_eq!(entry(above)?.refuses(&request), None);
        let own = format!("{above}max_cost_micro_usd = 8000\n");
        assert_eq!(
            entry(&own)?.refuses(&request),
            Some(DeclineReason::CostLimit)
        );
        Ok(())
    }

    #[test]
    fn every_ceiling_has_its_own_reason() -> TestResult {
        let accept = entry("")?;
        let mut request = terms()?;
        request.resources[0].max_bytes = NonZeroU32::new(65).ok_or("bytes")?;
        assert_eq!(accept.refuses(&request), Some(DeclineReason::SizeLimit));
        request.wall_secs = NonZeroU32::new(61).ok_or("wall")?;
        assert_eq!(accept.refuses(&request), Some(DeclineReason::TimeLimit));
        request.max_tokens = NonZeroU64::new(4001).ok_or("tokens")?;
        assert_eq!(accept.refuses(&request), Some(DeclineReason::TokenLimit));
        Ok(())
    }
}
