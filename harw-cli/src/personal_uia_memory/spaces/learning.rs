//! Texts that wait for the owner in the assistant's own hosted store, and the
//! facts that were saved from them. A candidate is no memory: nothing recalls
//! it, it gives no right and it ends by itself.
//!
//! Only an explicit `/remember` of the owner can save without another
//! question, and only where the owner approved that for the space. Everything
//! else waits: a quote, a finding of the look back, an answer of the
//! assistant and whatever a client proposes. No step picks another space than
//! the one the conversation writes to.

use harw_memory::learning_gate::looks_like_instruction;
use harw_protocol::uia::{
    ASSISTANT_MEMORY_CANDIDATES, AssistantHistoryRole, AssistantInstanceKey,
    AssistantMemoryCandidateDraft as Draft, AssistantMemoryCandidateReason as Reason,
    AssistantMemoryCandidateState as Standing, AssistantMemoryLearning as Learning,
    AssistantOwnerWorkReference, AssistantSensitivity as Sensitivity, AssistantThreadId,
    assistant_fact_name,
};
use harw_secrets::SecretRecord;
use harw_session_host::{AssistantAdmission, uia_catalog::PersonalUiaCatalog};
use harw_types::{ItemId, SessionId};
use jiff::SignedDuration;
use std::{path::PathBuf, time::Duration};

use super::super::{custody, matches_source, valid_fact_body};
use super::{
    clients::{Enrollment, WriteTarget},
    *,
};
use crate::{
    personal_uia_intents,
    personal_uia_lifecycle::hosted_here,
    personal_uia_persona::learning::{completed_pair, may_remember, may_teach},
};

const MAX_SAVED: usize = 64;
const MAX_TERMS: usize = 2 * model::MAX_RECORDS;
/// Candidates and the offer to undo a save end then. A saved fact does not.
const WAITING: SignedDuration = SignedDuration::from_hours(7 * 24);
const COMMAND: &str = "/remember";
const QUOTES: [char; 10] = ['"', '“', '”', '„', '«', '»', '\'', '‘', '’', '‚'];
/// A store in use is asked again, because nobody repeats the message.
const ATTEMPTS: usize = 4;
const PAUSE: Duration = Duration::from_millis(250);

/// Kept inside the sealed store only. The client can edit the proposed
/// text, never the chat and exact message that authorized the proposal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewSource {
    pub session: SessionId,
    pub chat: ReviewChat,
    pub message: ContentDigest,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ReviewChat {
    Ordinary,
    Assistant { thread: Option<AssistantThreadId> },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Origin {
    Message {
        item: ItemId,
        role: AssistantHistoryRole,
    },
    LookBack,
    ChatReview {
        source: ReviewSource,
    },
}

impl Origin {
    pub(super) fn item(&self) -> Option<&ItemId> {
        match self {
            Self::Message { item, .. } => Some(item),
            Self::LookBack | Self::ChatReview { .. } => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Candidate {
    pub identity: Identity,
    pub id: ContentDigest,
    pub origin: Origin,
    /// Target when it was kept, for display. A confirmation names its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Revision of the device's selection at that time, 0 without one.
    pub selection: u64,
    pub fact: String,
    pub sealed: SecretRecord,
    pub sensitivity: Sensitivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
    pub reason: Reason,
    pub created: Timestamp,
    pub revision: NonZeroU64,
}

/// Everything about a candidate except its text.
pub(super) struct Notice {
    pub id: ContentDigest,
    pub origin: Origin,
    pub space: Option<String>,
    pub selection: u64,
    pub reason: Reason,
    pub created: Timestamp,
    pub revision: NonZeroU64,
}

/// A fact that was saved from here, without its text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Saved {
    pub identity: Identity,
    pub id: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    pub space: String,
    pub fact: String,
    pub revision: NonZeroU64,
    /// An edited fact had an earlier text, so forgetting it is no undo.
    pub created_new: bool,
    pub automatic: bool,
    pub at: Timestamp,
}

/// What the owner said about one exact text of one record. It only narrows.
/// The digest belongs to the key, so it never applies to another text.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Terms {
    pub selector: RecordSelector,
    pub digest: ContentDigest,
    pub sensitivity: Sensitivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
}

fn terms_key(selector: &RecordSelector, value: &ContentDigest) -> Result<String, HostError> {
    Ok(digest(&("uia-space-terms/v1", selector, value))?.to_string())
}

/// When a row from this time ends. None is beyond every date.
pub(super) fn waits_until(start: Timestamp) -> Option<Timestamp> {
    start.checked_add(WAITING).ok()
}

fn waits(start: Timestamp, now: Timestamp) -> bool {
    waits_until(start).is_some_and(|end| now < end)
}

impl Candidate {
    /// Early manual rescans used the same origin as scheduled findings but
    /// published only a batch receipt. Never infer the missing source from
    /// editable text. A genuine scheduled finding has its own noted receipt,
    /// even after an edit. If that receipt was retired, ask for a fresh pass.
    fn pending(
        &self,
        namespace: &Namespace,
        receipts: &std::collections::BTreeMap<String, model::Receipt>,
        now: Timestamp,
    ) -> bool {
        waits(self.created, now)
            && (!matches!(self.origin, Origin::LookBack)
                || receipts.iter().any(|(key, row)| {
                    row.record_revision == Some(NonZeroU64::MIN)
                        && row.confirmation == *key
                        && noted(namespace, &self.identity, &self.id, row.revision).is_ok_and(
                            |expected| expected == row.request && expected.to_string() == *key,
                        )
                }))
    }
}

/// The same message gives the same candidate, whoever asks.
pub(super) fn message_id(
    namespace: &Namespace,
    identity: &Identity,
    item: &ItemId,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "uia-space-candidate/v1",
        namespace,
        identity,
        "message",
        item,
    ))
}

