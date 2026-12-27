//! Owner-only reference implementation. The only importer is a synthetic test.
//! No default adapter, command, autonomous tool, scheduler, disk or network.
use serde::Serialize;

mod evidence;
mod corpus;

type Digest = [u8; 32];
type Result<T> = std::result::Result<T, Stop>;

#[derive(Debug, Eq, PartialEq)]
enum Stop { Denied, Stale, Invalid, Limit, Duplicate, Encode }

fn require(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(Stop::Denied) }
}

fn digest(value: &impl Serialize) -> Result<Digest> {
    let bytes = serde_json::to_vec(value).map_err(|_| Stop::Encode)?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

// These opaque references are randomly minted by the owner's private index.
// They are neither names, credentials nor hashes of user input.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
struct Ref([u8; 16]);

impl Ref {
    fn valid(self) -> bool { self.0 != [0; 16] }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Family { Route, Retrieval }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Language { De, En, Es }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Goal { FindEvidence, CheckProgress }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Route { Search, Status, Abstain }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Label {
    RouteCorrection { task: Goal, observed: Route, preferred: Route },
    RetrievalJudgment { shown: u8, chosen: Option<u8> },
}

// The only caller-supplied payload. Unknown variants, fields and free text fail.
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(tag = "choice", rename_all = "snake_case", deny_unknown_fields)]
enum Choice { Search {}, Status {}, Abstain {}, Rank { position: u8 }, NoneRelevant {} }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
enum Purpose { Evaluation, Training }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
struct Partition {
    tenant: Ref,
    workspace: Ref,
    dataset: Ref,
    family: Family,
    purpose: Purpose,
    // Owner registry commitment to an immutable model/recipe/recipient set.
    private_lab: Digest,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Subject { account: Ref, profile: Ref }

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
struct Stamp { policy: u64, consent: u64, generation: u64, expires: u64 }

#[derive(Clone, Copy)]
struct Rights {
    collect: bool,
    review: bool,
    evaluate: bool,
    train: bool,
    stage_local: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Step { Preview, Capture, Review, Freeze, Stage }

impl Rights {
    fn permits(self, step: Step, purpose: Purpose) -> bool {
        self.collect && self.review
            && match purpose { Purpose::Evaluation => self.evaluate, Purpose::Training => self.train }
            && (step != Step::Stage || self.stage_local)
    }
}

// Owner-provided records only. No deserializer. Both grants bind the exact
// partition including recipient, model family and use. Expiry is exclusive.
#[derive(Clone, Copy)]
struct TenantRule { scope: Partition, revision: u64, until: u64, rights: Rights }
#[derive(Clone, Copy)]
struct Consent {
    scope: Partition, subject: Subject, revision: u64, generation: u64,
    until: u64, rights: Rights,
}

#[derive(Clone, Copy)]
struct Access {
    rule: TenantRule, user: Consent, actor: Ref, visit: Ref, visit_until: u64,
    now: u64, approved_step: Step,
}

impl Access {
    fn check(&self, scope: Partition, subject: Subject, step: Step) -> Result<Stamp> {
        let u = self.user;
        let r = self.rule;
        let expires = r.until.min(u.until);
        require(self.approved_step == step && r.scope == scope && u.scope == scope
            && u.subject == subject && self.actor.valid() && self.visit.valid()
            && [scope.tenant, scope.workspace, scope.dataset, subject.account, subject.profile]
                .iter().all(|id| id.valid())
            && scope.private_lab != [0; 32] && self.now > 0
            && self.now < expires && self.now < self.visit_until
            && r.revision > 0 && u.revision > 0 && u.generation > 0
            && r.rights.permits(step, scope.purpose) && u.rights.permits(step, scope.purpose))?;
        match step {
            Step::Preview | Step::Capture => require(self.actor == subject.account)?,
            Step::Review => require(self.actor != subject.account)?,
            Step::Freeze | Step::Stage => {}
        }
        Ok(Stamp { policy: r.revision, consent: u.revision, generation: u.generation, expires })
    }
}

// Never serialize IDs, credentials, source pins, reviewer, group or consent into
// a label. The owner resolves the opaque source receipt in a separate vault.
#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
struct Provenance {
    receipt: Ref, group: Ref, lang: Language, policy_revision: u64, consent_revision: u64,
    consent_generation: u64, job_revision: u64, lease_epoch: u64,
    turn_revision: u64, source_revision: u64, license: Digest, registry: Digest,
    model_artifacts: Digest, transform: Digest, decision: Digest,
}

impl Provenance {
    fn check(self) -> Result<()> {
        require(self.receipt.valid() && self.group.valid() && self.job_revision > 0
            && self.lease_epoch > 0 && self.turn_revision > 0 && self.source_revision > 0
            && [self.license, self.registry, self.model_artifacts, self.transform, self.decision]
                .iter().all(|d| *d != [0; 32]))
    }
}
