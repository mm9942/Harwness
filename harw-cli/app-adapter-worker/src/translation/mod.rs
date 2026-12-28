//! Shared Harwness translation compiler for all app dialects.
//! This is not a provider, agent runtime, approval service or settlement.
//! The existing owner dispatch supplies live authorization and handles charges.
pub mod route;
pub mod native;
pub mod tariff;

use crate::{Stage, page::LivePage};
use harw_app_adapter::{Dialect, private_job::{Access, Digest}};
use harw_protocol::app_adapter::page::{PageBatch, literal_translation};
use harw_translation_memory::{Error, Result};
use zeroize::Zeroizing;

pub use literal_translation::INSTRUCTION;

/// A reviewed request bound to the exact source, locale scope, and owner
/// decision. Exposes only data and fixed instructions, not routing authority.
pub struct PreparedTranslation {
    commitment: Digest,
    input: Zeroizing<String>,
}
impl PreparedTranslation {
    pub fn prepare(
        stage: &Stage<'_>, live: &LivePage<'_>, approved: Digest, now: u64,
    ) -> Result<Self> {
        Self::check(stage, live, approved, now)?;
        let input = Zeroizing::new(literal_translation::encode(
            &stage.scope.source_locale,
            &stage.scope.target_locale,
            live.snapshot.slots.iter().map(|slot| slot.text.as_str()),
        ).ok_or(Error::Invalid)?);
        Ok(Self { commitment: approved, input })
    }

    /// Intentional explicit access for the governed, exact-route provider.
    pub fn input(&self) -> &str { self.input.as_str() }

    fn check(stage: &Stage<'_>, live: &LivePage<'_>, approved: Digest, now: u64) -> Result<()> {
        stage.check_translation(now)?;
        if !stage.scope.valid() || approved == [0; 32]
            || stage.review_commitment()? != approved
        {
            return Err(Error::Denied);
        }
        let permitted = matches!(
            (live.snapshot.source.dialect, stage.grant.plan.permissions),
            (Dialect::Browser, Access::AuthorizedSnapshot) |
            (Dialect::Reader, Access::VerifiedImport)
        );
        if !permitted { return Err(Error::Denied); }
        stage.page.ok_or(Error::Denied)?.check_live(live)
    }

    /// Recheck live authority and compiler source. Bind only valid literals;
    /// the provider cannot select destinations or fabricate a receipt. The
    /// returned candidate is not settled and must never be directly published.
    pub fn bind_result(
        &self, stage: &Stage<'_>, live: &LivePage<'_>, now: u64, response: &str,
    ) -> Result<PageBatch> {
        Self::check(stage, live, self.commitment, now)?;
        let values = literal_translation::decode(response, live.snapshot.slots.len())
            .ok_or(Error::Invalid)?;
        stage.page.ok_or(Error::Denied)?.bind_literals(values)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tariff_tests;