/// Whether the text may be stored at all. A text with a secret, a hidden
/// direction or a size that no client can show is dropped, not kept.
pub(super) fn screened(draft: &Draft) -> bool {
    draft.valid() && valid_fact_name(&draft.fact) && valid_fact_body(&draft.text)
}

/// Whether the text names something that is never saved without a question.
/// This is a coarse guard. A miss is still limited by the approval.
pub(super) fn recognisably_sensitive(text: &str) -> bool {
    const HEALTH: &str = "allergic allergy cancer depression diabetes diagnosis \
        disease hiv illness medication pregnant therapy allergie allergisch depressionen \
        diagnose krank krankheit krebs medikament medikamente schwanger therapie alergia \
        alérgica alérgico cáncer diagnóstico embarazada enferma enfermedad enfermo \
        medicamento terapia allergique diabète diagnostic dépression enceinte malade \
        maladie médicament thérapie";
    const RELIGION: &str = "atheist catholic christian church hindu jewish mosque muslim \
        religion religious synagogue christ evangelisch jüdisch katholisch kirche moschee \
        muslimisch religiös synagoge ateo católica católico cristiana cristiano iglesia \
        judía judío mezquita musulmana musulmán religión athée catholique chrétien \
        chrétienne juif juive mosquée musulman musulmane église";
    const POLITICS: &str = "election political politics vote voted gewerkschaft gewählt \
        partei politik politisch wahl wähle elecciones partido política político sindicato \
        voto politique syndicat élection élections";
    const FINANCES: &str = "bank debt debts iban income loan mortgage salary einkommen \
        gehalt hypothek konto kredit schulden steuer banco deuda deudas hipoteca ingresos \
        préstamo salario sueldo banque dette dettes hypothèque prêt revenu salaire";
    const ACCESS: &str = "credentials login passcode password pin token kennwort \
        passwort tan zugangsdaten clave contraseña credenciales identifiant passe";
    let mut run = 0_usize;
    let number = text.chars().any(|ch| {
        run = if ch.is_numeric() { run + 1 } else { 0 };
        run >= 6
    });
    number
        || text
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .any(|word| {
                let word = word.to_lowercase();
                [HEALTH, RELIGION, POLITICS, FINANCES, ACCESS]
                    .into_iter()
                    .flat_map(str::split_whitespace)
                    .any(|known| known == word)
            })
}

/// Marks that a change happened, as long as its receipt stays.
#[derive(Clone, Copy)]
pub(super) enum Fence {
    Saved,
    Dismissed,
    Undone,
}

impl State {
    /// Only the assistant's own hosted store has any of these rows.
    pub(super) fn valid_candidates(&self, namespace: &Namespace) -> bool {
        if namespace.mode != Mode::Hosted || namespace.shared {
            return self.candidates.is_empty() && self.saved.is_empty() && self.terms.is_empty();
        }
        self.candidates.len() <= ASSISTANT_MEMORY_CANDIDATES
            && self.saved.len() <= MAX_SAVED
            && self.terms.len() <= MAX_TERMS
            && self.candidates.iter().all(|(key, row)| {
                key == &row.id.to_string()
                    && valid_fact_name(&row.fact)
                    && row.space.as_deref().is_none_or(valid_fact_name)
                    && row.revision.get() <= self.revision
            })
            && self.saved.iter().all(|(key, row)| {
                key == &row.id.to_string()
                    && valid_fact_name(&row.space)
                    && valid_fact_name(&row.fact)
            })
            && self.terms.iter().all(|(key, row)| {
                row.selector.valid()
                    && terms_key(&row.selector, &row.digest).is_ok_and(|expected| key == &expected)
            })
    }

    /// Whether a clean-up would remove a candidate or a saved row.
    pub(super) fn candidates_due(&self, now: Timestamp) -> bool {
        self.candidates
            .values()
            .any(|row| !row.pending(&self.namespace, &self.receipts, now))
            || self.saved.values().any(|row| !waits(row.at, now))
    }

    /// The caller commits this together with its own change and one receipt.
    pub(super) fn expire_candidates(&mut self, now: Timestamp) {
        self.candidates
            .retain(|_, row| row.pending(&self.namespace, &self.receipts, now));
        self.saved.retain(|_, row| waits(row.at, now));
        self.prune_terms();
    }

    /// Drop terms of a text that no record holds any more.
    pub(super) fn prune_terms(&mut self) {
        let spaces = &self.spaces;
        self.terms.retain(|_, row| {
            spaces
                .get(&row.selector.space)
                .and_then(|space| space.records.get(&row.selector.fact))
                .and_then(|record| record.value.as_ref())
                .is_some_and(|value| value.digest == row.digest)
        });
    }

