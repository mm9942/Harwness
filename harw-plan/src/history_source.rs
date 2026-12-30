//! Shared bounded descriptor-relative history custody. No data or
//! authority is returned by these primitives outside the local store owner.
use harw_fsutil::{OpenMode,EntryType,ensure_private_regular,entry_type_at,open_beneath,same_file_at};
use std::{collections::BTreeSet,fs::File,io::Read,os::{fd::AsFd,unix::fs::MetadataExt},path::Path};

const MAX_EVENTS:u16=512;
const MAX_ENTRIES:u16=2048;
const MAX_BYTES:u32=64*1024*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct HistoryLimits {
    pub max_events:u16,
    pub max_entries:u16,
    /// Total bytes read, including explicit final readback.
    pub max_bytes:u32,
}
impl HistoryLimits {
    pub const fn valid(self)->bool {
        self.max_events>0 && self.max_events<=MAX_EVENTS && self.max_entries>0
            && self.max_entries<=MAX_ENTRIES && self.max_bytes>0 && self.max_bytes<=MAX_BYTES
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum HistoryRefusal {
    Denied, Busy, Stale, Missing, Unsealed, UncommittedTail, Inconsistent, Budget, Unavailable,
}

pub(crate) type R<T>=Result<T,HistoryRefusal>;
use HistoryRefusal as E;

pub(crate) struct Reader<'a> {
    pub(crate) root:&'a File,
    pub(crate) remaining:u64,
    pub(crate) live:&'a mut dyn FnMut()->bool,
}
pub(crate) fn io_error(error:std::io::Error)->E {
    match error.kind() {
        std::io::ErrorKind::NotFound=>E::Missing,
        std::io::ErrorKind::PermissionDenied=>E::Denied,
        _=>E::Unavailable,
    }
}
pub(crate) fn private(file:&File)->R<std::fs::Metadata> {
    ensure_private_regular(file).map_err(|_|E::Denied)?;
    let meta=file.metadata().map_err(io_error)?;
    if meta.nlink()!=1 { return Err(E::Denied); }
    Ok(meta)
}
fn same_version(a:&std::fs::Metadata,b:&std::fs::Metadata)->bool {
    (a.dev(),a.ino(),a.len(),a.mode(),a.uid(),a.nlink(),a.mtime(),a.mtime_nsec(),a.ctime(),a.ctime_nsec())
        ==(b.dev(),b.ino(),b.len(),b.mode(),b.uid(),b.nlink(),b.mtime(),b.mtime_nsec(),b.ctime(),b.ctime_nsec())
}
impl Reader<'_> {
    pub(crate) fn check(&mut self)->R<()> {
        if (self.live)() { Ok(()) } else { Err(E::Denied) }
    }
    pub(crate) fn read(&mut self,name:&str)->R<Vec<u8>> {
        let root=self.root;
        self.read_at(root,name)
    }
    pub(crate) fn read_at(&mut self,root:&File,name:&str)->R<Vec<u8>> {
        self.check()?;
        let path=Path::new(name);
        let mut file=open_beneath(root.as_fd(),path,OpenMode::read_only()).map_err(io_error)?;
        let before=private(&file)?;
        if before.len()>self.remaining { return Err(E::Budget); }
        let mut bytes=Vec::new();
        let mut chunk=[0_u8;8192];
        loop {
            self.check()?;
            let width=(self.remaining+1).min(chunk.len() as u64) as usize;
            let n=file.read(&mut chunk[..width]).map_err(io_error)?;
            if n==0 { break; }
            self.remaining=self.remaining.checked_sub(n as u64).ok_or(E::Budget)?;
            bytes.extend_from_slice(&chunk[..n]);
        }
        let after=private(&file)?;
        if !same_version(&before,&after) || after.len()!=bytes.len() as u64
            || !same_file_at(root.as_fd(),path,&file).map_err(io_error)? {
            return Err(E::Stale);
        }
        self.check()?;
        Ok(bytes)
    }

    pub(crate) fn snapshots(&mut self,limit:u16)->R<BTreeSet<u64>> {
        let root=self.root;
        self.snapshots_at(root,limit)
    }
    pub(crate) fn snapshots_at(&mut self,root:&File,limit:u16)->R<BTreeSet<u64>> {
        self.check()?;
        let mut result=BTreeSet::new();
        let mut count=0_u16;
        for entry in rustix::fs::Dir::read_from(root.as_fd()).map_err(|e|io_error(e.into()))? {
            self.check()?;
            let entry=entry.map_err(|e|io_error(e.into()))?;
            let raw=entry.file_name().to_bytes();
            if raw==b"." || raw==b".." { continue; }
            count=count.checked_add(1).ok_or(E::Budget)?;
            if count>limit { return Err(E::Budget); }
            let Ok(name)=std::str::from_utf8(raw) else { continue; };
            let Some(number)=name.strip_prefix("rev-").and_then(|s|s.strip_suffix(".json")) else { continue; };
            let revision=number.parse::<u64>().map_err(|_|E::Inconsistent)?;
            if revision==0 || name!=format!("rev-{revision}.json")
                || entry_type_at(root.as_fd(),Path::new(name)).map_err(io_error)?!=Some(EntryType::File)
                || !result.insert(revision) { return Err(E::Inconsistent); }
        }
        self.check()?;
        Ok(result)
    }
}

/// A root captured while the ordinary persistent store is opened. Existing
/// path-oriented writers are unchanged. The optional reader never follows
/// a newly substituted root or repairs an absent mount. The descriptor is
/// retained for the store lifetime; no history bytes are read here.
#[derive(Debug)]
pub(crate) struct HistoryAnchor {
    path:std::path::PathBuf,
    root:File,
}
impl HistoryAnchor {
    pub(crate) fn capture(path:&Path)->Option<Self> {
        if !path.is_absolute() { return None; }
        let root=File::from(harw_fsutil::open_dir_nofollow(path).ok()?);
        harw_fsutil::ensure_owned_directory(&root).ok()?;
        let anchor=Self {path:path.to_path_buf(),root};
        anchor.current().then_some(anchor)
    }
    pub(crate) fn current(&self)->bool {
        let Ok(current)=harw_fsutil::open_dir_nofollow(&self.path).map(File::from) else {return false;};
        if harw_fsutil::ensure_owned_directory(&current).is_err()
            || harw_fsutil::ensure_owned_directory(&self.root).is_err() {return false;}
        match (self.root.metadata(),current.metadata()) {
            (Ok(a),Ok(b))=>(a.dev(),a.ino())==(b.dev(),b.ino()),
            _=>false,
        }
    }
    pub(crate) fn root(&self)->&File {&self.root}
}
