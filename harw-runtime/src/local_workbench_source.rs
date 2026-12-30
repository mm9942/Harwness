//! Descriptor custody for an independently admitted original-session
//! Workbench density source. This helper is not a permission grant, and
//! no default caller or model is installed here. The selected response
//! revision is necessary but does not authorize full self-only source rows.

use std::{fs::File,io::{Read,Seek,SeekFrom},
    os::{fd::AsFd,unix::fs::MetadataExt},path::{Component,Path,PathBuf}};
use harw_fsutil::{OpenMode,ensure_owned_directory,ensure_private_regular,entry_type_at,
    open_beneath,open_dir_at,open_dir_nofollow,same_file_at};
use harw_knowledge::{AgentId,OriginProjectId};
use harw_knowledge::workbench::{WorkbenchScope,density_projection::{
    WorkbenchDensitySelector,WorkbenchDensitySnapshot,WorkbenchDensityError,
    project_admitted_session,validate_selector}};
use harw_types::ContentDigest;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum WorkbenchCustodyError {
    Denied,Unavailable,Changed,BudgetExceeded,Projection(WorkbenchDensityError),
}
type Result<T>=std::result::Result<T,WorkbenchCustodyError>;

pub(crate) struct WorkbenchSourceSelection {
    pub(crate) session:String,
    pub(crate) project:OriginProjectId,
    pub(crate) manifest_author:AgentId,
    pub(crate) hypotheses_author:AgentId,
    pub(crate) max_rows:u16,
    pub(crate) max_bytes_per_file:usize,
    /// Exact unique selected output revision of original accepted round.
    pub(crate) accepted:ContentDigest,
}
impl WorkbenchSourceSelection {
    fn selector(&self)->WorkbenchDensitySelector<'_> {
        WorkbenchDensitySelector { session:&self.session,project:&self.project,
            manifest_author:&self.manifest_author,hypotheses_author:&self.hypotheses_author,
            max_rows:self.max_rows,max_bytes_per_file:self.max_bytes_per_file }
    }
}

pub(crate) struct LocalWorkbenchCustody {
    anchor:File,relative:PathBuf,root:File,selection:WorkbenchSourceSelection,
}

fn io_error(error:std::io::Error)->WorkbenchCustodyError {
    if error.kind()==std::io::ErrorKind::PermissionDenied { WorkbenchCustodyError::Denied }
    else { WorkbenchCustodyError::Unavailable }
}
fn guard(live:&mut impl FnMut()->bool)->Result<()> {
    if live() { Ok(()) } else { Err(WorkbenchCustodyError::Denied) }
}
fn identity(file:&File)->Result<(u64,u64)> {
    let m=file.metadata().map_err(io_error)?; Ok((m.dev(),m.ino()))
}
fn owned_dir(file:&File)->Result<()> { ensure_owned_directory(file).map_err(io_error) }
fn private_file(file:&File)->Result<()> {
    ensure_private_regular(file).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.nlink()!=1 { return Err(WorkbenchCustodyError::Denied); }
    Ok(())
}
fn exact_child(parent:&File,name:&Path,child:Option<&File>)->Result<()> {
    let current=match child {
        Some(file)=>same_file_at(parent.as_fd(),name,file).map_err(io_error)?,
        None=>entry_type_at(parent.as_fd(),name).map_err(io_error)?.is_none(),
    };
    if current { Ok(()) } else { Err(WorkbenchCustodyError::Changed) }
}
fn open_optional_dir(parent:&File,name:&Path)->Result<Option<File>> {
    match open_dir_at(parent.as_fd(),name) {
        Ok(dir)=>{owned_dir(&dir)?; Ok(Some(dir))}
        Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{
            exact_child(parent,name,None)?;Ok(None)
        }
        Err(error)=>Err(io_error(error)),
    }
}
fn open_optional_file(parent:&File,name:&Path)->Result<Option<File>> {
    match open_beneath(parent.as_fd(),name,OpenMode::read_only()) {
        Ok(file)=>{private_file(&file)?;Ok(Some(file))}
        Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{
            exact_child(parent,name,None)?;Ok(None)
        }
        Err(error)=>Err(io_error(error)),
    }
}
fn bounded_read(file:Option<&mut File>,limit:usize,live:&mut impl FnMut()->bool)->Result<Option<Vec<u8>>> {
    guard(live)?;
    let Some(file)=file else { return Ok(None); };
    private_file(file)?;
    if file.metadata().map_err(io_error)?.len()>limit as u64 { return Err(WorkbenchCustodyError::BudgetExceeded); }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut buffer=Vec::new();let mut chunk=[0_u8;8192];
    loop {
        guard(live)?;
        let width=(limit.saturating_sub(buffer.len())+1).min(chunk.len());
        let count=file.read(&mut chunk[..width]).map_err(io_error)?;
        if count==0 { break; }
        if buffer.len()+count>limit { return Err(WorkbenchCustodyError::BudgetExceeded); }
        buffer.extend_from_slice(&chunk[..count]);
    }
    private_file(file)?;
    guard(live)?;
    Ok(Some(buffer))
}