    fn fact_terms(
        &self,
        selector: &RecordSelector,
        value: &ContentDigest,
    ) -> Result<Option<&Terms>, HostError> {
        if self.terms.is_empty() {
            return Ok(None);
        }
        Ok(self.terms.get(&terms_key(selector, value)?))
    }

    /// The terms of a record and of every record it was derived from.
    fn all_terms<'a>(
        &'a self,
        selector: &'a RecordSelector,
        value: &'a model::ValueRecord,
    ) -> impl Iterator<Item = Result<Option<&'a Terms>, HostError>> {
        std::iter::once((selector, &value.digest))
            .chain(
                value
                    .origins
                    .iter()
                    .map(|origin| (&origin.selector, &origin.digest)),
            )
            .map(move |(selector, value)| self.fact_terms(selector, value))
    }

    /// The first end that the owner gave this text or one of its sources.
    pub(super) fn fact_ends(
        &self,
        selector: &RecordSelector,
        value: &model::ValueRecord,
    ) -> Option<Timestamp> {
        self.all_terms(selector, value)
            .filter_map(|terms| terms.ok()??.valid_until)
            .min()
    }

    /// Terms that cannot be looked up count as ended.
    pub(super) fn fact_ended(
        &self,
        selector: &RecordSelector,
        value: &model::ValueRecord,
        now: Timestamp,
    ) -> bool {
        self.all_terms(selector, value).any(|terms| match terms {
            Ok(terms) => terms
                .and_then(|terms| terms.valid_until)
                .is_some_and(|end| end <= now),
            Err(_) => true,
        })
    }

    /// Whether a recall that nobody asked for may use this record. A named
    /// recall of the owner is not limited by it.
    pub(super) fn automatic_allowed(&self, selector: &RecordSelector) -> bool {
        let Ok((_, value)) = self.live_record(selector) else {
            return false;
        };
        self.all_terms(selector, value).all(|terms| {
            terms.is_ok_and(|terms| {
                terms.is_none_or(|terms| terms.sensitivity != Sensitivity::Sensitive)
            })
        })
    }

    pub(super) fn value_digest(&self, selector: &RecordSelector) -> Option<ContentDigest> {
        let record = self
            .spaces
            .get(&selector.space)?
            .records
            .get(&selector.fact)?;
        record.value.as_ref().map(|value| value.digest)
    }

    /// Terms of the record as it was just written. Without any there is no row.
    pub(super) fn set_terms(
        &mut self,
        selector: &RecordSelector,
        sensitivity: Sensitivity,
        valid_until: Option<Timestamp>,
    ) -> Result<(), HostError> {
        let value = self.value_digest(selector).ok_or_else(unavailable)?;
        let key = terms_key(selector, &value)?;
        if sensitivity == Sensitivity::Unspecified && valid_until.is_none() {
            self.terms.remove(&key);
            return Ok(());
        }
        if !self.terms.contains_key(&key) && self.terms.len() >= MAX_TERMS {
            return Err(HostError::Busy("Speicher für Angaben voll.".into()));
        }
        self.terms.insert(
            key,
            Terms {
                selector: selector.clone(),
                digest: value,
                sensitivity,
                valid_until,
            },
        );
        Ok(())
    }

    /// An edit of the text keeps what the owner said about the fact. Does
    /// nothing if there was nothing or the text is still the same.
    pub(super) fn carry_terms(
        &mut self,
        selector: &RecordSelector,
        old: ContentDigest,
    ) -> Result<(), HostError> {
        if self.value_digest(selector) == Some(old) {
            return Ok(());
        }
        let Some(terms) = self.terms.remove(&terms_key(selector, &old)?) else {
            return Ok(());
        };
        self.set_terms(selector, terms.sensitivity, terms.valid_until)
    }

    /// The name itself or the first free number behind it. A forgotten fact
    /// still holds its name, because its revisions go on.
    pub(super) fn free_name(&self, space: &str, base: &str) -> Option<String> {
        let records = &self.spaces.get(space)?.records;
        if !records.contains_key(base) {
            return Some(base.to_owned());
        }
        (2_u8..=99)
            .map(|number| format!("{base}-{number}"))
            .find(|name| valid_fact_name(name) && !records.contains_key(name))
    }

    fn has_record_room(&self) -> bool {
        self.spaces
            .values()
            .map(|space| space.records.len())
            .sum::<usize>()
            < model::MAX_RECORDS
    }

    /// A candidate of exactly this device that did not end yet.
    pub(super) fn waiting(
        &self,
        identity: &Identity,
        id: &ContentDigest,
        now: Timestamp,
    ) -> Option<&Candidate> {
        self.candidates.get(&id.to_string()).filter(|row| {
            &row.identity == identity && row.pending(&self.namespace, &self.receipts, now)
        })
    }

    pub(super) fn saved_row(
        &self,
        identity: &Identity,
        id: &ContentDigest,
        now: Timestamp,
    ) -> Option<&Saved> {
        self.saved
            .get(&id.to_string())
            .filter(|row| &row.identity == identity && waits(row.at, now))
    }

    /// Whether the fact is still exactly what the save created and a request to
    /// undo it would not be taken for an older one.
    pub(super) fn undoable(&self, row: &Saved) -> bool {
        let selector = RecordSelector {
            space: row.space.clone(),
            fact: row.fact.clone(),
        };
        row.created_new
            && self.live_record(&selector).is_ok_and(|(record, value)| {
                record.revision == row.revision && value.origins.is_empty()
            })
            && self
                .saved_after_undo(&row.identity, &row.id)
                .is_ok_and(|again| !again)
    }

    /// Whether the owner saved this message again after an undo whose receipt
    /// is still here. Receipts end oldest first, so the first save can be gone
    /// before its undo. That undo says nothing about the later fact.
    pub(super) fn saved_after_undo(
        &self,
        identity: &Identity,
        id: &ContentDigest,
    ) -> Result<bool, HostError> {
        let saved = self
            .receipts
            .get(&self.fence_key(Fence::Saved, identity, id)?);
        let undone = self
            .receipts
            .get(&self.fence_key(Fence::Undone, identity, id)?);
        Ok(saved
            .zip(undone)
            .is_some_and(|(saved, undone)| saved.revision > undone.revision))
    }

    pub(super) fn fence_key(
        &self,
        fence: Fence,
        identity: &Identity,
        id: &ContentDigest,
    ) -> Result<String, HostError> {
        let label = match fence {
            Fence::Saved => "uia-memory-remember/v1",
            Fence::Dismissed => "uia-memory-dismissed/v1",
            Fence::Undone => "uia-memory-undo/v1",
        };
        Ok(digest(&(label, &self.namespace, identity, id))?.to_string())
    }

    /// The message or finding was saved or dismissed before.
    pub(super) fn settled(
        &self,
        identity: &Identity,
        id: &ContentDigest,
    ) -> Result<bool, HostError> {
        Ok(self.saved.contains_key(&id.to_string())
            || self
                .receipts
                .contains_key(&self.fence_key(Fence::Saved, identity, id)?)
            || self
                .receipts
                .contains_key(&self.fence_key(Fence::Dismissed, identity, id)?))
    }

    /// Names exactly what was saved, so only the same request is a repeat.
    pub(super) fn confirmation(
        &self,
        identity: &Identity,
        id: &ContentDigest,
        (space, expected): (&str, u64),
        draft: &Draft,
    ) -> Result<ContentDigest, HostError> {
        digest(&(
            "uia-memory-remember-request/v1",
            &self.namespace,
            identity,
            id,
            space,
            expected,
            draft,
        ))
    }

    /// The one receipt of this revision. A key is never used twice, because
    /// that would leave a revision without its receipt.
    pub(super) fn settle_candidate(
        &mut self,
        key: String,
        request: ContentDigest,
        next: NonZeroU64,
        changed: NonZeroU64,
        previous: Option<ContentDigest>,
    ) -> Result<(), HostError> {
        if self.receipts.contains_key(&key) {
            return Err(mutations::conflict());
        }
        self.settle_shared(key, request, next, changed, previous);
        Ok(())
    }

    fn candidate_scope(
        &self,
        id: &ContentDigest,
        revision: NonZeroU64,
    ) -> Result<ContentDigest, HostError> {
        digest(&("uia-space-candidate-body/v1", &self.namespace, id, revision))
    }

    /// Store or replace a candidate. The text is only ever stored sealed, and
    /// every revision is sealed on its own.
    pub(super) fn hold(
        &mut self,
        context: &Context<'_>,
        notice: Notice,
        draft: &Draft,
    ) -> Result<(), HostError> {
        let key = notice.id.to_string();
        if !screened(draft) {
            return Err(unavailable());
        }
        if !self.candidates.contains_key(&key)
            && self.candidates.len() >= ASSISTANT_MEMORY_CANDIDATES
        {
            return Err(HostError::Busy(
                "Zu viele Vorschläge warten. Entscheide zuerst über ältere.".into(),
            ));
        }
        let bytes = custody::seal(
            context.instance,
            &self.namespace.purpose(),
            self.candidate_scope(&notice.id, notice.revision)?
                .as_bytes(),
            draft.text.as_bytes(),
        )?;
        self.candidates.insert(
            key,
            Candidate {
                identity: context.identity.clone(),
                id: notice.id,
                origin: notice.origin,
                space: notice.space,
                selection: notice.selection,
                fact: draft.fact.clone(),
                sealed: serde_json::from_slice(&bytes).map_err(|_| unavailable())?,
                sensitivity: draft.sensitivity,
                valid_until: draft.valid_until,
                reason: notice.reason,
                created: notice.created,
                revision: notice.revision,
            },
        );
        Ok(())
    }

    /// The caller has checked that this candidate belongs to the device.
    pub(super) fn open_candidate(
        &self,
        context: &Context<'_>,
        row: &Candidate,
    ) -> Result<Draft, HostError> {
        let sealed = serde_json::to_vec(&row.sealed).map_err(|_| unavailable())?;
        let bytes = custody::open(
            context.instance,
            &self.namespace.purpose(),
            self.candidate_scope(&row.id, row.revision)?.as_bytes(),
            &sealed,
        )?;
        let draft = Draft {
            fact: row.fact.clone(),
            text: std::str::from_utf8(&bytes)
                .map_err(|_| unavailable())?
                .to_owned(),
            sensitivity: row.sensitivity,
            valid_until: row.valid_until,
        };
        if !screened(&draft) {
            return Err(unavailable());
        }
        Ok(draft)
    }

    pub(super) fn note_saved(&mut self, row: Saved) {
        while self.saved.len() >= MAX_SAVED {
            let oldest = self.saved.iter().min_by_key(|(_, row)| row.at);
            let Some(key) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            self.saved.remove(&key);
        }
        self.saved.insert(row.id.to_string(), row);
    }

    /// Candidates and saved rows of a device whose approval ended. Its facts
    /// stay.
    pub(super) fn drop_waiting(&mut self, ended: impl Fn(&Identity) -> bool) {
        self.candidates.retain(|_, row| !ended(&row.identity));
        self.saved.retain(|_, row| !ended(&row.identity));
    }
}

