//! Exact fixed-point price contract for one previously reviewed account and
//! model route. No automatic discovery price, subscription assumption, or
//! zero-cost fallback. The owner must independently review the billing source
//! and confirm that the provider applies these token rates and this rounding.
use super::route::RouteStamps;
use harw_app_adapter::{Error, private_job::Digest};
use harw_types::TokenUsage;

const MTOK: u128 = 1_000_000;

/// The exact reviewed billing terms in micro-USD per million tokens. Cache
/// classes without independently verified rates are unsupported; zero is a
/// distinct explicit verified rate. No fee outside these terms is supported.
#[derive(Clone, Copy)]
pub struct Terms {
    pub stamps: RouteStamps,
    pub source: Digest,
    pub revision: u64,
    pub valid_from: u64,
    pub valid_until: u64,
    pub input_per_mtok_micros: u64,
    pub output_per_mtok_micros: u64,
    pub cache_read_per_mtok_micros: Option<u64>,
    pub cache_write_per_mtok_micros: Option<u64>,
    pub reasoning_in_output: bool,
}

impl Terms {
    /// A review commitment, not authority to charge. The consumer must obtain
    /// its approved digest from an independent current owner decision.
    pub fn commitment(&self) -> Result<Digest, Error> {
        let s = self.stamps;
        if [s.account, s.route, s.model, s.resolution, self.source].contains(&[0; 32])
            || self.revision == 0
            || self.valid_from >= self.valid_until
        {
            return Err(Error::Denied);
        }
        let bytes = serde_json::to_vec(&(
            s.account,
            s.route,
            s.model,
            s.resolution,
            self.source,
            self.revision,
            self.valid_from,
            self.valid_until,
            self.input_per_mtok_micros,
            self.output_per_mtok_micros,
            self.cache_read_per_mtok_micros,
            self.cache_write_per_mtok_micros,
            self.reasoning_in_output,
        ))
        .map_err(|_| Error::Invalid)?;
        // Domain fixes currency, token denominator and ceiling-per-invocation
        // rounding. A different billing rule requires another contract.
        Ok(blake3::derive_key(
            "harwness.translation.tariff.micro-usd-ceil.v1",
            &bytes,
        ))
    }
}

pub struct ReviewedTariff {
    terms: Terms,
    approved: Digest,
}

impl ReviewedTariff {
    pub fn open(terms: Terms, approved: Digest) -> Result<Self, Error> {
        if terms.commitment()? != approved {
            return Err(Error::Denied);
        }
        Ok(Self { terms, approved })
    }
    pub fn commitment(&self) -> Digest {
        self.approved
    }

    fn current(&self, stamps: RouteStamps, now: u64) -> bool {
        self.terms.stamps == stamps
            && (self.terms.valid_from..self.terms.valid_until).contains(&now)
    }

    /// Conservative reviewed maximum across supported token classes; no
    /// implicit unpriced cache token admission. The response is still checked.
    pub fn check(
        &self,
        stamps: RouteStamps,
        now: u64,
        deadline: u64,
        tokens: u64,
        micros: u64,
    ) -> Result<(), Error> {
        if !self.current(stamps, now)
            || deadline < now
            || deadline >= self.terms.valid_until
            || tokens == 0
        {
            return Err(Error::Denied);
        }
        let t = self.terms;
        let max = t
            .input_per_mtok_micros
            .max(t.output_per_mtok_micros)
            .max(t.cache_read_per_mtok_micros.unwrap_or(0))
            .max(t.cache_write_per_mtok_micros.unwrap_or(0));
        let bound = ceil(u128::from(max) * u128::from(tokens)).ok_or(Error::Busy)?;
        if bound > micros {
            return Err(Error::Busy);
        }
        Ok(())
    }

    /// Compute the actual usage charge under the independently reviewed
    /// exact token tariff. Any inconsistent/unpriced quantity is unknown.
    pub fn charge(&self, stamps: RouteStamps, now: u64, usage: &TokenUsage) -> Option<u64> {
        if !self.current(stamps, now) || usage.output_tokens == 0 {
            return None;
        }
        let t = self.terms;
        let read = usage.cached_tokens.unwrap_or(0);
        let write = usage.cache_write_tokens.unwrap_or(0);
        let direct = if usage.cache_separate {
            usage.input_tokens
        } else {
            usage.input_tokens.checked_sub(read)?.checked_sub(write)?
        };
        if direct.checked_add(read)?.checked_add(write)? == 0 {
            return None;
        }
        if usage
            .reasoning_tokens
            .is_some_and(|n| n > usage.output_tokens || n > 0 && !t.reasoning_in_output)
        {
            return None;
        }
        let numerator = cost(direct, Some(t.input_per_mtok_micros))?
            .checked_add(cost(read, t.cache_read_per_mtok_micros)?)?
            .checked_add(cost(write, t.cache_write_per_mtok_micros)?)?
            .checked_add(cost(usage.output_tokens, Some(t.output_per_mtok_micros))?)?;
        ceil(numerator)
    }
}

fn cost(tokens: u64, rate: Option<u64>) -> Option<u128> {
    if tokens == 0 {
        return Some(0);
    }
    Some(u128::from(tokens) * u128::from(rate?))
}
fn ceil(n: u128) -> Option<u64> {
    u64::try_from(n.div_ceil(MTOK)).ok()
}

/// The exact quota owner and price contract committed into the *job review*,
/// separately from the independently reviewed billing terms.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    pub account: Digest,
    pub route: Digest,
    pub model: Digest,
    pub tariff: Digest,
}
impl Allocation {
    pub fn commitment(
        self,
        domain: crate::execution::owner::Domain,
        approval: Digest,
    ) -> Result<Digest, Error> {
        if domain.owner == 0
            || domain.generation == 0
            || [
                domain.incarnation,
                approval,
                self.account,
                self.route,
                self.model,
                self.tariff,
            ]
            .contains(&[0; 32])
        {
            return Err(Error::Denied);
        }
        let bytes = serde_json::to_vec(&(
            domain,
            approval,
            self.account,
            self.route,
            self.model,
            self.tariff,
        ))
        .map_err(|_| Error::Invalid)?;
        Ok(blake3::derive_key(
            "harwness.paired.owner-allocation.v2",
            &bytes,
        ))
    }
}
