//! Native owner boundary only. These values have no RPC, serde decoder or
//! foreign constructors. A matching digest alone grants no access.
use super::page::Digest;

pub mod delivery;

/// Independent commitments to the foreground renderer, approved analysis
/// partitions (including their routes) and the exact translation recipient.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Document {
    pub review_id: u64,
    pub source: Digest,
    pub roles: Digest,
    pub recipient: Digest,
}

/// Current owner resolution for one approved translation. Instance and
/// project are explicit selections, independent of tenant and workspace.
/// The owner revalidates grant expiry, source rights, live account, render
/// focus, progress and all revisions before returning this value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub document: Document,
    /// For paired jobs this is the exact issuer binding carried by both
    /// Issued and the host Assignment, never a hash of a session label.
    pub session: Digest,
    pub account: Digest,
    pub owner: u64,
    pub device: u64,
    pub profile: u64,
    pub tenant: u64,
    pub workspace: u64,
    pub installation: u64,
    pub channel_epoch: u64,
    pub instance: u64,
    pub project: u64,
    pub series: u64,
    pub work: u64,
    pub edition: u64,
    pub incarnation: u64,
    pub source_revision: u64,
    pub graph_revision: u64,
    pub grant_epoch: u64,
    pub job: u64,
    pub operation: u64,
    pub claim_epoch: u64,
    pub permit_ref: u64,
    pub manifest: Digest,
    pub projection: Digest,
    pub execution: Digest,
    /// Revision commitment to the approved senses, witnesses, frontier,
    /// current story event, ciphertext heads and destination disclosure.
    pub context: Digest,
    /// Independent, affirmative disclosure and retention decisions.
    pub read_reviewed: bool,
    pub retain_reviewed: bool,
}

impl Access {
    #[must_use]
    pub fn matches(&self, expected: &Document) -> bool {
        self.read_reviewed && self.document == *expected
            && ![expected.review_id, self.owner, self.device, self.profile, self.tenant,
                self.workspace, self.installation, self.channel_epoch, self.instance,
                self.project, self.series, self.work, self.edition, self.incarnation,
                self.source_revision, self.graph_revision, self.grant_epoch,
                self.job, self.operation, self.claim_epoch, self.permit_ref].contains(&0)
            && ![expected.source, expected.roles, expected.recipient, self.session,
                self.account, self.manifest, self.projection, self.execution, self.context].contains(&[0; 32])
    }
}

/// Protected host mapping for an explicit, revocable series selection.
/// The operation binding includes the issuer's exact account/session lease.
/// A package name, UI grouping, job identifier or model cannot mint this.
/// Only compare against the separate reviewed access record.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OwnerSelection {
    pub binding: Digest,
    pub account: Digest,
    pub owner: u64,
    pub device: u64,
    pub profile: u64,
    pub tenant: u64,
    pub workspace: u64,
    pub installation: u64,
    pub channel_epoch: u64,
    pub instance: u64,
    pub project: u64,
    pub series: u64,
    pub work: u64,
    pub edition: u64,
    pub incarnation: u64,
    pub grant_epoch: u64,
    pub opted_in: bool,
    pub allow_retention: bool,
}

impl OwnerSelection {
    #[must_use]
    pub fn permits(&self, access: &Access) -> bool {
        self.opted_in && access.matches(&access.document)
            && (!access.retain_reviewed || self.allow_retention)
            && self.binding == access.session && self.account == access.account
            && self.owner == access.owner && self.device == access.device
            && self.profile == access.profile && self.tenant == access.tenant
            && self.workspace == access.workspace && self.installation == access.installation
            && self.channel_epoch == access.channel_epoch && self.instance == access.instance
            && self.project == access.project && self.series == access.series
            && self.work == access.work && self.edition == access.edition
            && self.incarnation == access.incarnation && self.grant_epoch == access.grant_epoch
    }
}
