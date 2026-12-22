//! The daily limits of the owner for one reply. They decide only before the
//! reply starts: an admitted one always runs to its end, with its summaries.
//! Without a policy nothing is read further, locked or created. A policy
//! which cannot be read stops background work, but never a conversation.

use std::{path::Path, time::Duration};

use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantBudgetResource as Resource, AssistantInstanceKey, AssistantPolicyLimitSource,
    AssistantProviderError,
};
use harw_session_host::HostError;
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::ContentDigest;
use jiff::{Timestamp, tz::TimeZone};

use crate::{
    personal_uia_budget::pool_terms,
    personal_uia_policy::{
        Bound, Budget, Decision, Demand, Refusal, Reservation, Usage, Want, price_of,
    },
};

/// The reply and at most four summaries before it.
const MODEL_CALLS: u64 = 5;
/// Together about a second. Another reservation takes a few file writes.
const BUSY_TRIES: u32 = 5;
const BUSY_POLL: Duration = Duration::from_millis(250);

/// What one turn used, as far as every model call of it reported it. The
/// default knows nothing, which is not zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PersonalTurnUsage {
    pub(crate) model_calls: Option<u64>,
    pub(crate) tokens: Option<u64>,
}

struct Held {
    reservation: Reservation,
    /// Upper price per million tokens in micro dollars.
    price: Option<u64>,
}

/// The share of one admitted reply in the limits of the day. Dropping it
/// charges the whole reservation, so a lost reply never frees any budget.
#[must_use]
pub(crate) struct TurnBudget(Option<Held>);

impl TurnBudget {
    /// Charge what the reply used. Unknown use keeps the reserved amount.
    pub(crate) async fn settle(self, usage: PersonalTurnUsage, elapsed: Duration) {
        self.close(move |held| {
            let cost_micro_usd = usage
                .tokens
                .zip(held.price)
                .map(|(tokens, price)| price_of(tokens, price));
            held.reservation.settle(Usage {
                model_calls: usage.model_calls,
                tokens: usage.tokens,
                cost_micro_usd,
                wall_seconds: Some(rounded_up(elapsed)),
                web_requests: Some(0),
                wakes: Some(0),
            });
        })
        .await;
    }

    /// Only for a reply of which nothing was sent.
    pub(crate) async fn release(self) {
        self.close(|held| held.reservation.release()).await;
    }

    /// The file work goes on even if the caller is gone.
    async fn close(self, end: impl FnOnce(Held) + Send + 'static) {
        if let Some(held) = self.0
            && tokio::task::spawn_blocking(move || end(held))
                .await
                .is_err()
        {
            tracing::warn!("could not settle the budget of a personal reply");
        }
    }
}

fn rounded_up(elapsed: Duration) -> u64 {
    elapsed
        .as_secs()
        .saturating_add(u64::from(elapsed.subsec_nanos() > 0))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reason {
    /// Used up until the next local day.
    Spent,
    /// Running work holds the rest.
    InUse,
    /// The owner set a limit of zero.
    Closed,
    PriceUnknown,
}

/// Why a reply did not start. Nothing was sent and nothing was stored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TurnRefusal {
    reason: Reason,
    /// Limits of the owner without any rest, as far as this is known.
    limits: Vec<Resource>,
    /// Whether the policy sets any daily limit which a reply can reach.
    capped: bool,
    /// The start of the next day of the budget and its time zone.
    resets: Option<(Timestamp, String)>,
}

fn limit_name(resource: Resource, language: UiLanguage) -> String {
    let (key, english) = match resource {
        Resource::ModelCalls => ("uia_chat_settings.resource_calls", "model calls"),
        Resource::Tokens => ("uia_chat_settings.resource_tokens", "tokens"),
        Resource::CostMicroUsd => ("uia_chat_settings.resource_cost", "cost"),
        Resource::WallSeconds => ("uia_chat_settings.resource_time", "working time"),
        Resource::WebRequests => ("uia_chat_settings.resource_web", "web requests"),
        Resource::Wakes => ("uia_chat_settings.resource_wakes", "automatic starts"),
        Resource::Concurrent => (
            "uia_chat_settings.resource_parallel",
            "jobs at the same time",
        ),
    };
    tr_for(language, key, english).to_owned()
}

