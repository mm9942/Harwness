//! Pure bounded projection of precisely the original session Workbench
//! context (manifest and hypotheses). No NOTES, legacy project scope,
//! referenced file, file preview, text, absolute time, or identifier can
//! be encoded. A SelfOnly source MUST be admitted by its original active
//! session owner; this parser does not grant another agent access.

use super::{WorkbenchScope,WorkbenchContextSnapshot,MAX_LINE_BYTES,SCOPE_KEY,PINNED_AT_KEY,
    HypothesisStatus,parse_manifest,render_manifest,parse_hypotheses,render_hypotheses,
    attach_pin_times,validate_pin_path,single_line};
use crate::{AgentId,VisibilityScope,KnowledgeOrigin,OriginProjectId};
use crate::artifact::Frontmatter;
use crate::store::split_frontmatter;
use harw_types::ContentDigest;
use std::collections::BTreeSet;

pub const MAX_WORKBENCH_DENSITY_BYTES:usize=1_048_576;
pub const MAX_WORKBENCH_DENSITY_FRONTMATTER:usize=262_144;
pub const MAX_WORKBENCH_DENSITY_ROWS:u16=256;

/// Host-only exact source selector. The independent entitlement must bind
/// the original session, its actual source revision, policy, reader and
/// product before opening either file. Author is recorded ownership metadata,
/// not a claim that every mutable row was written by that identity.
#[derive(Clone,Copy)]
pub struct WorkbenchDensitySelector<'a> {
    pub session:&'a str,
    pub project:&'a OriginProjectId,
    pub manifest_author:&'a AgentId,
    pub hypotheses_author:&'a AgentId,
    pub max_rows:u16,
    pub max_bytes_per_file:usize,
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum WorkbenchDensityError { InvalidSelector,Unavailable,Denied,BudgetExceeded,Inconsistent }

/// Counts of recorded information, not file existence, knowledge truth,
/// confirmed evidence, or inferred quality. Presence masks differentiate
/// missing source files from a present file with no rows. A known pin
/// timestamp may be present, but none of its value leaves this boundary.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct WorkbenchDensityFeatures {
    presence:[bool;2],
    pins:u16,
    annotated_pins:u16,
    timed_pins:u16,
    untimed_pins:u16,
    hypothesis_states:[u16;3],
}
impl WorkbenchDensityFeatures {
    pub const fn presence(&self)->&[bool;2] { &self.presence }
    pub const fn pins(&self)->u16 { self.pins }
    pub const fn annotated_pins(&self)->u16 { self.annotated_pins }
    pub const fn timed_pins(&self)->u16 { self.timed_pins }
    pub const fn untimed_pins(&self)->u16 { self.untimed_pins }
    /// Exact recorded state order: testing, confirmed, rejected. These
    /// are Workbench author dispositions, not a model's evidence verdict.
    pub const fn hypothesis_states(&self)->&[u16;3] { &self.hypothesis_states }
}

/// Exact source revision remains on the host. A native input can only use
/// the separate anonymous feature value after independent source admission.
pub struct WorkbenchDensitySnapshot {
    revision:ContentDigest,
    features:WorkbenchDensityFeatures,
}
impl WorkbenchDensitySnapshot {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn features(&self)->&WorkbenchDensityFeatures { &self.features }
}

pub fn validate_selector(selector:&WorkbenchDensitySelector<'_>)->Result<(),WorkbenchDensityError> {
    if WorkbenchScope::Session(selector.session.to_owned()).validate().is_err()
        || selector.session.len()>200
        || [selector.manifest_author,selector.hypotheses_author].iter().any(|author|
            author.as_str().trim().is_empty() || author.as_str().len()>256 || author.as_str().chars().any(char::is_control))
        || !(1..=MAX_WORKBENCH_DENSITY_ROWS).contains(&selector.max_rows)
        || !(1..=MAX_WORKBENCH_DENSITY_BYTES).contains(&selector.max_bytes_per_file) {
        return Err(WorkbenchDensityError::InvalidSelector);
    }
    Ok(())
}

fn checked_file<'a>(selector:&WorkbenchDensitySelector<'_>,bytes:&'a [u8],
    author:&AgentId)->Result<(Frontmatter,&'a str),WorkbenchDensityError> {
    use WorkbenchDensityError as E;
    if bytes.len()>selector.max_bytes_per_file { return Err(E::BudgetExceeded); }
    let raw=std::str::from_utf8(bytes).map_err(|_|E::Inconsistent)?;
    let (yaml,body)=split_frontmatter(raw).map_err(|_|E::Inconsistent)?;
    if yaml.len()>MAX_WORKBENCH_DENSITY_FRONTMATTER { return Err(E::BudgetExceeded); }
    let front:Frontmatter=serde_norway::from_str(yaml).map_err(|_|E::Inconsistent)?;
    if front.visibility!=VisibilityScope::SelfOnly || &front.author_agent_id!=author
        || front.origin()!=KnowledgeOrigin::Project(selector.project.clone()) {
        return Err(E::Denied);
    }
    let scope=WorkbenchScope::Session(selector.session.to_owned()).path_component();
    if front.extra.get(SCOPE_KEY).and_then(serde_json::Value::as_str)!=Some(scope.as_str()) {
        return Err(E::Denied);
    }
    // Bound row allocation before the existing tolerant parsers run.
    if body.lines().count()>usize::from(selector.max_rows) { return Err(E::BudgetExceeded); }
    Ok((front,body))
}

