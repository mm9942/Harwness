//! Byte-accounted, read-only source access through an already opened store.
//! This is an observation primitive, not a scope or authorization decision.
use crate::{RecordStore, StoreRecord, LOCKS_DIR, RECORDS_DIR};
use crate::fsops::{lock_name,record_name,validate_id};
use fs4::FileExt;
use harw_fsutil::{ensure_owned_directory, entry_type_at,
    open_beneath, open_dir_at, same_file_at, OpenMode};
use std::{fs::File, io, os::{fd::{AsFd,BorrowedFd},unix::fs::MetadataExt},
    path::Path};

pub use harw_fsutil::bounded_source::{SourceReadBudget,SourceReadBudgetMark,SourceReadRefusal};
const MAX_DOCUMENT_BYTES:u64=16*1024*1024;
use SourceReadRefusal as E;
type R<T>=Result<T,E>;

fn finish<T>(budget:&SourceReadBudget,result:R<T>)->R<T>{
    if result.is_err(){budget.retire();}
    result
}
fn read_in(budget:&SourceReadBudget,root:BorrowedFd<'_>,kind:&str,name:&Path,limit:u64,
    live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
    budget.check(live)?;
    if limit>MAX_DOCUMENT_BYTES || budget.remaining_bytes()==0{return Err(E::Budget);}
    let path=Path::new(kind);
    let dir=match open_dir_at(root,path){
        Ok(dir)=>dir,
        Err(error) if error.kind()==io::ErrorKind::NotFound=>{
            if entry_type_at(root,path).map_err(map_io)?.is_some(){return Err(E::Changed);}
            budget.check(live)?;
            return Ok(None);
        }
        Err(error)=>return Err(map_io(error)),
    };
    ensure_owned_directory(&dir).map_err(|_|E::Denied)?;
    let bytes=budget.read_at(dir.as_fd(),name,limit,budget.remaining_bytes(),live)?;
    if !same_file_at(root,path,&dir).map_err(map_io)? {return Err(E::Changed);}
    budget.check(live)?;
    Ok(bytes)
}
fn map_io(error:io::Error)->E {
    match error.kind(){
        io::ErrorKind::PermissionDenied=>E::Denied,
        io::ErrorKind::InvalidInput=>E::Invalid,
        io::ErrorKind::NotFound=>E::Changed,
        _=>E::Io,
    }
}
/// An existing per-ID shared reader lock. Never create lock files or
/// layout and never open a new ambient pathname. Existing writers take the
/// exclusive lock; independent attempt-sidecar writers still need readback.
/// This guard is intentionally tied to the borrowed physical store.
#[must_use]
pub struct SourceReadLock<'a> {
    root:BorrowedFd<'a>,
    dir:File,
    file:File,
    name:String,
}
impl SourceReadLock<'_> {
    pub fn current(&self)->bool {
        same_file_at(self.root,Path::new(LOCKS_DIR),&self.dir).ok()==Some(true)
            && same_file_at(self.dir.as_fd(),Path::new(&self.name),&self.file).ok()==Some(true)
            && lock_owned(&self.dir,&self.file).is_ok()
    }
}
impl Drop for SourceReadLock<'_> {
    fn drop(&mut self){let _=FileExt::unlock(&self.file);}
}
fn lock_owned(dir:&File,file:&File)->R<()> {
    ensure_owned_directory(dir).map_err(|_|E::Denied)?;
    let dir_meta=dir.metadata().map_err(map_io)?;
    let meta=file.metadata().map_err(map_io)?;
    // Legacy locks may be world-readable, but not writable to another
    // user or linked outside this store. They contain no source bytes.
    if !meta.is_file() || meta.uid()!=dir_meta.uid() || meta.nlink()!=1 || meta.mode()&0o022!=0 {
        return Err(E::Denied);
    }
    Ok(())
}
impl<Rc:StoreRecord> RecordStore<Rc> {
    /// Acquire an existing shared lock for a bounded source observation.
    /// No implicit creation, quarantine, renewal, or retry on contention.
    pub fn lock_existing_source<'a>(&'a self,id:&str,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<SourceReadLock<'a>> {
        let acquire=(||{
            budget.check(live)?;
            let id=validate_id(id).map_err(|_|E::Invalid)?;
            let root=self.root_dir().as_fd();
            let dir=open_dir_at(root,Path::new(LOCKS_DIR)).map_err(map_io)?;
            let name=lock_name(id);
            let file=open_beneath(dir.as_fd(),Path::new(&name),OpenMode::read_only()).map_err(map_io)?;
            lock_owned(&dir,&file)?;
            budget.check(live)?;
            match FileExt::try_lock_shared(&file){
                Ok(())=>{},
                Err(fs4::TryLockError::WouldBlock)=>return Err(E::Busy),
                Err(fs4::TryLockError::Error(error))=>return Err(map_io(error)),
            }
            let held=SourceReadLock{root,dir,file,name};
            if !held.current(){return Err(E::Changed);}
            budget.check(live)?;
            Ok(held)
        })();
        finish(budget,acquire)
    }

    /// Missing is distinct from malformed, refused, or exhausted.
    /// No quarantine, writes, directory creation, or ambient reopen.
    pub fn read_bounded_record(&self,id:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Rc>> {
        let read=(||{
            let id=validate_id(id).map_err(|_|E::Invalid)?;
            let name=record_name(id);
            let Some(bytes)=read_in(budget,self.root_dir().as_fd(),RECORDS_DIR,Path::new(&name),limit,live)?
                else {return Ok(None);};
            let record:Rc=serde_json::from_slice(&bytes).map_err(|_|E::Invalid)?;
            if record.record_id()!=id {return Err(E::Invalid);}
            budget.check(live)?;
            Ok(Some(record))
        })();
        finish(budget,read)
    }
    pub fn read_bounded_sidecar(&self,kind:&str,id:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        let read=(||{
            let kind=validate_id(kind).map_err(|_|E::Invalid)?;
            if kind==RECORDS_DIR || kind==LOCKS_DIR{return Err(E::Invalid);}
            let name=record_name(validate_id(id).map_err(|_|E::Invalid)?);
            read_in(budget,self.root_dir().as_fd(),kind,Path::new(&name),limit,live)
        })();
        finish(budget,read)
    }
    pub fn read_bounded_control(&self,name:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        let read=(|| {
            let name=record_name(validate_id(name).map_err(|_|E::Invalid)?);
            if limit>MAX_DOCUMENT_BYTES{return Err(E::Budget);}
            budget.read_at(self.root_dir().as_fd(),Path::new(&name),limit,budget.remaining_bytes(),live)
        })();
        finish(budget,read)
    }
}