impl TurnRefusal {
    fn text(&self, language: UiLanguage) -> String {
        let say = |key: &str, english: &'static str| tr_for(language, key, english).to_owned();
        let mut lines = vec![match self.reason {
            Reason::Spent => say(
                "uia_chat_settings.turn_spent",
                "The daily limit of this assistant is used up. No reply was started.",
            ),
            Reason::InUse => say(
                "uia_chat_settings.turn_in_use",
                "Other work of this assistant has reserved the rest of the daily limit. No reply was started. Try again later.",
            ),
            Reason::Closed => say(
                "uia_chat_settings.turn_closed",
                "A daily limit of this assistant is set to zero. No reply was started.",
            ),
            Reason::PriceUnknown => say(
                "uia_chat_settings.turn_price_unknown",
                "A cost limit is set, but the price of this model is unknown. No reply was started. Set a price in the owner budget or remove the cost limit.",
            ),
        }];
        if !self.limits.is_empty() {
            let names: Vec<_> = self
                .limits
                .iter()
                .map(|resource| limit_name(*resource, language))
                .collect();
            lines.push(tr_args_for(
                language,
                "uia_chat_settings.turn_limits",
                "Affected: {limits}.",
                &[("limits", &names.join(", "))],
            ));
        }
        if self.reason == Reason::Spent
            && let Some((time, zone)) = &self.resets
        {
            let local = time.to_zoned(TimeZone::get(zone).unwrap_or(TimeZone::UTC));
            let local = local.strftime("%Y-%m-%d %H:%M %Z").to_string();
            lines.push(tr_args_for(
                language,
                "uia_chat_settings.turn_resets",
                "The limits start again at {time}.",
                &[("time", &local)],
            ));
        }
        lines.join(" ")
    }

    /// The end of a turn which the owner's limit refused. It carries no text
    /// of a provider and no identifier.
    pub(crate) fn error(&self, language: UiLanguage) -> AssistantProviderError {
        let retry_after_secs = self
            .resets
            .as_ref()
            .filter(|_| self.reason == Reason::Spent)
            .and_then(|(time, _)| {
                u64::try_from(time.duration_since(Timestamp::now()).as_secs()).ok()
            });
        let provider = "harw".to_owned();
        AssistantProviderError::new(
            provider.clone(),
            None,
            retry_after_secs,
            Some(&self.text(language)),
        )
        .unwrap_or(AssistantProviderError {
            provider,
            status: None,
            retry_after_secs,
            message: None,
        })
    }
}

/// Reserve before anything of the reply is sent. `token_bound` is the most
/// that its calls can use together.
///
/// # Errors
/// Only a limit of the owner refuses a reply.
pub(crate) async fn reserve_turn(
    remote_dir: &Path,
    key: &AssistantInstanceKey,
    message_id: &str,
    token_bound: u64,
) -> Result<TurnBudget, TurnRefusal> {
    let id = format!("chat-{}", ContentDigest::of(message_id.as_bytes()));
    for attempt in 1.. {
        let (remote, key, id) = (remote_dir.to_owned(), key.clone(), id.clone());
        let asked = tokio::task::spawn_blocking(move || ask(&remote, &key, &id, token_bound)).await;
        let Ok(Ok(answer)) = asked else {
            // The policy, its ledger or the pool cannot be read or written.
            tracing::warn!("assistant budget unavailable, a personal reply is not metered");
            break;
        };
        match answer {
            Err(refusal) if refusal.reason == Reason::InUse && attempt < BUSY_TRIES => {
                tokio::time::sleep(BUSY_POLL).await;
            }
            // Without any limit only the ledger itself was busy.
            Err(refusal) if refusal.reason == Reason::InUse && !refusal.capped => {
                tracing::warn!("assistant budget busy, a personal reply is not metered");
                break;
            }
            answer => return answer,
        }
    }
    Ok(TurnBudget(None))
}