/// Current place of one assistant, inside the locks of its caller.
struct Place<'a> {
    home: &'a Path,
    target: &'a Target,
    directory: &'a File,
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    epoch: NonZeroU64,
}

impl<'a> Place<'a> {
    /// Whether the owner lets the assistant remember at all. That ends with
    /// the main conversation.
    fn remembers(&self) -> Result<bool, HostError> {
        self.recheck()?;
        Ok(self.catalog.policy(self.record)?.settings.memory_capture
            && may_remember(self.directory, &self.record.canonical_session))
    }

    fn recheck(&self) -> Result<(), HostError> {
        if !self.record.is_active() || !hosted_here(self.home, self.record) {
            return Err(HostError::Revoked);
        }
        require_owner(self.target.remote_dir(), self.target.member())
    }

    /// The same value that the approval of the device was bound to.
    fn binding(&self) -> Result<ContentDigest, HostError> {
        digest(&(
            self.target.profile_name(),
            self.target.directory_identity()?,
            self.record,
        ))
    }

    fn context(&self, send: &PersonalUiaGrantState) -> Context<'a> {
        let member = self.target.member();
        Context {
            home: self.home,
            instance: self.directory,
            owner: MemoryOwner::Installed {
                catalog: self.record,
                member,
            },
            identity: Identity::from_member(member),
            send: None,
            device_grant: Some((send.revision, send.expires_at)),
            processor: None,
            source_epoch: Some(self.epoch),
            now: Timestamp::now(),
        }
    }
}