impl LocalWorkbenchCustody {
    /// Only a live original-session owner with an independent full-source
    /// grant may pin this path. The callback must recheck that owner and
    /// original accepted ticket, not merely compare session strings.
    pub(crate) fn pin(root:&Path,selection:WorkbenchSourceSelection,
        mut live:impl FnMut()->bool)->Result<Self> {
        guard(&mut live)?;
        validate_selector(&selection.selector()).map_err(WorkbenchCustodyError::Projection)?;
        if selection.accepted.as_bytes()==&[0;32] { return Err(WorkbenchCustodyError::Denied); }
        let relative=root.strip_prefix("/").map_err(|_|WorkbenchCustodyError::Denied)?;
        if relative.as_os_str().is_empty() || relative.components().any(|c|!matches!(c,Component::Normal(_))) {
            return Err(WorkbenchCustodyError::Denied);
        }
        let anchor=File::from(open_dir_nofollow(Path::new("/")).map_err(io_error)?);
        guard(&mut live)?;
        let opened=open_beneath(anchor.as_fd(),relative,OpenMode::read_only()).map_err(io_error)?;
        owned_dir(&opened)?;
        let custody=Self {anchor,relative:relative.to_owned(),root:opened,selection};
        custody.current_root(&mut live)?;
        Ok(custody)
    }
    fn current_root(&self,live:&mut impl FnMut()->bool)->Result<()> {
        guard(live)?;
        let current=open_beneath(self.anchor.as_fd(),&self.relative,OpenMode::read_only()).map_err(io_error)?;
        owned_dir(&current)?;owned_dir(&self.root)?;
        if identity(&current)?!=identity(&self.root)? { return Err(WorkbenchCustodyError::Changed); }
        guard(live)
    }

