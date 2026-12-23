//! One turn of a project conversation: which part of the transcript the model
//! may see, and how much this turn may still take from outside the project. It
//! is opened again for every message, so a changed switch counts at once.

use std::{
    collections::BTreeSet,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use harw_home::{ProjectId, ReadGrant, ResolvedHomeContext};
use harw_protocol::Cursor;
use harw_runtime::project_memory::{MAX_FOREIGN_HITS, MAX_FOREIGN_TOKENS};
use harw_session_host::HostError;
use harw_session_store::{RecordKind, SessionStoreError, TranscriptStore};
use harw_types::SessionId;

use super::{
    ProjectConversation, denied,
    ledger::{LedgerFile, Source},
};

/// As the bound for the history of a personal turn.
const HISTORY_BYTES: u64 = 64 * 1024 * 1024;

/// What the section and the search of one turn share.
pub(super) struct Foreign {
    pub(super) hits: usize,
    pub(super) tokens: usize,
    /// Facts of other projects that this turn already has.
    pub(super) shown: BTreeSet<(Source, String)>,
}

pub(crate) struct ProjectTurn {
    pub(super) conversation: Arc<ProjectConversation>,
    pub(super) context: Arc<ResolvedHomeContext>,
    pub(super) ledger: LedgerFile,
    /// Items before the message of this turn.
    pub(super) items: u64,
    pub(super) memory_days: Option<u16>,
    withheld: Vec<Range<u64>>,
    may_learn: bool,
    foreign: Mutex<Foreign>,
    /// Sources that know this conversation and are in its ledger.
    admitted: Mutex<BTreeSet<Source>>,
}

impl ProjectTurn {
    /// Prepare one turn that starts at `head`. `may_learn` is whether this
    /// message may teach something, and `memory_days` how long a fact is kept.
    /// Without a known limit nothing is deleted. Blocking.
    ///
    /// # Errors
    /// Every error means that the turn must not run. Nothing was sent then.
    pub(crate) fn open(
        conversation: Arc<ProjectConversation>,
        head: Cursor,
        may_learn: bool,
        memory_days: Option<u16>,
    ) -> Result<Arc<Self>, HostError> {
        conversation.recheck()?;
        let context = Arc::clone(conversation.context.as_ref().ok_or_else(denied)?);
        let counted = Counted::of(&conversation.transcripts, &conversation.session)?;
        // The head also counts receipts, so only the complete number compares.
        if counted.records != head.durable {
            return Err(HostError::Storage(
                "project conversation changed before its turn".into(),
            ));
        }
        let ledger = LedgerFile::of(&context, &conversation.session)?;
        let withheld = ledger
            .start_turn(counted.items, &released(&context))?
            .withheld();
        let turn = Self {
            conversation,
            context,
            ledger,
            items: counted.items,
            memory_days,
            withheld,
            may_learn,
            foreign: Mutex::new(Foreign {
                hits: MAX_FOREIGN_HITS,
                tokens: MAX_FOREIGN_TOKENS,
                shown: BTreeSet::new(),
            }),
            admitted: Mutex::default(),
        };
        turn.expire();
        Ok(Arc::new(turn))
    }

    /// Whether this still is the same conversation with every right that this
    /// turn relied on. This reads files only and takes no lock.
    pub(crate) fn is_current(&self) -> bool {
        self.conversation.recheck().is_ok()
    }

    /// The transcript items that the model must not see in this turn.
    pub(crate) fn withheld(&self) -> &[Range<u64>] {
        &self.withheld
    }

    /// The same as it is stored now. `None` if that cannot be verified. The
    /// summary of the conversation outlives this turn, so it asks here.
    pub(crate) fn withheld_now(&self) -> Option<Vec<Range<u64>>> {
        self.conversation.recheck().ok()?;
        Some(self.ledger.load().ok()?.withheld())
    }

    pub(crate) fn may_learn(&self) -> bool {
        self.may_learn
    }

    pub(crate) fn label(&self) -> &str {
        &self.conversation.label
    }

    pub(crate) fn session(&self) -> &SessionId {
        &self.conversation.session
    }

    pub(crate) fn context(&self) -> &Arc<ResolvedHomeContext> {
        &self.context
    }

    pub(crate) fn reads(&self) -> &ReadGrant {
        self.context.memory.reads()
    }

    /// Selected projects that cannot be read, for whatever reason.
    pub(crate) fn unavailable_sources(&self) -> &[ProjectId] {
        self.context.memory.unavailable_sources()
    }

    /// The directory of the part, the only place for data of this project.
    pub(crate) fn part_root(&self) -> &Path {
        self.ledger.root()
    }

    /// The ID of the part as text.
    pub(crate) fn part(&self) -> &str {
        self.conversation.part_id.as_str()
    }

    /// The records and bytes that this turn may still take from outside.
    pub(crate) fn foreign_room(&self) -> (usize, usize) {
        let foreign = self.foreign();
        (foreign.hits, foreign.tokens.saturating_mul(4))
    }

    /// Count what another reader took from outside.
    pub(crate) fn charge_foreign(&self, hits: usize, bytes: usize) {
        let mut foreign = self.foreign();
        foreign.hits = foreign.hits.saturating_sub(hits);
        foreign.tokens = foreign.tokens.saturating_sub(tokens(bytes));
    }

    pub(super) fn foreign(&self) -> MutexGuard<'_, Foreign> {
        self.foreign.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn admitted(&self) -> MutexGuard<'_, BTreeSet<Source>> {
        self.admitted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The releases that this conversation may read.
    pub(super) fn released_now(&self) -> BTreeSet<Source> {
        released(&self.context)
    }
}

fn released(context: &ResolvedHomeContext) -> BTreeSet<Source> {
    let sources = &context.memory.reads().sources;
    sources.iter().map(Source::of).collect()
}

/// As the project context counts them.
pub(super) fn tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// The size of a transcript. A position in the history counts its items only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Counted {
    pub(super) records: u64,
    pub(super) items: u64,
}

impl Counted {
    /// A conversation without a transcript has no record.
    pub(super) fn of(transcripts: &Path, session: &SessionId) -> Result<Self, HostError> {
        let unreadable = || HostError::Storage("project conversation cannot be read".into());
        let reader = match TranscriptStore::new(transcripts).snapshot_reader(session, HISTORY_BYTES)
        {
            Ok(reader) => reader,
            Err(SessionStoreError::NotFound { .. }) => return Ok(Self::default()),
            Err(_) => return Err(unreadable()),
        };
        let mut counted = Self::default();
        for record in reader {
            let record = record.map_err(|_| unreadable())?;
            counted.records += 1;
            counted.items += u64::from(record.kind == RecordKind::Item);
        }
        Ok(counted)
    }
}
