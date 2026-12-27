//! Single-writer reference state. Under production integration the owner must
//! hold a fresh authority fence through each CAS, including staging and purge.
use super::*;
use super::evidence::{Evidence, Projection};
use std::collections::{BTreeMap, BTreeSet};

const SCHEMA: &str = "harw.research.label.v1";
const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Split { Train, Dev, Test, Evaluation }

fn split(group: Ref, purpose: Purpose) -> Result<Split> {
    if purpose == Purpose::Evaluation { return Ok(Split::Evaluation); }
    // Same owner lineage component across all model revisions and tasks.
    let [bucket, ..] = digest(&("harw.research.group.v1", group))?;
    Ok(match bucket { 0..=203 => Split::Train, 204..=229 => Split::Dev, _ => Split::Test })
}

#[derive(Clone, Copy, Serialize)]
struct Row { schema: &'static str, split: Split, lang: Language, label: Label }

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Preview {
    scope: Partition, subject: Subject, visit: Ref, stamp: Stamp,
    until: u64, version: u64, projection: Projection,
}

impl Preview {
    pub(super) fn label(&self) -> Label { self.projection.label }
    pub(super) fn language(&self) -> Language { self.projection.source.lang }
}

#[derive(Clone, Copy)]
struct Candidate {
    projection: Projection, stamp: Stamp, revision: u64, approval: Option<Approval>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
pub(super) struct Approval { pub receipt: Ref, pub policy_revision: u64 }

// Only resolved by a locked host transaction. Each lookup checks live role,
// subject and tenant grants, source rights, review receipt, expiry, generation,
// and exact purpose. No fallback from missing records. The review receipt
// binds reviewer, candidate pin, partition and current review policy in custody.
pub(super) trait Authority {
    fn current(&self, scope: Partition, subject: Subject, source: Ref,
        approval: Option<Approval>, step: Step) -> Result<(Access, Provenance)>;
    fn verify_review(&self, scope: Partition, candidate: Digest, actor: Ref, visit: Ref,
        approval: Approval) -> Result<()>;
    fn allow_stage(&self, scope: Partition, head: Head, operation: Ref, bytes: usize) -> Result<()>;
    fn allow_revoke(&self, scope: Partition, subject: Subject, through: u64) -> Result<()>;
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
pub(super) struct Head { pub revision: u64, pub digest: Digest }

struct Snapshot {
    previous: Option<Head>, members: Vec<Ref>, payload: Digest,
}

#[derive(Default)]
pub(super) struct Corpus {
    version: u64,
    partition: Option<Partition>,
    // Owner-only identity index. No identity in label, CAS members or JSONL.
    owners: BTreeMap<Ref, Subject>,
    rows: BTreeMap<Ref, Candidate>,
    consumed: BTreeSet<Ref>,
    issued: BTreeSet<Ref>,
    withdrawn: Vec<(Subject, u64)>,
    head: Option<Head>,
    history: BTreeMap<Digest, Snapshot>,
    blocked: BTreeSet<Digest>,
    // Local reference sink. No path, URL, HF client or message sender.
    staged: BTreeMap<Ref, (Head, Vec<u8>)>,
    operations: BTreeSet<Ref>,
    pending_erasure: BTreeSet<Digest>,
}

#[derive(Clone, Copy)]
pub(super) struct Review {
    id: Ref, pin: Digest, actor: Ref, visit: Ref, version: u64, pub lang: Language, pub label: Label,
}

impl Corpus {
    pub(super) fn new(scope: Partition) -> Self {
        Self { partition: Some(scope), ..Self::default() }
    }

    fn scope(&self) -> Result<Partition> { self.partition.ok_or(Stop::Denied) }

    pub(super) fn version(&self) -> u64 { self.version }
    pub(super) fn head(&self) -> Option<Head> { self.head }

    fn next(&self, expected: u64) -> Result<u64> {
        if self.version != expected { return Err(Stop::Stale); }
        expected.checked_add(1).ok_or(Stop::Limit)
    }

    fn active(&self, user: Subject, stamp: Stamp) -> Result<()> {
        require(!self.withdrawn.iter().any(|(s, generation)|
            *s == user && stamp.generation <= *generation))
    }