/// The approval that lets this device save, or None. Without one nothing is
/// stored, not even a candidate.
fn saving(
    state: &State,
    context: &Context<'_>,
    binding: ContentDigest,
) -> Result<Option<(Enrollment, Timestamp)>, HostError> {
    let Some((revision, until)) = context.device_grant else {
        return Ok(None);
    };
    Ok(state
        .clients
        .get(&context.identity.slot()?)
        .filter(|row| row.stands(context, binding, revision, until) && row.saves())
        .map(|row| (row.clone(), row.held().2.min(until))))
}

/// An explicit `/remember` of the owner in the assistant's own conversation.
/// Only the text behind the command is remembered, never the answer.
pub(crate) struct RememberDirective {
    client_request_id: ItemId,
    /// Over the whole message, as its receipt has it.
    text_digest: ContentDigest,
    text: Zeroizing<String>,
    quoted: bool,
    /// The conversation of the message. None is the main one.
    thread: Option<AssistantThreadId>,
}

/// How a remembered message is named. The same message ID can stand in two
/// conversations, so one of a named conversation gets a name of its own.
fn message_item(
    key: &AssistantInstanceKey,
    thread: Option<&AssistantThreadId>,
    message: &ItemId,
) -> Result<ItemId, HostError> {
    match thread {
        None => Ok(message.clone()),
        Some(thread) => personal_uia_intents::source_of(
            "harw.uia-memory.thread-message/v1",
            key,
            &(thread, message),
        ),
    }
}

impl RememberDirective {
    /// Only a message that starts with exactly this command. Everywhere else
    /// the word is ordinary text, also in a quote or in code.
    pub(crate) fn parse(text: &str, request: &ItemId) -> Option<Self> {
        let rest = text.strip_prefix(COMMAND)?;
        if !rest.starts_with(char::is_whitespace) || rest.trim().is_empty() {
            return None;
        }
        let quoted = rest.trim_start().starts_with(QUOTES)
            || rest.lines().map(str::trim_start).any(|line| {
                line.starts_with('>') || line.starts_with("```") || line.starts_with("~~~")
            });
        Some(Self {
            client_request_id: request.clone(),
            text_digest: ContentDigest::of(text.as_bytes()),
            text: Zeroizing::new(rest.trim().to_owned()),
            quoted,
            thread: None,
        })
    }

    /// The conversation it was written in, None for the main one. A
    /// conversation of a project keeps its own memory, so nothing of it is
    /// remembered here.
    pub(crate) fn in_thread(self, thread: Option<AssistantThreadId>) -> Option<Self> {
        if thread
            .as_ref()
            .is_some_and(|thread| thread.project_part().is_some())
        {
            return None;
        }
        Some(Self { thread, ..self })
    }

