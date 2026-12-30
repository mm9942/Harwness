//! Byte-accounted, read-only source access through an already opened store.
//! This is an observation primitive, not a scope or authorization decision.
use crate::{RecordStore, StoreRecord, LOCKS_DIR, RECORDS_DIR};
use crate::fsops::{lock_name,record_name,validate_id};
use fs4::FileExt;
use harw_fsutil::{ensure_owned_directory, ensure_private_regular, entry_type_at,
    open_beneath, open_dir_at, same_file_at, OpenMode};
use std::{cell::Cell,fs::{File,Metadata}, io::{self,Read}, os::{fd::{AsFd,BorrowedFd},unix::fs::MetadataExt},
    path::Path};

const MAX_SOURCE_BYTES:u64=64*1024*1024;
const MAX_DOCUMENT_BYTES:u64=16*1024*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SourceReadRefusal { Denied, Budget, Changed, Invalid, Busy, Io }
use SourceReadRefusal as E;
type R<T>=Result<T,E>;

/// Cumulative successful read(2) payload bytes, including any oversize
/// sentinel actually consumed. A refusal retires the whole budget; no
/// refund or partial prefix. Metadata/syscall/JSON CPU costs are not bytes.
/// The owner supplies a live gate on EVERY access. A blocking filesystem
/// syscall itself cannot be preempted by this synchronous reader. Readers
/// borrow it immutably; only internal monotone Cell counters can change.
/// The non-Sync budget is local to one synchronous source window. A
/// borrower cannot reset or replace the actual policy-owned allocation.
///
/// ```compile_fail
/// use harw_job_store::bounded_source::SourceReadBudget;
/// fn replace(budget: &SourceReadBudget) {
///     if let Some(new) = SourceReadBudget::new(1024) {
///         *budget = new;
///     }
/// }
/// ```
pub struct SourceReadBudget {
    identity:std::sync::Arc<()>,
    remaining:Cell<u64>,
    used:Cell<u64>,
    failed:Cell<bool>,
}
impl SourceReadBudget {
    #[must_use]
    pub fn new(max_bytes:u64)->Option<Self> {
        (max_bytes>0 && max_bytes<=MAX_SOURCE_BYTES).then_some(Self{
            identity:std::sync::Arc::new(()),remaining:Cell::new(max_bytes),used:Cell::new(0),failed:Cell::new(false),
        })
    }
    /// Internal host continuity witness. A callback cannot replace the
    /// budget with a fresh allowance or report progress without charging
    /// this exact budget. This is not a proof of which source was read.
    pub fn mark(&self)->SourceReadBudgetMark {
        SourceReadBudgetMark{identity:std::sync::Arc::downgrade(&self.identity),
            used:self.used.get(),limit:self.used.get()+self.remaining.get()}
    }
    pub fn used_bytes(&self)->u64 { self.used.get() }
    pub fn remaining_bytes(&self)->u64 { self.remaining.get() }
    pub fn available(&self)->bool { !self.failed.get() }
    pub fn retire(&self) {self.failed.set(true);}
    pub fn check(&self,live:&mut dyn FnMut()->bool)->R<()> {
        if self.failed.get() || !live() || self.failed.get() {
            self.retire();return Err(E::Denied);
        }
        Ok(())
    }
    fn finish<T>(&self,result:R<T>)->R<T> {
        if result.is_err(){self.retire();}
        result
    }
    fn read_at(&self,dir:BorrowedFd<'_>,name:&Path,limit:u64,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        self.check(live)?;
        if limit>MAX_DOCUMENT_BYTES || self.remaining.get()==0 {return Err(E::Budget);}
        let mut file=match open_beneath(dir,name,OpenMode::read_only()) {
            Ok(file)=>file,
            Err(error) if error.kind()==io::ErrorKind::NotFound=>{
                if entry_type_at(dir,name).map_err(map_io)?.is_some(){return Err(E::Changed);}
                self.check(live)?;
                return Ok(None);
            }
            Err(error)=>return Err(map_io(error)),
        };
        let before=private(&file)?;
        // An EOF probe requires a byte of remaining allowance even when it
        // normally returns zero bytes. Never issue a read past the shared cap.
        if before.len()>limit || before.len()>=self.remaining.get() {return Err(E::Budget);}
        let mut bytes=Vec::new();
        let mut chunk=[0_u8;8192];
        loop {
            self.check(live)?;
            let document_remaining=limit.saturating_sub(bytes.len() as u64);
            let width=self.remaining.get().min(document_remaining+1).min(chunk.len() as u64) as usize;
            if width==0 {return Err(E::Budget);}
            let n=file.read(&mut chunk[..width]).map_err(map_io)?;
            self.remaining.set(self.remaining.get()-n as u64);
            self.used.set(self.used.get()+n as u64);
            if n==0 {break;}
            if n as u64>document_remaining {return Err(E::Budget);}
            bytes.extend_from_slice(&chunk[..n]);
        }
        let after=private(&file)?;
        if !same_version(&before,&after) || after.len()!=bytes.len() as u64
            || !same_file_at(dir,name,&file).map_err(map_io)? {
            return Err(E::Changed);
        }
        self.check(live)?;
        Ok(Some(bytes))
    }
    fn read_in(&self,root:BorrowedFd<'_>,kind:&str,name:&Path,limit:u64,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        self.check(live)?;
        if limit>MAX_DOCUMENT_BYTES || self.remaining.get()==0{return Err(E::Budget);}
        let path=Path::new(kind);
        let dir=match open_dir_at(root,path){
            Ok(dir)=>dir,
            Err(error) if error.kind()==io::ErrorKind::NotFound=>{
                if entry_type_at(root,path).map_err(map_io)?.is_some(){return Err(E::Changed);}
                self.check(live)?;
                return Ok(None);
            }
            Err(error)=>return Err(map_io(error)),
        };
        ensure_owned_directory(&dir).map_err(|_|E::Denied)?;
        let bytes=self.read_at(dir.as_fd(),name,limit,live)?;
        if !same_file_at(root,path,&dir).map_err(map_io)? {return Err(E::Changed);}
        self.check(live)?;
        Ok(bytes)
    }
}
pub struct SourceReadBudgetMark {
    identity:std::sync::Weak<()>,
    used:u64,
    limit:u64,
}
impl SourceReadBudgetMark {
    /// True only when the exact original budget remains usable and has
    /// actually charged additional I/O since the mark.
    pub fn advanced(&self,budget:&SourceReadBudget)->bool {
        self.same_budget(budget) && budget.used.get()>self.used
    }
    /// Same original allocation, no reset or retirement.
    pub fn same_budget(&self,budget:&SourceReadBudget)->bool{
        self.identity.upgrade().is_some_and(|id|std::sync::Arc::ptr_eq(&id,&budget.identity))
            && budget.available() && budget.used.get()>=self.used
            && budget.used.get()+budget.remaining.get()==self.limit
    }
}
fn private(file:&File)->R<Metadata>{
    ensure_private_regular(file).map_err(|_|E::Denied)?;
    let meta=file.metadata().map_err(map_io)?;
    if meta.nlink()!=1 {return Err(E::Denied);}
    Ok(meta)
}
fn same_version(a:&Metadata,b:&Metadata)->bool {
    (a.dev(),a.ino(),a.len(),a.mode(),a.uid(),a.nlink(),a.mtime(),a.mtime_nsec(),a.ctime(),a.ctime_nsec())
        ==(b.dev(),b.ino(),b.len(),b.mode(),b.uid(),b.nlink(),b.mtime(),b.mtime_nsec(),b.ctime(),b.ctime_nsec())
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
        budget.finish(acquire)
    }

    /// Missing is distinct from malformed, refused, or exhausted.
    /// No quarantine, writes, directory creation, or ambient reopen.
    pub fn read_bounded_record(&self,id:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Rc>> {
        let read=(||{
            let id=validate_id(id).map_err(|_|E::Invalid)?;
            let name=record_name(id);
            let Some(bytes)=budget.read_in(self.root_dir().as_fd(),RECORDS_DIR,Path::new(&name),limit,live)?
                else {return Ok(None);};
            let record:Rc=serde_json::from_slice(&bytes).map_err(|_|E::Invalid)?;
            if record.record_id()!=id {return Err(E::Invalid);}
            budget.check(live)?;
            Ok(Some(record))
        })();
        budget.finish(read)
    }
    pub fn read_bounded_sidecar(&self,kind:&str,id:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        let read=(||{
            let kind=validate_id(kind).map_err(|_|E::Invalid)?;
            if kind==RECORDS_DIR || kind==LOCKS_DIR{return Err(E::Invalid);}
            let name=record_name(validate_id(id).map_err(|_|E::Invalid)?);
            budget.read_in(self.root_dir().as_fd(),kind,Path::new(&name),limit,live)
        })();
        budget.finish(read)
    }
    pub fn read_bounded_control(&self,name:&str,limit:u64,budget:&SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        let read=(|| {
            let name=record_name(validate_id(name).map_err(|_|E::Invalid)?);
            budget.read_at(self.root_dir().as_fd(),Path::new(&name),limit,live)
        })();
        budget.finish(read)
    }
}
