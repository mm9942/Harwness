//! Read-only custody of one exact local process job and its existing
//! coordinator attempt sidecars. No generic listing, recovery, quarantine,
//! lease mutation, raw model output, or ambient path access. The caller must
//! independently admit the current physical store and exact job scope.

use crate::FsJobRecordStore;
use fs4::FileExt;
use harw_fsutil::{EntryType,OpenMode,ensure_owned_directory,ensure_private_regular,entry_type_at,
    open_beneath,open_dir_at,same_file_at};
use harw_job_core::{JobKind,JobScope,StoredJob};
use std::{fs::File,io::{self,Read},os::{fd::AsFd,unix::fs::MetadataExt},path::Path};

const KIND:&str="attempts";
const MAX_SLOTS:u16=512;
const MAX_FILE_BYTES:u32=1024*1024;
const MAX_TOTAL_BYTES:u32=64*1024*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AttemptHistoryLimits {
    pub max_slots:u16,
    pub max_record_bytes:u32,
    pub max_attempt_bytes:u32,
    /// Entire source read including exact readback.
    pub max_total_bytes:u32,
}
impl AttemptHistoryLimits {
    pub const fn valid(self)->bool {
        self.max_slots>0 && self.max_slots<=MAX_SLOTS
            && self.max_record_bytes>0 && self.max_record_bytes<=MAX_FILE_BYTES
            && self.max_attempt_bytes>0 && self.max_attempt_bytes<=MAX_FILE_BYTES
            && self.max_total_bytes>0 && self.max_total_bytes<=MAX_TOTAL_BYTES
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum AttemptObservationRefusal { Denied,Busy,Stale,Missing,Inconsistent,Budget,Unavailable }
use AttemptObservationRefusal as E;
type R<T>=Result<T,E>;

/// One possible epoch/retry slot, not necessarily a real attempt: lease
/// fences advance on cancellation/reclaim and retry slots may never run.
/// Borrowed bytes are strictly local to the trusted projection callback.
pub struct AttemptSlot<'a> {
    pub epoch:u64,
    pub number:u32,
    pub bytes:Option<&'a [u8]>,
}
struct HeldSlot { epoch:u64,number:u32,name:String,bytes:Option<Vec<u8>> }

/// Host-only scoped input; no Serialize/Debug, authority or durable effect.
pub struct AttemptSidecars<'a> {
    directory_present:bool,
    custody:((u64,u64),(u64,u64),Option<(u64,u64)>),
    slots:&'a [HeldSlot],
}
impl AttemptSidecars<'_> {
    pub const fn directory_present(&self)->bool { self.directory_present }
    /// Original descriptor identities, for a host-only source commitment.
    /// Never a model feature or a replacement for scope/authorization.
    pub const fn custody(&self)->((u64,u64),(u64,u64),Option<(u64,u64)>) { self.custody }
    pub fn slots(&self)->impl Iterator<Item=AttemptSlot<'_>> {
        self.slots.iter().map(|slot|AttemptSlot {epoch:slot.epoch,number:slot.number,bytes:slot.bytes.as_deref()})
    }
}
struct SharedLock(File);
impl Drop for SharedLock {
    fn drop(&mut self) { let _=FileExt::unlock(&self.0); }
}
fn io_error(error:io::Error)->E {
    match error.kind() {
        io::ErrorKind::NotFound=>E::Missing,
        io::ErrorKind::PermissionDenied=>E::Denied,
        _=>E::Unavailable,
    }
}
fn private(file:&File)->R<std::fs::Metadata> {
    ensure_private_regular(file).map_err(|_|E::Denied)?;
    let meta=file.metadata().map_err(io_error)?;
    if meta.nlink()!=1 { return Err(E::Denied); }
    Ok(meta)
}
fn same_version(a:&std::fs::Metadata,b:&std::fs::Metadata)->bool {
    (a.dev(),a.ino(),a.len(),a.mode(),a.uid(),a.nlink(),a.mtime(),a.mtime_nsec(),a.ctime(),a.ctime_nsec())
        ==(b.dev(),b.ino(),b.len(),b.mode(),b.uid(),b.nlink(),b.mtime(),b.mtime_nsec(),b.ctime(),b.ctime_nsec())
}