    /// The only opened data files are the exact manifest and hypotheses.
    /// No NOTES, referenced paths, directory enumeration, legacy project
    /// scopes or external provider calls. Both missing and present file
    /// identities are checked before and after bounded exact readback.
    pub(crate) fn read(&self,mut live:impl FnMut()->bool)->Result<WorkbenchDensitySnapshot> {
        self.current_root(&mut live)?;
        let wb_name=Path::new("workbench");
        let wb=open_dir_at(self.root.as_fd(),wb_name).map_err(io_error)?;
        owned_dir(&wb)?;guard(&mut live)?;
        let component=WorkbenchScope::Session(self.selection.session.clone()).path_component();
        let session_name=Path::new(&component);
        let session=open_dir_at(wb.as_fd(),session_name).map_err(io_error)?;
        owned_dir(&session)?;guard(&mut live)?;
        let pinned_name=Path::new("pinned");
        let pinned=open_optional_dir(&session,pinned_name)?;
        let manifest_name=Path::new("MANIFEST.md");
        let hyp_name=Path::new("hypotheses.md");
        let ancestry=|live:&mut _|->Result<()> {
            self.current_root(live)?;owned_dir(&wb)?;owned_dir(&session)?;
            exact_child(&self.root,wb_name,Some(&wb))?;
            exact_child(&wb,session_name,Some(&session))?;
            if let Some(dir)=&pinned { owned_dir(dir)?; }
            exact_child(&session,pinned_name,pinned.as_ref())?;
            guard(live)
        };
        ancestry(&mut live)?;
        let mut manifest=match &pinned {
            Some(dir)=>open_optional_file(dir,manifest_name)?,
            None=>None,
        };
        guard(&mut live)?;
        let mut hypotheses=open_optional_file(&session,hyp_name)?;
        let limit=self.selection.max_bytes_per_file;
        let md_bytes=bounded_read(manifest.as_mut(),limit,&mut live)?;
        let hyp_bytes=bounded_read(hypotheses.as_mut(),limit,&mut live)?;
        let result=project_admitted_session(&self.selection.selector(),md_bytes.as_deref(),hyp_bytes.as_deref())
            .map_err(WorkbenchCustodyError::Projection)?;
        if result.revision()!=self.selection.accepted { return Err(WorkbenchCustodyError::Changed); }
        ancestry(&mut live)?;
        if let Some(dir)=&pinned { exact_child(dir,manifest_name,manifest.as_ref())?; }
        exact_child(&session,hyp_name,hypotheses.as_ref())?;
        if bounded_read(manifest.as_mut(),limit,&mut live)?!=md_bytes
            || bounded_read(hypotheses.as_mut(),limit,&mut live)?!=hyp_bytes {
            return Err(WorkbenchCustodyError::Changed);
        }
        if let Some(file)=&manifest { private_file(file)?; }
        if let Some(file)=&hypotheses { private_file(file)?; }
        if let Some(dir)=&pinned { exact_child(dir,manifest_name,manifest.as_ref())?; }
        exact_child(&session,hyp_name,hypotheses.as_ref())?;
        ancestry(&mut live)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError,TestResult,ctx};
    use harw_knowledge::{KnowledgeStore,KnowledgeOrigin,workbench};
    use std::{fs,os::unix::fs::symlink};
    #[test]
    fn exact_selected_revision_and_private_descriptor_source()->TestResult {
        let nonce=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("clock"))?.as_nanos();
        let root=std::env::temp_dir().canonicalize()?.join(format!("wb-custody-{}-{nonce}",std::process::id()));
        fs::create_dir(&root)?;
        let project=OriginProjectId::parse(&"a".repeat(32)).ok_or(TestError::Missing("project"))?;
        let store=KnowledgeStore::new(&root).with_write_origin(KnowledgeOrigin::Project(project.clone()));
        let scope=WorkbenchScope::Session("fixture-session".into());
        let author=AgentId::new("model@fixture-session");
        let at="2026-12-29T00:00:00Z".parse().map_err(ctx("timestamp"))?;
        workbench::add_hypothesis(&store,&scope,&author,"synthetic",at).map_err(ctx("hypothesis"))?;
        let accepted=workbench::read_context_snapshot(&store,&scope).map_err(ctx("snapshot"))?.revision();
        let custody=LocalWorkbenchCustody::pin(&root,WorkbenchSourceSelection {
            session:"fixture-session".into(),project,manifest_author:author.clone(),hypotheses_author:author.clone(),
            max_rows:8,max_bytes_per_file:65536,accepted,
        },||true).map_err(|e|TestError::Unexpected(format!("{e:?}")))?;
        let first=custody.read(||true).map_err(|e|TestError::Unexpected(format!("{e:?}")))?;
        assert_eq!(first.features().presence(),&[false,true]);
        assert_eq!(first.features().hypothesis_states(),&[1,0,0]);
        assert!(matches!(custody.read(||false),Err(WorkbenchCustodyError::Denied)));
        let file=store.workbench_dir(&scope.path_component()).join("hypotheses.md");
        let old=root.join("old-hypotheses");
        fs::rename(&file,&old)?;symlink(&old,&file)?;
        assert!(custody.read(||true).is_err());
        fs::remove_file(&file)?;fs::rename(&old,&file)?;
        workbench::confirm(&store,&scope,&author,"#1",at).map_err(ctx("confirm"))?;
        assert!(matches!(custody.read(||true),Err(WorkbenchCustodyError::Changed)));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