    pub(super) fn preview(&self, access: &Access, facts: &Evidence<'_>, choice: Choice)
        -> Result<Preview>
    {
        let scope = self.scope()?;
        let subject = access.user.subject;
        let stamp = access.check(scope, subject, Step::Preview)?;
        self.active(subject, stamp)?;
        let projection = facts.project(scope, access, choice)?;
        let until = access.now.saturating_add(120).min(access.visit_until).min(stamp.expires);
        Ok(Preview { scope, subject, visit: access.visit, stamp,
            until, version: self.version, projection })
    }

    // Consume the exact owner-held preview on an explicit confirmation.
    pub(super) fn capture(&mut self, preview: Preview, access: &Access,
        fresh: &Evidence<'_>, choice: Choice, id: Ref) -> Result<()>
    {
        let next = self.next(preview.version)?;
        let scope = self.scope()?;
        let stamp = access.check(scope, preview.subject, Step::Capture)?;
        self.active(preview.subject, stamp)?;
        require(scope == preview.scope && preview.visit == access.visit
            && preview.stamp == stamp && access.now < preview.until && id.valid()
            && fresh.project(scope, access, choice)? == preview.projection)?;
        let source = preview.projection.source.receipt;
        if self.consumed.contains(&source) || self.issued.contains(&id) || id == source {
            return Err(Stop::Duplicate);
        }
        if self.rows.len() >= MAX_ROWS { return Err(Stop::Limit); }
        self.consumed.insert(source);
        self.issued.insert(id);
        self.owners.insert(id, preview.subject);
        self.rows.insert(id, Candidate { projection: preview.projection,
            stamp, revision: next, approval: None });
        self.version = next;
        Ok(())
    }

    fn current(&self, owner: &impl Authority, id: Ref, step: Step)
        -> Result<(Candidate, Access)>
    {
        let scope = self.scope()?;
        let user = *self.owners.get(&id).ok_or(Stop::Denied)?;
        let row = *self.rows.get(&id).ok_or(Stop::Denied)?;
        self.active(user, row.stamp)?;
        let (access, source) = owner.current(scope, user,
            row.projection.source.receipt, row.approval, step)?;
        require(access.check(scope, user, step)? == row.stamp && source == row.projection.source)?;
        Ok((row, access))
    }

    fn pin(&self, id: Ref, row: Candidate) -> Result<Digest> {
        digest(&("harw.research.candidate.v1", self.scope()?, id, row.revision, row.stamp,
            row.projection.source, row.projection.label, row.approval))
    }

    pub(super) fn inspect(&self, owner: &impl Authority, id: Ref) -> Result<Review> {
        let (row, a) = self.current(owner, id, Step::Review)?;
        require(row.approval.is_none())?;
        Ok(Review { id, pin: self.pin(id, row)?, actor: a.actor, visit: a.visit,
            version: self.version, lang: row.projection.source.lang, label: row.projection.label })
    }

    pub(super) fn decide(&mut self, owner: &impl Authority, view: Review,
        approval: Option<Approval>) -> Result<()>
    {
        let next = self.next(view.version)?;
        let now = self.inspect(owner, view.id)?;
        require(now.pin == view.pin && now.actor == view.actor && now.visit == view.visit
            && now.lang == view.lang && now.label == view.label)?;
        if let Some(a) = approval {
            require(a.receipt.valid() && a.policy_revision > 0)?;
            owner.verify_review(self.scope()?, view.pin, view.actor, view.visit, a)?;
            let row = self.rows.get_mut(&view.id).ok_or(Stop::Denied)?;
            row.approval = Some(a);
            row.revision = next;
        } else {
            self.rows.remove(&view.id);
            self.owners.remove(&view.id);
        }
        self.version = next;
        Ok(())
    }

    fn render(&self, owner: &impl Authority, ids: &[Ref], step: Step,
        previous: Option<Head>, revision: u64) -> Result<(Head, Vec<u8>)>
    {
        let scope = self.scope()?;
        let mut rows = Vec::new();
        let mut pins = Vec::new();
        for &id in ids {
            let (c, _) = self.current(owner, id, step)?;
            require(c.approval.is_some())?;
            let split = split(c.projection.source.group, scope.purpose)?;
            pins.push((id, self.pin(id, c)?, split));
            // Held-out member pins remain in the manifest. No held-out label bytes
            // are exposed by the training staging API.
            if matches!(split, Split::Test | Split::Dev) { continue; }
            let row = Row { schema: SCHEMA, split, lang: c.projection.source.lang,
                label: c.projection.label };
            serde_json::to_writer(&mut rows, &row).map_err(|_| Stop::Encode)?;
            rows.push(b'\n');
            if rows.len() > MAX_BYTES { return Err(Stop::Limit); }
        }
        let payload = *blake3::hash(&rows).as_bytes();
        let hash = digest(&("harw.research.manifest.v1", SCHEMA, "closed-labels.v1",
            "harw.research.group.v1", scope, previous, revision, pins, payload))?;
        Ok((Head { revision, digest: hash }, rows))
    }

    pub(super) fn freeze(&mut self, owner: &impl Authority, expected: u64,
        parent: Option<Head>, mut members: Vec<Ref>) -> Result<Head>
    {
        let next = self.next(expected)?;
        if self.head != parent { return Err(Stop::Stale); }
        if members.is_empty() || members.len() > MAX_ROWS { return Err(Stop::Limit); }
        members.sort_unstable();
        if members.windows(2).any(|p| p[0] == p[1]) { return Err(Stop::Duplicate); }
        let revision = parent.map_or(0, |h| h.revision).checked_add(1).ok_or(Stop::Limit)?;
        let (head, bytes) = self.render(owner, &members, Step::Freeze, parent, revision)?;
        let payload = *blake3::hash(&bytes).as_bytes();
        self.history.insert(head.digest, Snapshot { previous: parent, members, payload });
        self.head = Some(head);
        self.version = next;
        Ok(head)
    }

    pub(super) fn stage(&mut self, owner: &impl Authority, expected: u64,
        head: Head, operation: Ref) -> Result<Digest>
    {
        let next = self.next(expected)?;
        if Some(head) != self.head || self.blocked.contains(&head.digest) { return Err(Stop::Stale); }
        if !operation.valid() || self.operations.contains(&operation) { return Err(Stop::Duplicate); }
        let snap = self.history.get(&head.digest).ok_or(Stop::Denied)?;
        let (rebuilt, bytes) = self.render(owner, &snap.members, Step::Stage, snap.previous, head.revision)?;
        let payload = *blake3::hash(&bytes).as_bytes();
        require(!bytes.is_empty() && rebuilt == head && payload == snap.payload)?;
        owner.allow_stage(self.scope()?, head, operation, bytes.len())?;
        self.operations.insert(operation);
        self.staged.insert(operation, (head, bytes));
        self.version = next;
        Ok(payload)
    }

    // Only the owner-side local Lab importer may borrow bytes. It must keep the
    // transaction open for the entire borrow. This is not a remote release.
    pub(super) fn local_jsonl(&self, owner: &impl Authority, operation: Ref) -> Result<&[u8]> {
        let (head, bytes) = self.staged.get(&operation).ok_or(Stop::Denied)?;
        require(Some(*head) == self.head && !self.blocked.contains(&head.digest))?;
        let snap = self.history.get(&head.digest).ok_or(Stop::Denied)?;
        let (current, actual) = self.render(owner, &snap.members, Step::Stage,
            snap.previous, head.revision)?;
        require(current == *head && actual == *bytes)?;
        owner.allow_stage(self.scope()?, *head, operation, bytes.len())?;
        Ok(bytes.as_slice())
    }

    // Withdrawal never requires a live collection grant. No optimistic client
    // version check can prevent it. Block every affected historical revision.
    pub(super) fn revoke(&mut self, owner: &impl Authority, user: Subject, through: u64)
        -> Result<()>
    {
        owner.allow_revoke(self.scope()?, user, through)?;
        require(through > 0)?;
        let next = self.next(self.version)?;
        let affected: BTreeSet<_> = self.owners.iter().filter_map(|(&id, &who)| {
            let row = self.rows.get(&id)?;
            (who == user && row.stamp.generation <= through).then_some(id)
        }).collect();
        self.withdrawn.push((user, through));
        for (hash, snapshot) in &self.history {
            if snapshot.members.iter().any(|id| affected.contains(id)) {
                self.blocked.insert(*hash);
                self.pending_erasure.insert(*hash);
            }
        }
        self.staged.retain(|_, (head, _)| !self.blocked.contains(&head.digest));
        for id in affected {
            self.owners.remove(&id);
            self.rows.remove(&id);
        }
        self.version = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