fn ask(
    remote_dir: &Path,
    key: &AssistantInstanceKey,
    id: &str,
    token_bound: u64,
) -> Result<Result<TurnBudget, TurnRefusal>, HostError> {
    let budget = Budget::open(remote_dir, key)?;
    let whole = Demand {
        model_calls: Bound::Known(MODEL_CALLS),
        tokens: Bound::Known(token_bound),
        cost_micro_usd: Bound::Unknown,
        wall_seconds: Bound::Unknown,
        web_requests: Bound::Known(0),
        wakes: Bound::Known(0),
    };
    // The bound is far above a usual reply. If it does not fit any more, the
    // reply may still start with everything that is left.
    let rest = Demand {
        model_calls: Bound::Unknown,
        tokens: Bound::Unknown,
        ..whole
    };
    let decision = match budget.reserve(id, &whole, Want::Converse)? {
        Decision::Waiting(Refusal::Busy | Refusal::Spent | Refusal::NeverFits) => {
            budget.reserve(id, &rest, Want::Converse)?
        }
        decision => decision,
    };
    let reason = match decision {
        Decision::Unmetered => return Ok(Ok(TurnBudget(None))),
        Decision::Granted(reservation) => {
            let price = pool_terms(remote_dir, key)
                .ok()
                .flatten()
                .and_then(|terms| terms.price);
            return Ok(Ok(TurnBudget(Some(Held { reservation, price }))));
        }
        Decision::Waiting(refusal) => match refusal {
            Refusal::Busy => Reason::InUse,
            Refusal::Spent => Reason::Spent,
            Refusal::NeverFits => Reason::Closed,
            Refusal::PriceUnknown => Reason::PriceUnknown,
            // These rules are about background work, not about a reply.
            Refusal::Paused | Refusal::Scope | Refusal::Mode | Refusal::Unreadable => {
                tracing::warn!("assistant policy not applicable, a personal reply is not metered");
                return Ok(Ok(TurnBudget(None)));
            }
        },
    };
    Ok(Err(explain(&budget, reason)))
}

/// Whether the policy limits anything which a reply uses. The quota of the
/// shared pool does not count, because it never holds a reply back.
fn capped(budget: &Budget<'_>) -> bool {
    let whole = Bound::Known(u64::MAX);
    let demand = Demand {
        model_calls: whole,
        tokens: whole,
        cost_micro_usd: whole,
        wall_seconds: whole,
        ..Demand::default()
    };
    // Every limit refuses this much. An unknown state counts as limited.
    !matches!(
        budget.check(&demand, Want::Converse),
        Ok(()) | Err(Refusal::Busy)
    )
}