    /// The caller already committed the pair, so a failure here cannot make
    /// the message appear unsent. The client still offers the message itself.
    pub(crate) async fn after_commit(
        self,
        home: PathBuf,
        admission: AssistantAdmission,
        config_revision: NonZeroU64,
        user_message: ItemId,
        assistant_message: ItemId,
    ) {
        let result = tokio::task::spawn_blocking(move || {
            let source = AssistantOwnerWorkReference {
                version: AssistantOwnerWorkReference::VERSION,
                instance: admission.instance().clone(),
                config_revision,
                client_request_id: self.client_request_id.clone(),
                user_message,
                assistant_message,
                text_digest: self.text_digest,
            };
            source.validate().map_err(|_| HostError::Revoked)?;
            let mut left = ATTEMPTS;
            loop {
                left -= 1;
                match self.consume(&home, &admission, &source) {
                    // Nothing was stored by an attempt that ended here.
                    Err(HostError::Busy(_)) if left > 0 => std::thread::sleep(PAUSE),
                    result => return result,
                }
            }
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // No text, name, space or device in diagnostics.
            tracing::debug!("An explicit request to remember stored nothing.");
        }
    }

    fn consume(
        &self,
        home: &Path,
        admission: &AssistantAdmission,
        source: &AssistantOwnerWorkReference,
    ) -> Result<(), HostError> {
        let target = Target::open_mounted(home, &admission.member().device, admission.instance())
            .map_err(|_| HostError::Revoked)?;
        if target.member() != admission.member() {
            return Err(HostError::Revoked);
        }
        target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            let place = Place {
                home,
                target: &target,
                directory,
                catalog,
                record,
                epoch,
            };
            let thread = self.thread.as_ref();
            let teaches = || may_teach(directory, record, thread, &source.user_message);
            if !place.remembers()? || !teaches() {
                return Ok(());
            }
            let send = target.current_send_grant()?;
            if send.revision != admission.grant_revision()
                || send.expires_at != admission.expires_at()
                || source.instance.coordinator.epoch != epoch
                || !matches_source(source, record, epoch)
            {
                return Err(HostError::Revoked);
            }
            // The stored message proves that the owner wrote exactly this.
            completed_pair(
                (catalog, record),
                &target.instance_dir(),
                target.member(),
                thread,
                source,
            )?;
            let item = message_item(&record.instance, thread, &source.user_message)?;
            let binding = place.binding()?;
            target.with_current_recall_grant(&send, || {
                self.record(&place.context(&send), binding, &item, || {
                    place.recheck()?;
                    // The owner may have excluded the message since.
                    teaches().then_some(()).ok_or(HostError::Revoked)
                })
                .map(|_| ())
            })
        })
    }

    /// Save the text or let it wait, in one commit. False if nothing changed.
    fn record(
        &self,
        context: &Context<'_>,
        binding: ContentDigest,
        item: &ItemId,
        recheck: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<bool, HostError> {
        let own = context.installed()?;
        let namespace = Namespace::new(own.catalog, own.member, Mode::Hosted)?;
        let mut store = store::Store::existing(context.instance, &namespace, true)?;
        let mut state = store.read()?;
        let Some((enrollment, until)) = saving(&state, context, binding)? else {
            return Ok(false);
        };
        let identity = &context.identity;
        let id = message_id(&namespace, identity, item)?;
        let mut draft = Draft {
            fact: assistant_fact_name(&self.text),
            text: self.text.as_str().to_owned(),
            sensitivity: Sensitivity::Unspecified,
            valid_until: None,
        };
        if state.settled(identity, &id)?
            || state.candidates.contains_key(&id.to_string())
            || !screened(&draft)
        {
            return Ok(false);
        }
        let target = enrollment.write_target(&state, context)?;
        if target
            .as_ref()
            .is_some_and(|target| target.learning == Learning::Off)
        {
            return Ok(false);
        }
        let space = target.as_ref().and_then(|target| target.space.clone());
        let free = space
            .as_deref()
            .and_then(|space| state.free_name(space, &draft.fact));
        let room = free.is_some() && state.has_record_room();
        if let Some(name) = free {
            draft.fact = name;
        }
        state.expire_candidates(context.now);
        if !state.make_room(1, false) {
            return Err(unavailable());
        }
        let next = mutations::increment(state.revision)?;
        let (key, request, revision, deadline) = match (self.reason(target.as_ref(), room), space) {
            (None, Some(space)) => {
                let request = state.confirmation(identity, &id, (space.as_str(), 0), &draft)?;
                let action = Action::Write {
                    selector: Selector {
                        space: space.clone(),
                        fact: draft.fact.clone(),
                    },
                    expected_revision: 0,
                    derived_from: None,
                };
                let outcome = state.apply(context, &action, Some(&draft.text), next, true, None)?;
                let revision = outcome.record_revision.ok_or_else(unavailable)?;
                state.note_saved(Saved {
                    identity: identity.clone(),
                    id,
                    item: Some(item.clone()),
                    space,
                    fact: draft.fact,
                    revision,
                    created_new: true,
                    automatic: true,
                    at: context.now,
                });
                let key = state.fence_key(Fence::Saved, identity, &id)?;
                (key, request, revision, until.min(outcome.deadline))
            }
            (reason, space) => {
                let notice = Notice {
                    id,
                    origin: Origin::Message {
                        item: item.clone(),
                        role: AssistantHistoryRole::User,
                    },
                    space,
                    selection: target.map_or(0, |target| target.selection),
                    reason: reason.unwrap_or(Reason::Review),
                    created: context.now,
                    revision: NonZeroU64::MIN,
                };
                state.hold(context, notice, &draft)?;
                let request = noted(&namespace, identity, &id, next)?;
                (request.to_string(), request, NonZeroU64::MIN, until)
            }
        };
        state.settle_candidate(key, request, next, revision, store.head())?;
        store.commit(&state, deadline, recheck)?;
        Ok(true)
    }

    /// Why the text waits. None only if every condition of a save without
    /// another question holds.
    fn reason(&self, target: Option<&WriteTarget>, room: bool) -> Option<Reason> {
        if self.quoted {
            return Some(Reason::Quoted);
        }
        if let Some(reason) = text_reason(&self.text) {
            return Some(reason);
        }
        let Some(target) = target else {
            return Some(Reason::NoTarget);
        };
        match target.state {
            Standing::Offline => Some(Reason::Offline),
            Standing::NoRight => Some(Reason::NoRight),
            Standing::Ready if !room => Some(Reason::NoRoom),
            Standing::Ready => (target.learning != Learning::ApprovedAutomatic
                || !recall::eligible_for_outreach(&self.text))
            .then_some(Reason::Review),
        }
    }
}

