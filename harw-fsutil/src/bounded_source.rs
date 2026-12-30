//! Common monotone byte allowance for descriptor-relative source observations.
//! A budget is not authority: the trusted owner supplies and checks the scope
//! and all required locks. No ambient path, recovery, write or renewal.
use crate::{ensure_private_regular,entry_type_at,open_beneath,same_file_at,OpenMode};
use std::{cell::Cell,fs::{File,Metadata},io::{self,Read},
    os::{fd::BorrowedFd,unix::fs::MetadataExt},path::Path};

const MAX_SOURCE_BYTES:u64=64*1024*1024;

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
/// use harw_fsutil::bounded_source::SourceReadBudget;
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
    /// Read one private regular file from an already-held descriptor.
    /// Both the document limit and independent local cumulative allowance
    /// apply before each syscall. Only actual consumed bytes are charged.
    /// A refusal retires the original shared budget, including local refusal.
    pub fn read_at(&self,dir:BorrowedFd<'_>,name:&Path,limit:u64,local_remaining:u64,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        let result=self.read_at_inner(dir,name,limit,local_remaining,live);
        self.finish(result)
    }
    fn read_at_inner(&self,dir:BorrowedFd<'_>,name:&Path,limit:u64,mut local_remaining:u64,
        live:&mut dyn FnMut()->bool)->R<Option<Vec<u8>>> {
        self.check(live)?;
        if limit>MAX_SOURCE_BYTES || local_remaining==0 || self.remaining.get()==0 {return Err(E::Budget);}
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
        if before.len()>limit || before.len()>=self.remaining.get().min(local_remaining) {return Err(E::Budget);}
        let mut bytes=Vec::new();
        let mut chunk=[0_u8;8192];
        loop {
            self.check(live)?;
            let document_remaining=limit.saturating_sub(bytes.len() as u64);
            let width=self.remaining.get().min(local_remaining).min(document_remaining+1).min(chunk.len() as u64) as usize;
            if width==0 {return Err(E::Budget);}
            let n=file.read(&mut chunk[..width]).map_err(map_io)?;
            self.remaining.set(self.remaining.get()-n as u64);
            local_remaining-=n as u64;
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