/// Name the limits without a rest. A view which fails only names fewer.
fn explain(budget: &Budget<'_>, reason: Reason) -> TurnRefusal {
    let (rows, resets) = budget
        .standing(Timestamp::now())
        .ok()
        .flatten()
        .map_or((Vec::new(), None), |standing| {
            (standing.rows, Some((standing.resets_at, standing.zone)))
        });
    let limits = rows
        .iter()
        .filter(|row| {
            let Some(limit) = row
                .limit
                .filter(|_| row.limit_source == Some(AssistantPolicyLimitSource::Policy))
            else {
                return false;
            };
            // A reply needs neither the web nor an automatic start.
            if matches!(row.resource, Resource::WebRequests | Resource::Wakes) {
                return false;
            }
            match reason {
                Reason::Spent => row.used.is_some_and(|used| used >= limit),
                Reason::InUse => row
                    .used
                    .zip(row.reserved)
                    .is_some_and(|(used, reserved)| used.saturating_add(reserved) >= limit),
                Reason::Closed => limit == 0,
                Reason::PriceUnknown => false,
            }
        })
        .map(|row| row.resource)
        .collect();
    TurnRefusal {
        reason,
        limits,
        capped: capped(budget),
        resets,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use harw_job_store::owner_budget::{BudgetLimits, FsOwnerBudgetStore, OwnerBudgetPolicy};
    use harw_session_host::uia_catalog::PersonalUiaRecord;

    use super::*;
    use crate::{
        personal_uia_policy::tests::{TestResult, instance, store_policy},
        personal_uia_provision::{STORE, open_private, private_child},
    };

    const LEDGER: &str = "assistant-policy-budget-v1.sealed";

    async fn reserve(
        remote: &Path,
        record: &PersonalUiaRecord,
        message: &str,
        bound: u64,
    ) -> Result<TurnBudget, TurnRefusal> {
        reserve_turn(remote, &record.instance, message, bound).await
    }

    fn store(remote: &Path) -> PathBuf {
        remote.join(STORE)
    }

    fn metered(tokens: u64) -> PersonalTurnUsage {
        PersonalTurnUsage {
            model_calls: Some(1),
            tokens: Some(tokens),
        }
    }

    fn admitted(answer: Result<TurnBudget, TurnRefusal>) -> TestResult<TurnBudget> {
        answer.map_err(|refusal| refusal.text(UiLanguage::English).into())
    }

    fn refused(answer: Result<TurnBudget, TurnRefusal>) -> TestResult<TurnRefusal> {
        match answer {
            Ok(_) => Err("a reply was admitted".into()),
            Err(refusal) => Ok(refusal),
        }
    }

    #[tokio::test]
    async fn without_a_policy_a_reply_runs_and_creates_no_file() -> TestResult {
        let (_root, remote, record) = instance()?;
        let before = std::fs::read_dir(store(&remote))?.count();
        let budget = admitted(reserve(&remote, &record, "one", 1_000).await)?;
        assert!(budget.0.is_none());
        budget.settle(metered(10), Duration::from_secs(1)).await;
        assert_eq!(std::fs::read_dir(store(&remote))?.count(), before);
        Ok(())
    }

    #[tokio::test]
    async fn a_reply_uses_what_is_left_and_a_spent_limit_names_its_reset() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
            policy.zone = Some("Europe/Berlin".into());
        })?;
        // The bound is above the whole limit, but the day is unused.
        let first = admitted(reserve(&remote, &record, "one", 50_000).await)?;
        first.settle(metered(40), Duration::from_millis(1)).await;
        let second = admitted(reserve(&remote, &record, "two", 50_000).await)?;
        second.settle(metered(60), Duration::from_millis(1)).await;

        let refusal = refused(reserve(&remote, &record, "three", 50_000).await)?;
        assert_eq!(refusal.reason, Reason::Spent);
        assert_eq!(refusal.limits, [Resource::Tokens]);
        let error = refusal.error(UiLanguage::English);
        assert_eq!((error.provider.as_str(), error.status), ("harw", None));
        assert!(error.retry_after_secs.is_some_and(|secs| secs <= 25 * 3600));
        let text = error.message.ok_or("no text")?;
        assert!(text.contains("used up") && text.contains("tokens"));
        assert!(text.contains(" 00:00 CE"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn unknown_use_charges_the_reservation_and_a_release_charges_nothing() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
        })?;
        admitted(reserve(&remote, &record, "one", 80).await)?
            .release()
            .await;
        admitted(reserve(&remote, &record, "two", 80).await)?
            .settle(PersonalTurnUsage::default(), Duration::ZERO)
            .await;
        // 20 are left, which is enough to start with.
        drop(admitted(reserve(&remote, &record, "three", 80).await)?);
        let refusal = refused(reserve(&remote, &record, "four", 80).await)?;
        assert_eq!(refusal.reason, Reason::Spent);
        // The amount itself is not known, so no resource is named as counted.
        assert!(refusal.limits.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_cost_limit_without_a_price_and_a_zero_limit_have_their_own_text() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.cost_micro_usd = Some(1_000);
        })?;
        let refusal = refused(reserve(&remote, &record, "one", 80).await)?;
        assert_eq!(refusal.reason, Reason::PriceUnknown);
        let error = refusal.error(UiLanguage::English);
        assert!(error.retry_after_secs.is_none());
        assert!(
            error
                .message
                .is_some_and(|text| text.contains("price of this model is unknown"))
        );
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(0);
        })?;
        let refusal = refused(reserve(&remote, &record, "two", 80).await)?;
        assert_eq!(
            (refusal.reason, refusal.limits.as_slice()),
            (Reason::Closed, [Resource::Tokens].as_slice())
        );
        Ok(())
    }

    #[tokio::test]
    async fn neither_a_pause_nor_an_unreadable_ledger_stops_a_conversation() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.paused = true;
            policy.settings.budget.tokens = Some(100);
        })?;
        admitted(reserve(&remote, &record, "one", 10).await)?
            .settle(metered(10), Duration::ZERO)
            .await;
        std::fs::write(store(&remote).join(LEDGER), b"damaged")?;
        let budget = admitted(reserve(&remote, &record, "two", 10).await)?;
        assert!(budget.0.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_busy_ledger_refuses_only_with_a_limit() -> TestResult {
        let (_open_root, remote, record) = instance()?;
        store_policy(&remote, &record, |_| {})?;
        let running = admitted(reserve(&remote, &record, "one", 10).await)?;
        assert!(running.0.is_some());
        let second = admitted(reserve(&remote, &record, "one", 10).await)?;
        assert!(second.0.is_none());

        let (_limited_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
        })?;
        let running = admitted(reserve(&remote, &record, "one", 10).await)?;
        assert!(running.0.is_some());
        let refusal = refused(reserve(&remote, &record, "one", 10).await)?;
        assert_eq!(refusal.reason, Reason::InUse);
        Ok(())
    }

    /// A shared pool which gives this assistant 50 tokens a day.
    fn store_quota(remote: &Path, record: &PersonalUiaRecord) -> TestResult {
        let key = &record.instance;
        private_child(&open_private(remote)?, "owner-budget")?;
        let owner = serde_json::to_vec(&("harw.personal-uia.owner-budget/v1", &key.scope))?;
        let quota = BudgetLimits {
            tokens: Some(50),
            ..BudgetLimits::default()
        };
        FsOwnerBudgetStore::create_ambient(&remote.join("owner-budget"))?.configure(
            &ContentDigest::of(&owner).to_string(),
            None,
            OwnerBudgetPolicy {
                revision: 1,
                zone: "UTC".into(),
                limits: BudgetLimits::default(),
                max_cost_per_mtok_micro_usd: None,
                foreground_reserve: BudgetLimits::default(),
                quotas: [(key.instance_id.as_str().to_owned(), quota)].into(),
            },
            Timestamp::now(),
        )?;
        let terms = pool_terms(remote, key)?.ok_or("no pool")?;
        assert_eq!(terms.quota, Some(quota));
        Ok(())
    }

    #[tokio::test]
    async fn a_pool_quota_neither_refuses_a_reply_nor_hides_its_limit() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_quota(&remote, &record)?;
        // A reply uses neither the web nor a place for parallel work.
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.web_requests = Some(1);
            policy.settings.budget.concurrent = Some(1);
        })?;
        let running = admitted(reserve(&remote, &record, "one", 10).await)?;
        assert!(running.0.is_some());
        let second = admitted(reserve(&remote, &record, "one", 10).await)?;
        assert!(second.0.is_none());

        // The lower quota is the visible limit, but the policy still counts.
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
        })?;
        let refusal = refused(reserve(&remote, &record, "one", 10).await)?;
        assert_eq!(refusal.reason, Reason::InUse);
        Ok(())
    }

    #[test]
    fn every_refusal_fits_and_time_is_rounded_up() {
        assert_eq!(rounded_up(Duration::ZERO), 0);
        assert_eq!(rounded_up(Duration::from_millis(1)), 1);
        assert_eq!(rounded_up(Duration::from_millis(2_000)), 2);
        for language in UiLanguage::ALL {
            for reason in [
                Reason::Spent,
                Reason::InUse,
                Reason::Closed,
                Reason::PriceUnknown,
            ] {
                let refusal = TurnRefusal {
                    reason,
                    limits: vec![Resource::Tokens, Resource::CostMicroUsd],
                    capped: true,
                    resets: Some((Timestamp::UNIX_EPOCH, "Europe/Berlin".into())),
                };
                let text = refusal.text(language);
                assert!(!text.contains('{'));
                assert_eq!(refusal.error(language).message, Some(text));
            }
        }
    }
}
