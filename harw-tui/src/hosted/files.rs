use std::future::Future;
use std::pin::Pin;

use harwness_sdk::{
    CloudDirectory, CloudFileEntry, CloudFileExport, CloudFilesCursor, CloudFilesPage,
};

/// An independent Files operation on the current hosted visit.
pub type FilesFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// One caller-authorized Files visit with a narrow local download destination.
pub trait HostedFilesSource: Send + Sync {
    /// List this caller's admitted exports.
    fn exports(&self) -> FilesFuture<'_, Vec<CloudFileExport>>;
    /// Browse the current directory and optional exact page.
    fn list(
        &self,
        directory: CloudDirectory,
        after: Option<CloudFilesCursor>,
    ) -> FilesFuture<'_, CloudFilesPage>;
    /// Display the exact local destination for this single basename.
    fn destination(&self, basename: &str) -> Result<String, String>;
    /// Download the exact listed object to the confirmed local basename.
    fn save(&self, file: CloudFileEntry, basename: String) -> FilesFuture<'_, String>;
    /// Close this Files visit so its selectors cannot be reused.
    fn retire(&self);
}

/// Whether a string is one safe, inert local filename for the download directory.
#[must_use]
pub fn valid_cloud_download_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.trim() == name
        && name != "."
        && name != ".."
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c, '/' | '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}