struct Reader<'a> { remaining:u64,live:&'a mut dyn FnMut()->bool }
impl Reader<'_> {
    fn check(&mut self)->R<()> { if (self.live)() { Ok(()) } else { Err(E::Denied) } }

    fn read(&mut self,dir:&File,name:&str,limit:u32)->R<Option<Vec<u8>>> {
        self.check()?;
        let path=Path::new(name);
        let mut file=match open_beneath(dir.as_fd(),path,OpenMode::read_only()) {
            Ok(file)=>file,
            Err(error) if error.kind()==io::ErrorKind::NotFound=>{
                if entry_type_at(dir.as_fd(),path).map_err(io_error)?.is_some() { return Err(E::Stale); }
                self.check()?;
                return Ok(None);
            }
            Err(error)=>return Err(io_error(error)),
        };
        let before=private(&file)?;
        let mut file_remaining=u64::from(limit);
        if before.len()>file_remaining || before.len()>=self.remaining { return Err(E::Budget); }
        let mut bytes=Vec::new();
        let mut chunk=[0_u8;8192];
        loop {
            self.check()?;
            // The per-file growth sentinel is permitted only from the
            // remaining aggregate allowance, and is charged even if the
            // per-file check then refuses the document.
            let width=self.remaining.min(file_remaining+1).min(chunk.len() as u64) as usize;
            if width==0{return Err(E::Budget);}
            let n=file.read(&mut chunk[..width]).map_err(io_error)?;
            self.remaining=self.remaining.checked_sub(n as u64).ok_or(E::Budget)?;
            if n==0 {break;}
            file_remaining=file_remaining.checked_sub(n as u64).ok_or(E::Budget)?;
            bytes.extend_from_slice(&chunk[..n]);
        }
        let after=private(&file)?;
        if !same_version(&before,&after) || after.len()!=bytes.len() as u64
            || !same_file_at(dir.as_fd(),path,&file).map_err(io_error)? {
            return Err(E::Stale);
        }
        self.check()?;
        Ok(Some(bytes))
    }
}
fn identity(file:&File)->R<(u64,u64)> {
    let meta=file.metadata().map_err(io_error)?;Ok((meta.dev(),meta.ino()))
}
fn owned_dir(root:std::os::fd::BorrowedFd<'_>,name:&str)->R<File> {
    let dir=open_dir_at(root,Path::new(name)).map_err(io_error)?;
    ensure_owned_directory(&dir).map_err(|_|E::Denied)?;
    Ok(dir)
}
fn optional_attempt_dir(root:std::os::fd::BorrowedFd<'_>)->R<Option<File>> {
    match owned_dir(root,KIND) {
        Ok(dir)=>Ok(Some(dir)),
        Err(E::Missing) if entry_type_at(root,Path::new(KIND)).map_err(io_error)?.is_none()=>Ok(None),
        Err(error)=>Err(error),
    }
}
fn check_expected(reader:&mut Reader<'_>,records:&File,name:&str,expected:&StoredJob,
    limit:u32)->R<Vec<u8>> {
    let bytes=reader.read(records,name,limit)?.ok_or(E::Missing)?;
    let actual:StoredJob=serde_json::from_slice(&bytes).map_err(|_|E::Inconsistent)?;
    if &actual!=expected { return Err(E::Stale); }
    Ok(bytes)
}
impl FsJobRecordStore {
    /// Actual original job record, its unchanged scope, and only its
    /// possible canonical coordinator attempt slots. The caller's live
    /// gate is required before reads, throughout and after projection.
    /// No lock or directory creation and no read-side corruption quarantine.
    ///
    /// The callback must be pure and bounded: it may project anonymous
    /// typed features but must not publish, persist, grant, call a model,
    /// or re-enter this job store. Existing attempt sidecar writers use
    /// their own atomic rename, not the job lock, so exact source bytes
    /// are re-read before the result is released. This detects a changing
    /// observation; it is not a permanent synchronization guarantee.
    pub fn observe_local_process_attempts<T>(&self,expected:&StoredJob,scope:&JobScope,
        limits:AttemptHistoryLimits,mut live:impl FnMut()->bool,
        project:impl FnOnce(&AttemptSidecars<'_>,&mut dyn FnMut()->bool)->Result<T,AttemptObservationRefusal>)->Result<T,AttemptObservationRefusal> {
        if !limits.valid() || &expected.scope!=scope || !live()
            || !matches!(&expected.job.kind,JobKind::Custom(name) if name=="process") {
            return Err(E::Denied);
        }
        let id=crate::validate_id(expected.job.id.as_str()).map_err(|_|E::Denied)?;
        let retries=expected.job.retry.max_attempts;
        if retries==0 || expected.lease_epoch.checked_mul(u64::from(retries))
            .is_none_or(|slots|slots>u64::from(limits.max_slots)) { return Err(E::Budget); }

        let root=self.records().root_dir().as_fd();
        let records=owned_dir(root,"records")?;
        let locks=owned_dir(root,"locks")?;
        let lock_name=crate::fsops::lock_name(id);
        let lock_path=Path::new(&lock_name);
        let lock=open_beneath(locks.as_fd(),lock_path,OpenMode::read_only()).map_err(io_error)?;
        let m=lock.metadata().map_err(io_error)?;
        // Legacy locks may be world-readable; they carry no content.
        // They still must be owned, regular, single-link and non-shared writable.
        if !m.is_file() || m.uid()!=locks.metadata().map_err(io_error)?.uid() || m.nlink()!=1
            || m.mode()&0o022!=0 { return Err(E::Denied); }
        match FileExt::try_lock_shared(&lock) {
            Ok(())=>{},
            Err(fs4::TryLockError::WouldBlock)=>return Err(E::Busy),
            Err(fs4::TryLockError::Error(error))=>return Err(io_error(error)),
        }
        let lock=SharedLock(lock);
        if !same_file_at(locks.as_fd(),lock_path,&lock.0).map_err(io_error)? { return Err(E::Stale); }
        let mut reader=Reader {remaining:u64::from(limits.max_total_bytes),live:&mut live};
        let name=crate::fsops::record_name(id);
        let record_bytes=check_expected(&mut reader,&records,&name,expected,limits.max_record_bytes)?;
        reader.check()?;
        let attempts=optional_attempt_dir(root)?;
        let mut slots=Vec::new();
        for epoch in 1..=expected.lease_epoch {
            for number in 1..=retries {
                reader.check()?;
                // This mirrors the existing coordinator canonical name:
                // the first attempt omits the retry suffix.
                let key=if number==1 {format!("{id}-e{epoch}")} else {format!("{id}-e{epoch}-r{number}")};
                let name=crate::fsops::record_name(&key);
                let bytes=match &attempts {
                    Some(dir)=>reader.read(dir,&name,limits.max_attempt_bytes)?,
                    None=>None,
                };
                slots.push(HeldSlot {epoch,number,name,bytes});
            }
        }
        reader.check()?;
        let custody=(identity(&records)?,identity(&locks)?,attempts.as_ref().map(identity).transpose()?);
        let projected=project(&AttemptSidecars {directory_present:attempts.is_some(),custody,slots:&slots},&mut *reader.live)?;
        for slot in &slots {
            reader.check()?;
            let again=match &attempts {
                Some(dir)=>reader.read(dir,&slot.name,limits.max_attempt_bytes)?,
                None=>None,
            };
            if again!=slot.bytes { return Err(E::Stale); }
        }
        let same_attempt_dir=match &attempts {
            Some(dir)=>same_file_at(root,Path::new(KIND),dir).map_err(io_error)?,
            None=>entry_type_at(root,Path::new(KIND)).map_err(io_error)?==None::<EntryType>,
        };
        if !same_attempt_dir
            || !same_file_at(root,Path::new("records"),&records).map_err(io_error)?
            || !same_file_at(root,Path::new("locks"),&locks).map_err(io_error)?
            || !same_file_at(locks.as_fd(),lock_path,&lock.0).map_err(io_error)?
            || check_expected(&mut reader,&records,&name,expected,limits.max_record_bytes)?!=record_bytes {
            return Err(E::Stale);
        }
        reader.check()?;
        Ok(projected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::OpenOptions,io::Write,os::unix::fs::OpenOptionsExt,cell::Cell};
    #[test]
    fn source_growth_charges_sentinel_inside_total_allowance()->crate::test_support::TestResult{
        let temp=tempfile::tempdir()?;
        let path=temp.path().join("payload");
        let root=File::from(harw_fsutil::open_dir_nofollow(temp.path())?);
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(b"abc")?;
        let mut live=||true;
        let mut exact=Reader{remaining:3,live:&mut live};
        assert_eq!(exact.read(&root,"payload",3),Err(E::Budget));
        assert_eq!(exact.remaining,3);
        let mut one_more=Reader{remaining:4,live:&mut live};
        assert_eq!(one_more.read(&root,"payload",3),Ok(Some(b"abc".to_vec())));
        assert_eq!(one_more.remaining,1);
        for (total,per_file,remaining) in [(5,3,1),(4,64,0)]{
            OpenOptions::new().write(true).truncate(true).open(&path)?.write_all(b"abc")?;
            let calls=Cell::new(0);
            let mut grow=||{
                calls.set(calls.get()+1);
                calls.get()!=3 || OpenOptions::new().append(true).open(&path)
                    .and_then(|mut file|file.write_all(b"de")).is_ok()
            };
            let mut reader=Reader{remaining:total,live:&mut grow};
            assert_eq!(reader.read(&root,"payload",per_file),Err(E::Budget));
            assert_eq!(reader.remaining,remaining);
            assert_eq!(std::fs::metadata(&path)?.len(),5);
        }
        Ok(())
    }
}