/// What the text alone says against a save without another question.
pub(super) fn text_reason(text: &str) -> Option<Reason> {
    if looks_like_instruction(text) {
        Some(Reason::Instruction)
    } else if recognisably_sensitive(text) {
        Some(Reason::Sensitive)
    } else {
        None
    }
}

/// Request and key of a candidate that no client asked for.
fn noted(
    namespace: &Namespace,
    identity: &Identity,
    id: &ContentDigest,
    next: NonZeroU64,
) -> Result<ContentDigest, HostError> {
    digest(&("uia-memory-noted/v1", namespace, identity, id, next))
}

/// An accepted finding of the look back with the digests of its verified
/// sources. The caller holds the catalog and the epoch of this assistant.
pub(crate) struct Finding<'a> {
    pub(crate) home: &'a Path,
    pub(crate) target: &'a Target,
    pub(crate) directory: &'a File,
    pub(crate) catalog: &'a PersonalUiaCatalog,
    pub(crate) record: &'a PersonalUiaRecord,
    pub(crate) epoch: NonZeroU64,
    pub(crate) text: &'a str,
    pub(crate) sources: &'a [ContentDigest],
    /// Whether every message behind it may still teach. Asked directly before
    /// the write, because the owner may exclude one at any time.
    pub(crate) teaches: &'a dyn Fn() -> bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    Waiting,
    /// It waits already, or the owner decided about it before.
    Duplicate,
    NoRoom,
    Screened,
    /// Memory, learning or the approval of the device is off.
    Closed,
}

/// Let a finding wait for the owner. It is never saved from here, whatever
/// the space approves. Takes the device grant and the store, never the
/// catalog or the epoch. Do not call this from another send-grant callback.
pub(crate) fn keep_finding(finding: &Finding<'_>) -> Result<Kept, HostError> {
    let place = Place {
        home: finding.home,
        target: finding.target,
        directory: finding.directory,
        catalog: finding.catalog,
        record: finding.record,
        epoch: finding.epoch,
    };
    if !place.remembers()? {
        return Ok(Kept::Closed);
    }
    let send = finding.target.current_send_grant()?;
    let binding = place.binding()?;
    finding.target.with_current_recall_grant(&send, || {
        found(
            &place.context(&send),
            binding,
            finding.text,
            finding.sources,
            || {
                place.recheck()?;
                (finding.teaches)().then_some(()).ok_or(HostError::Revoked)
            },
        )
    })
}

