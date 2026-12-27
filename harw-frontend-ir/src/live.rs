//! Live renderer projection dialect. The renderer owns all node IDs and source
//! digests. A plan captures no code, selector, URL, credentials or authorization.
//! No model ever chooses a target, a group or the document revision.
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role { Navigation, Menu, Button, Label, Heading, Prose, Footnote }

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DocumentRevision {
    pub surface: String,
    pub navigation: String,
    pub epoch: u64,
    pub revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Slot {
    pub id: u64,
    pub group: u64,
    pub role: Role,
    pub source_digest: [u8; 32],
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snapshot { pub document: DocumentRevision, pub slots: Vec<Slot> }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error { Identity, Coverage, Group, Value, Stale }

/// Opaque compiled projection. Does not retain plaintext source literals.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Plan { source: Snapshot, output_bytes:usize }
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LiteralPatch { pub slot: Slot, pub value: String }
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Patch { pub document: DocumentRevision, pub literals: Vec<LiteralPatch> }

pub fn lower(snapshot: Snapshot) -> Result<Plan, Error> { lower_bounded(snapshot,64,32768) }
/// Whole-document capture: independently bounded from the small legacy dialect.
pub fn lower_document(snapshot:Snapshot)->Result<Plan,Error> {lower_bounded(snapshot,512,256*1024)}
fn lower_bounded(snapshot: Snapshot,max_slots:usize,output_bytes:usize) -> Result<Plan, Error> {
    let d = &snapshot.document;
    if d.surface.is_empty() || d.surface.len() > 128 || d.navigation.is_empty()
        || d.navigation.len() > 128 || d.epoch == 0 || d.revision == 0
        || d.surface.chars().chain(d.navigation.chars()).any(char::is_control) {
        return Err(Error::Identity);
    }
    if !(1..=max_slots).contains(&snapshot.slots.len()) { return Err(Error::Coverage); }
    let mut previous = 0;
    let mut parent = 0;
    let mut role = None;
    let mut visited = BTreeSet::new();
    for slot in &snapshot.slots {
        if slot.id <= previous || slot.source_digest == [0; 32] { return Err(Error::Coverage); }
        if slot.group != parent {
            if slot.group != slot.id || !visited.insert(slot.group) { return Err(Error::Group); }
            parent = slot.group;
            role = Some(slot.role);
        } else if previous.checked_add(1) != Some(slot.id) || role != Some(slot.role)
            || !matches!(slot.role, Role::Heading | Role::Prose) { return Err(Error::Group); }
        previous = slot.id;
    }
    Ok(Plan { source: snapshot, output_bytes })
}

impl Plan {
    pub fn snapshot(&self) -> &Snapshot { &self.source }
    /// A compiler candidate, not an authority to affect native rendering. The
    /// caller must supply a fresh renderer snapshot to reject moved/changed
    /// targets and independently fence the user-approved DOM write.
    pub fn compile(&self, current: &Snapshot, ordered: Vec<String>) -> Result<Patch, Error> {
        if &self.source != current { return Err(Error::Stale); }
        if ordered.len() != self.source.slots.len() { return Err(Error::Coverage); }
        let mut bytes=0usize;
        let mut literals=Vec::with_capacity(ordered.len());
        for (slot,value) in self.source.slots.iter().copied().zip(ordered) {
            bytes=bytes.checked_add(value.len()).ok_or(Error::Value)?;
            if bytes>self.output_bytes || !super::safe(&value) || value.contains(['<','>']) { return Err(Error::Value); }
            literals.push(LiteralPatch {slot,value});
        }
        Ok(Patch { document: self.source.document.clone(), literals })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn slot(id:u64,group:u64,role:Role)->Slot {Slot{id,group,role,source_digest:[id as u8;32]}}
    fn sample()->Snapshot {Snapshot{document:DocumentRevision{surface:"tab".into(),navigation:"visit".into(),epoch:1,revision:2},slots:vec![slot(1,1,Role::Navigation),slot(2,2,Role::Heading),slot(3,3,Role::Prose),slot(4,3,Role::Prose)]}}
    #[test]
    fn live_render_roles_and_protected_inline_groups_survive_compilation() {
        let s=sample();let p=lower(s.clone()).unwrap();let patch=p.compile(&s,vec!["Start".into(),"Geschichte".into(),"Guten".into(),"Morgen".into()]).unwrap();
        assert_eq!(patch.document,s.document);assert_eq!(patch.literals.iter().map(|p|p.slot).collect::<Vec<_>>(),s.slots);
        assert_eq!(patch.literals[3].value,"Morgen");
    }
    #[test]
    fn stale_partial_reordered_or_executable_values_are_rejected() {
        let s=sample();let p=lower(s.clone()).unwrap();let v=vec!["A".into(),"B".into(),"C".into(),"D".into()];
        let mut changed=s.clone();changed.document.revision+=1;assert_eq!(p.compile(&changed,v.clone()),Err(Error::Stale));
        changed=s.clone();changed.slots[2].source_digest=[8;32];assert_eq!(p.compile(&changed,v.clone()),Err(Error::Stale));
        changed=s.clone();changed.slots.swap(0,1);assert_eq!(p.compile(&changed,v.clone()),Err(Error::Stale));
        assert_eq!(p.compile(&s,v[..3].to_vec()),Err(Error::Coverage));
        let mut invalid=v;invalid[1]="<script>".into();assert_eq!(p.compile(&s,invalid),Err(Error::Value));
    }
    #[test]
    fn unbound_parent_and_mixed_role_group_are_rejected() {
        let mut s=sample();s.slots[3].group=2;assert_eq!(lower(s),Err(Error::Group));
        let mut s=sample();s.slots[3].role=Role::Button;assert_eq!(lower(s),Err(Error::Group));
        let mut s=sample();s.slots[1].source_digest=[0;32];assert_eq!(lower(s),Err(Error::Coverage));
    }
}
