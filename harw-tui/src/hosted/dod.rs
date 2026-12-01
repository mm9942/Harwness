use std::future::Future;
use std::pin::Pin;

use harwness_sdk::{
    DodAnswerIntent, DodChoice, DodPageCursor, DodQuestion, DodReceipt, DodRecovery, DodSnapshot,
};

/// An isolated hosted DoD operation.
pub type DodFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// One trusted desktop DoD source. Mutations pass through its durable journal.
pub trait HostedDodSource: Send + Sync {
    /// Read the first or next source-qualified page.
    fn read(&self, after: Option<DodPageCursor>) -> DodFuture<'_, DodSnapshot>;
    /// Prepare a human-confirmed choice from the current view.
    fn prepare(&self, question: &DodQuestion, choice: DodChoice)
    -> Result<DodAnswerIntent, String>;
    /// Send one confirmed intent after durable persistence.
    fn answer(&self, intent: DodAnswerIntent) -> DodFuture<'_, DodReceipt>;
    /// List locally saved records for this source and caller.
    fn saved(&self) -> DodFuture<'_, Vec<DodRecovery>>;
    /// Query the original scope for this stored receipt.
    fn lookup(&self, request_id: String) -> DodFuture<'_, Option<DodReceipt>>;
    /// Retire the optional stream and pending confirmation.
    fn retire(&self);
}