fn found(
    context: &Context<'_>,
    binding: ContentDigest,
    text: &str,
    sources: &[ContentDigest],
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<Kept, HostError> {
    let text = text.trim();
    let draft = Draft {
        fact: assistant_fact_name(text),
        text: text.to_owned(),
        sensitivity: Sensitivity::Unspecified,
        valid_until: None,
    };
    if sources.is_empty() || !screened(&draft) || looks_like_instruction(text) {
        return Ok(Kept::Screened);
    }
    let own = context.installed()?;
    let namespace = Namespace::new(own.catalog, own.member, Mode::Hosted)?;
    let mut store = match store::Store::existing(context.instance, &namespace, true) {
        Err(HostError::Revoked) => return Ok(Kept::Closed),
        store => store?,
    };
    let mut state = store.read()?;
    let Some((enrollment, until)) = saving(&state, context, binding)? else {
        return Ok(Kept::Closed);
    };
    // Without a target no space approved any learning.
    let Some(target) = enrollment
        .write_target(&state, context)?
        .filter(|target| target.learning != Learning::Off)
    else {
        return Ok(Kept::Closed);
    };
    let identity = &context.identity;
    let id = digest(&(
        "uia-space-candidate/v1",
        &namespace,
        identity,
        "look-back",
        sources,
        ContentDigest::of(text.as_bytes()),
    ))?;
    let kept = hold_finding(context, &mut state, &target, id, draft, Origin::LookBack)?;
    if kept != Kept::Waiting {
        return Ok(kept);
    }
    let next = mutations::increment(state.revision)?;
    let request = noted(&namespace, identity, &id, next)?;
    state.settle_candidate(
        request.to_string(),
        request,
        next,
        NonZeroU64::MIN,
        store.head(),
    )?;
    store.commit(&state, until, recheck)?;
    Ok(Kept::Waiting)
}

/// A fresh scan may see the same statement in many conversations. Its
/// identity stays fixed for the device and destination even if unrelated
/// messages have arrived since the owner last decided about it. The caller
/// commits all waiting suggestions together with one receipt of the evidence.
pub(super) fn stage_review(
    context: &Context<'_>,
    state: &mut State,
    target: &WriteTarget,
    text: &str,
    source: &ReviewSource,
) -> Result<Kept, HostError> {
    let Some(space) = target.space.as_ref() else {
        return Ok(Kept::Closed);
    };
    if target.state != Standing::Ready
        || target.learning == Learning::Off
        || context.now >= target.until
    {
        return Ok(Kept::Closed);
    }
    let text = text.trim();
    let draft = Draft {
        fact: assistant_fact_name(text),
        text: text.to_owned(),
        sensitivity: Sensitivity::Unspecified,
        valid_until: None,
    };
    if !screened(&draft) || looks_like_instruction(text) {
        return Ok(Kept::Screened);
    }
    let Some(id) = review_id(context, state, space, text)? else {
        return Ok(Kept::Duplicate);
    };
    hold_finding(
        context,
        state,
        target,
        id,
        draft,
        Origin::ChatReview {
            source: source.clone(),
        },
    )
}

/// Check prior decisions before the shortlist cap and before sharing excerpts.
/// The test never opens sealed facts, waiting candidates or dismissed text.
pub(super) fn review_id(
    context: &Context<'_>,
    state: &State,
    space: &str,
    text: &str,
) -> Result<Option<ContentDigest>, HostError> {
    let value = ContentDigest::of(text.as_bytes());
    let selected = state.online(space)?;
    if selected.shared || selected.external.is_some() {
        return Err(HostError::Revoked);
    }
    if selected
        .records
        .values()
        .any(|r| r.value.as_ref().is_some_and(|v| v.digest == value))
    {
        return Ok(None);
    }
    // A cached confirmation for an expired, unproven v1 candidate must not
    // match a newly reviewed example. Keep respecting prior owner decisions.
    let key = |version: &str| digest(&(version, &state.namespace, &context.identity, space, value));
    let seen = |id: &ContentDigest| -> Result<bool, HostError> {
        Ok(state.settled(&context.identity, id)?
            || state.waiting(&context.identity, id, context.now).is_some())
    };
    let id = key("uia-chat-review-candidate/v2")?;
    if seen(&id)? || seen(&key("uia-chat-review-candidate/v1")?)? {
        return Ok(None);
    }
    Ok(Some(id))
}

fn hold_finding(
    context: &Context<'_>,
    state: &mut State,
    target: &WriteTarget,
    id: ContentDigest,
    mut draft: Draft,
    origin: Origin,
) -> Result<Kept, HostError> {
    let identity = &context.identity;
    if state.settled(identity, &id)? || state.waiting(identity, &id, context.now).is_some() {
        return Ok(Kept::Duplicate);
    }
    state.expire_candidates(context.now);
    if state.candidates.len() >= ASSISTANT_MEMORY_CANDIDATES || !state.make_room(1, false) {
        return Ok(Kept::NoRoom);
    }
    if let Some(name) = target
        .space
        .as_deref()
        .and_then(|space| state.free_name(space, &draft.fact))
    {
        draft.fact = name;
    }
    let notice = Notice {
        id,
        origin,
        space: target.space.clone(),
        selection: target.selection,
        reason: Reason::LookBack,
        created: context.now,
        revision: NonZeroU64::MIN,
    };
    state.hold(context, notice, &draft)?;
    Ok(Kept::Waiting)
}

#[cfg(test)]
mod thread_tests {
    use harw_protocol::{project_memory::PartId, uia::AssistantInstanceId};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn the_same_message_in_another_conversation_is_another_one() -> TestResult {
        let node = harw_types::NodeId::try_from_str("owner")?;
        let key = AssistantInstanceKey {
            scope: harw_protocol::uia::AssistantScope {
                issuer: node,
                issuer_key_fingerprint: [1; 32],
                tenant: harw_types::TenantId::try_from_str("tenant")?,
                user_id: "maria".into(),
            },
            instance_id: AssistantInstanceId::parse("assistant-a")?,
        };
        let message = ItemId::try_from_str("message")?;
        let first = AssistantThreadId::parse("thread-1")?;
        let second = AssistantThreadId::parse("thread-2")?;
        let named = message_item(&key, Some(&first), &message)?;
        assert_eq!(message_item(&key, None, &message)?, message);
        assert_eq!(message_item(&key, Some(&first), &message)?, named);
        assert_ne!(named, message);
        assert_ne!(message_item(&key, Some(&second), &message)?, named);
        Ok(())
    }

    #[test]
    fn a_command_keeps_its_conversation_but_a_project_has_its_own_memory() -> TestResult {
        let parse = || {
            RememberDirective::parse("/remember I like tea.", &ItemId::from_str("request"))
                .ok_or("no command")
        };
        let thread = AssistantThreadId::parse("thread-1")?;
        assert!(
            parse()?
                .in_thread(None)
                .is_some_and(|row| row.thread.is_none())
        );
        assert!(
            parse()?
                .in_thread(Some(thread.clone()))
                .is_some_and(|row| row.thread == Some(thread))
        );
        let project = AssistantThreadId::for_project(&PartId::parse(&"a".repeat(64))?);
        assert!(parse()?.in_thread(Some(project)).is_none());
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;