/// Validate exact canonical writer bodies and source labels before emitting
/// anonymous counts. Neither a pure selector nor an exact digest grants
/// access. The caller must read only the original admitted session via
/// bounded descriptors and verify both byte streams again before use.
pub fn project_admitted_session(selector:&WorkbenchDensitySelector<'_>,
    manifest:Option<&[u8]>,hypotheses:Option<&[u8]>)
    ->Result<WorkbenchDensitySnapshot,WorkbenchDensityError> {
    use WorkbenchDensityError as E;
    validate_selector(selector)?;
    if manifest.is_none() && hypotheses.is_none() { return Err(E::Unavailable); }
    let mut features=WorkbenchDensityFeatures {
        presence:[manifest.is_some(),hypotheses.is_some()],pins:0,annotated_pins:0,
        timed_pins:0,untimed_pins:0,hypothesis_states:[0;3],
    };
    if let Some(raw)=manifest {
        let (front,body)=checked_file(selector,raw,selector.manifest_author)?;
        let mut pins=parse_manifest(body);
        if render_manifest(&pins)!=body { return Err(E::Inconsistent); }
        let mut seen=BTreeSet::new();
        for entry in &pins {
            if validate_pin_path(&entry.absolute_path).is_err()
                || single_line(&entry.note,true).ok().as_deref()!=Some(entry.note.as_str())
                || !seen.insert(entry.absolute_path.as_str()) { return Err(E::Inconsistent); }
        }
        // A missing time is an unknown value, not zero. Invalid labels and
        // stale times for unrepresented paths are refused, not guessed.
        if let Some(value)=front.extra.get(PINNED_AT_KEY) {
            let times=value.as_object().ok_or(E::Inconsistent)?;
            if times.iter().any(|(path,at)|!seen.contains(path.as_str())
                || at.as_str().and_then(|raw|raw.parse::<jiff::Timestamp>().ok()).is_none()) {
                return Err(E::Inconsistent);
            }
        }
        drop(seen);
        attach_pin_times(&mut pins,&front);
        features.pins=u16::try_from(pins.len()).map_err(|_|E::BudgetExceeded)?;
        features.annotated_pins=u16::try_from(pins.iter().filter(|pin|!pin.note.is_empty()).count()).map_err(|_|E::BudgetExceeded)?;
        features.timed_pins=u16::try_from(pins.iter().filter(|pin|pin.pinned_at.is_some()).count()).map_err(|_|E::BudgetExceeded)?;
        features.untimed_pins=features.pins-features.timed_pins;
    }
    if let Some(raw)=hypotheses {
        let (_,body)=checked_file(selector,raw,selector.hypotheses_author)?;
        let rows=parse_hypotheses(body);
        if render_hypotheses(&rows)!=body { return Err(E::Inconsistent); }
        for hyp in rows {
            if hyp.text.len()>MAX_LINE_BYTES || single_line(&hyp.text,false).ok().as_deref()!=Some(hyp.text.as_str()) {
                return Err(E::Inconsistent);
            }
            let index=match hyp.status { HypothesisStatus::Testing=>0,HypothesisStatus::Confirmed=>1,HypothesisStatus::Rejected=>2 };
            features.hypothesis_states[index]+=1;
        }
    }
    if u32::from(features.pins)+features.hypothesis_states.iter().map(|&n|u32::from(n)).sum::<u32>()
        >u32::from(selector.max_rows) { return Err(E::BudgetExceeded); }
    // Preserve the exact existing automatic context revision; the host
    // must independently check the actual selected output witness. No
    // changed or differently ordered streams can claim that revision.
    let text=|raw:Option<&[u8]>|raw.map(|bytes|std::str::from_utf8(bytes).map(str::to_owned))
        .transpose().map_err(|_|E::Inconsistent);
    let revision=WorkbenchContextSnapshot { manifest:text(manifest)?,hypotheses:text(hypotheses)? }.revision();
    Ok(WorkbenchDensitySnapshot {revision,features})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KnowledgeStore,workbench};
    use crate::store::{parse_frontmatter,render_frontmatter};
    use crate::test_support::{ctx,TestError,TestResult};

    #[test]
    fn actual_writer_revision_and_recorded_dispositions_without_notes()->TestResult {
        let nonce=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("clock"))?.as_nanos();
        let root=std::env::temp_dir().join(format!("workbench-density-{}-{nonce}",std::process::id()));
        std::fs::create_dir_all(&root)?;
        let project=OriginProjectId::parse(&"a".repeat(32)).ok_or(TestError::Missing("project"))?;
        let store=KnowledgeStore::new(&root).with_write_origin(KnowledgeOrigin::Project(project.clone()));
        let scope=WorkbenchScope::Session("session-fixture".into());
        let author=AgentId::new("model@session-fixture");
        let at:jiff::Timestamp="2026-12-29T00:00:00Z".parse()?;
        let path=root.join("synthetic-nonexistent-pin").to_string_lossy().into_owned();
        assert!(workbench::pin(&store,&scope,&author,&path,"synthetic pin note",at)?);
        for text in ["fixture one","fixture two","fixture three"] {
            workbench::add_hypothesis(&store,&scope,&author,text,at)?;
        }
        workbench::confirm(&store,&scope,&author,"#2",at)?;
        workbench::reject(&store,&scope,&author,"#3",at)?;
        workbench::append_note(&store,&scope,&author,"SYNTHETIC_NOTE_NOT_A_SOURCE",at)?;
        let dir=store.workbench_dir(&scope.path_component());
        let manifest=std::fs::read(dir.join("pinned/MANIFEST.md"))?;
        let hypotheses=std::fs::read(dir.join("hypotheses.md"))?;
        let selector=WorkbenchDensitySelector { session:"session-fixture",project:&project,
            manifest_author:&author,hypotheses_author:&author,max_rows:8,max_bytes_per_file:65536 };
        let observed=project_admitted_session(&selector,Some(&manifest),Some(&hypotheses))
            .map_err(|why|TestError::Unexpected(format!("{why:?}")))?;
        assert_eq!(observed.revision(),workbench::read_context_snapshot(&store,&scope)?.revision());
        let f=observed.features();
        assert_eq!(f.presence(),&[true,true]);
        assert_eq!((f.pins(),f.annotated_pins(),f.timed_pins(),f.untimed_pins()),(1,1,1,0));
        assert_eq!(f.hypothesis_states(),&[1,1,1]);
        // A notes-only change does not change this exact context projection.
        workbench::append_note(&store,&scope,&author,"another synthetic note",at)?;
        assert_eq!(observed.revision(),workbench::read_context_snapshot(&store,&scope)?.revision());
        let other=OriginProjectId::parse(&"b".repeat(32)).ok_or(TestError::Missing("other origin"))?;
        let foreign=WorkbenchDensitySelector {project:&other,..selector};
        assert!(matches!(project_admitted_session(&foreign,Some(&manifest),Some(&hypotheses)),Err(WorkbenchDensityError::Denied)));
        let wrong=WorkbenchDensitySelector {session:"different-session",..selector};
        assert!(matches!(project_admitted_session(&wrong,Some(&manifest),Some(&hypotheses)),Err(WorkbenchDensityError::Denied)));
        let wrong_author=AgentId::new("different-author");
        let wrong=WorkbenchDensitySelector {manifest_author:&wrong_author,..selector};
        assert!(matches!(project_admitted_session(&wrong,Some(&manifest),Some(&hypotheses)),Err(WorkbenchDensityError::Denied)));
        let tiny=WorkbenchDensitySelector {max_rows:3,..selector};
        assert!(matches!(project_admitted_session(&tiny,Some(&manifest),Some(&hypotheses)),Err(WorkbenchDensityError::BudgetExceeded)));

        let (mut front,body)=parse_frontmatter(std::str::from_utf8(&manifest).map_err(ctx("utf8"))?)?;
        front.extra.remove(PINNED_AT_KEY);
        let no_time=render_frontmatter(&front,&body)?;
        let known=project_admitted_session(&selector,Some(no_time.as_bytes()),None)
            .map_err(|why|TestError::Unexpected(format!("{why:?}")))?;
        assert_eq!(known.features().presence(),&[true,false]);
        assert_eq!((known.features().timed_pins(),known.features().untimed_pins()),(0,1));
        assert_ne!(observed.revision(),known.revision());
        front.visibility=VisibilityScope::OperatorOnly;
        let denied=render_frontmatter(&front,&body)?;
        assert!(matches!(project_admitted_session(&selector,Some(denied.as_bytes()),None),Err(WorkbenchDensityError::Denied)));
        assert!(matches!(project_admitted_session(&selector,None,None),Err(WorkbenchDensityError::Unavailable)));
        assert!(matches!(project_admitted_session(&selector,Some(&manifest),Some(b"not canonical")),Err(WorkbenchDensityError::Inconsistent)));

        // A present, empty manifest is different from a missing manifest.
        assert!(workbench::unpin(&store,&scope,&author,&path,at)?);
        let empty=std::fs::read(dir.join("pinned/MANIFEST.md"))?;
        let empty=project_admitted_session(&selector,Some(&empty),None)
            .map_err(|why|TestError::Unexpected(format!("{why:?}")))?;
        assert_eq!(empty.features().pins(),0);
        assert_eq!(empty.features().presence(),&[true,false]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [dir.join("pinned/MANIFEST.md"),dir.join("hypotheses.md"),dir.join("NOTES.md")] {
                assert_eq!(std::fs::metadata(path)?.permissions().mode()&0o077,0);
            }
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
