//! One sealed visit per connection.
//!
//! The host mints a random context and states its time. The client answers with
//! one signed envelope for exactly this context, which carries a random secret.
//! Both ends derive one record key per direction from it. Every visit makes new
//! cards, so cards renew without a step of their own; an expired visit needs a
//! new connection.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit, Nonce};
use harw_protocol::cloud_files_v2::{
    HostReply, KeyCard, MAX_CLEAR_MESSAGE, VisitContext, VisitHello, VisitOpen,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_session_remote::endpoint_credentials::{
    ClientVisitDestination, ClientVisitReservation, open_client_visit, seal_client_visit,
};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use crate::derive_key;
use crate::keys::{Arrival, CardError, FileKeys, FileRoute, PinnedCards, Side, verified_own};

/// Records per direction. A visit ends long before a counter could repeat.
pub const MAX_RECORDS: u64 = 1 << 32;

const RECORD_KEY: &[u8] = b"harw:cloud-files:record-key:v1\0";
const RECORD: &[u8] = b"harw:cloud-files:record:v1\0";
const COUNTER_BYTES: usize = 8;
const TAG_BYTES: usize = 16;
const WINDOW: u64 = 64;
/// In place of the request number, for records that answer no request.
const UNPROMPTED: u64 = u64::MAX;

const MAX_HELLOS: u8 = 3;
/// A client renews a card with less time than this left.
const MIN_LEFT_MS: u64 = 24 * 60 * 60 * 1000;
/// Tenant of the first card of a client that does not know its tenant yet. The
/// host then asks for a new card, unless this is really its name.
const UNKNOWN_TENANT: &str = "pending";

/// Says no more than needed. On the wire the host answers every one of these
/// with the uniform `FrameBody::Refused`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VisitError {
    #[error("file visit refused")]
    Refused,
    /// The visit is over for good. Only a new connection helps.
    #[error("file visit ended")]
    Ended,
    #[error("file message is too large")]
    TooBig,
    #[error("no random data available")]
    Random,
}

/// The last 64 counters. Bit `n` stands for `highest - n`.
#[derive(Default)]
struct Window {
    highest: Option<u64>,
    seen: u64,
}

impl Window {
    fn admits(&self, counter: u64) -> bool {
        match self.highest {
            Some(highest) if counter <= highest => {
                let age = highest - counter;
                age < WINDOW && self.seen & (1 << age) == 0
            }
            _ => true,
        }
    }

    /// Only for an authenticated counter that [`Self::admits`] allowed.
    fn mark(&mut self, counter: u64) {
        match self.highest {
            Some(highest) if counter <= highest => self.seen |= 1 << (highest - counter),
            highest => {
                let ahead = highest.map_or(WINDOW, |highest| counter - highest);
                self.seen = if ahead < WINDOW {
                    self.seen << ahead | 1
                } else {
                    1
                };
                self.highest = Some(counter);
            }
        }
    }
}

/// Record keys, counters and replay window of an open visit. A record is
/// `counter: u64 BE | ciphertext | tag`.
struct Records {
    /// Commitment of the visit: context, tenant and both cards.
    context: [u8; 32],
    side: Side,
    sealing: ChaCha20Poly1305,
    opening: ChaCha20Poly1305,
    sent: u64,
    received: Window,
}

/// Number of the direction in which `sender` seals.
fn direction(sender: Side) -> u8 {
    match sender {
        Side::Client => 1,
        Side::Host => 2,
    }
}

fn record_cipher(
    context: &[u8; 32],
    secret: &[u8; 32],
    sender: Side,
) -> Result<ChaCha20Poly1305, VisitError> {
    let key = derive_key(context, secret, &[RECORD_KEY, &[direction(sender)]])
        .ok_or(VisitError::Refused)?;
    ChaCha20Poly1305::new_from_slice(key.as_slice()).map_err(|_| VisitError::Refused)
}

/// The key serves one direction of one visit, so the counter alone is unique.
fn record_nonce(counter: u64) -> Nonce {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::from(nonce)
}

impl Records {
    fn new(
        commitment: &ContentDigest,
        secret: &[u8; 32],
        side: Side,
    ) -> Result<Self, VisitError> {
        let context = commitment.as_bytes();
        let other = match side {
            Side::Host => Side::Client,
            Side::Client => Side::Host,
        };
        Ok(Self {
            context: *context,
            side,
            sealing: record_cipher(context, secret, side)?,
            opening: record_cipher(context, secret, other)?,
            sent: 0,
            received: Window::default(),
        })
    }

    /// `answers` is not on the wire. The frame ID lies outside the seal, so
    /// without this binding a forwarder could swap two answers.
    fn aad(&self, sender: Side, counter: u64, answers: u64) -> Vec<u8> {
        [
            RECORD,
            &self.context,
            &[direction(sender)],
            &counter.to_be_bytes(),
            &answers.to_be_bytes(),
        ]
        .concat()
    }

    /// Returns the counter and the record.
    fn seal(&mut self, answers: u64, clear: &[u8]) -> Result<(u64, Vec<u8>), VisitError> {
        if clear.is_empty() {
            return Err(VisitError::Refused);
        }
        if clear.len() > MAX_CLEAR_MESSAGE {
            return Err(VisitError::TooBig);
        }
        let counter = self.sent;
        if counter >= MAX_RECORDS {
            return Err(VisitError::Ended);
        }
        // Counted before the key is used, so that no failure can repeat it.
        self.sent += 1;
        let aad = self.aad(self.side, counter, answers);
        let mut record = Vec::with_capacity(COUNTER_BYTES + clear.len() + TAG_BYTES);
        record.extend_from_slice(&counter.to_be_bytes());
        record.extend_from_slice(clear);
        let tag = self
            .sealing
            .encrypt_inout_detached(
                &record_nonce(counter),
                &aad,
                (&mut record[COUNTER_BYTES..]).into(),
            )
            .map_err(|_| VisitError::Refused)?;
        record.extend_from_slice(tag.as_slice());
        Ok((counter, record))
    }

    /// Returns the counter and the clear message. Nothing changes unless the
    /// record is authentic.
    fn open(
        &mut self,
        answers: u64,
        record: &[u8],
    ) -> Result<(u64, Zeroizing<Vec<u8>>), VisitError> {
        if self.received.highest == Some(MAX_RECORDS - 1) {
            return Err(VisitError::Ended);
        }
        let (counter, sealed) = record
            .split_first_chunk::<COUNTER_BYTES>()
            .ok_or(VisitError::Refused)?;
        if sealed.len() <= TAG_BYTES {
            return Err(VisitError::Refused);
        }
        if sealed.len() > MAX_CLEAR_MESSAGE + TAG_BYTES {
            return Err(VisitError::TooBig);
        }
        let counter = u64::from_be_bytes(*counter);
        if counter >= MAX_RECORDS || !self.received.admits(counter) {
            return Err(VisitError::Refused);
        }
        let sender = match self.side {
            Side::Host => Side::Client,
            Side::Client => Side::Host,
        };
        let aad = self.aad(sender, counter, answers);
        let mut clear = Zeroizing::new(sealed.to_vec());
        self.opening
            .decrypt_in_place(&record_nonce(counter), &aad, &mut *clear)
            .map_err(|_| VisitError::Refused)?;
        self.received.mark(counter);
        Ok((counter, clear))
    }
}

enum HostState {
    Idle,
    /// A context is out. `card` is the own card that was sent with it.
    Waiting {
        reservation: ClientVisitReservation,
        card: KeyCard,
    },
    Open {
        records: Records,
        valid_until_ms: u64,
    },
    Ended,
}

/// The host's end of the visit of one connection. All times are the host's.
pub struct HostVisit {
    keys: Arc<FileKeys>,
    /// Cards of the client.
    cards: PinnedCards,
    hellos: u8,
    state: HostState,
}

hide_content!(HostVisit, ClientVisit);

impl HostVisit {
    /// `issuer` is the key pinned for this client earlier, if any.
    pub fn new(
        keys: Arc<FileKeys>,
        route: FileRoute,
        issuer: Option<[u8; MESSAGE_PUBLIC_KEY_BYTES]>,
    ) -> Result<Self, VisitError> {
        if route.tenant.is_none() {
            return Err(VisitError::Refused);
        }
        Ok(Self {
            keys,
            cards: PinnedCards::new(route, Side::Client, issuer),
            hellos: 0,
            state: HostState::Idle,
        })
    }

    /// The pinned issuer key of the client, for the caller to store.
    #[must_use]
    pub fn issuer_key(&self) -> Option<&[u8; MESSAGE_PUBLIC_KEY_BYTES]> {
        self.cards.issuer_key()
    }

    /// Answer a hello with a new context. A client whose card has the wrong
    /// time or tenant gets the same answer, but its context opens nothing: it
    /// has to send another hello.
    pub fn hello(
        &mut self,
        hello: &VisitHello,
        arrival: Arrival<'_>,
        now_ms: u64,
    ) -> Result<VisitContext, VisitError> {
        match self.state {
            HostState::Open { .. } => return Err(VisitError::Refused),
            HostState::Ended => return Err(VisitError::Ended),
            HostState::Idle | HostState::Waiting { .. } => {}
        }
        if self.hellos >= MAX_HELLOS {
            return Err(VisitError::Refused);
        }
        self.hellos += 1;
        let card = self
            .keys
            .card(self.cards.route(), Side::Host, now_ms)
            .map_err(|_| VisitError::Refused)?;
        let reservation = ClientVisitReservation::mint().map_err(|_| VisitError::Random)?;
        let answer = VisitContext {
            card: card.clone(),
            context: reservation.context_id(),
            host_time_ms: now_ms,
        };
        self.state = match self.cards.accept(&hello.card, arrival, now_ms) {
            Ok(()) => HostState::Waiting { reservation, card },
            // The reservation is dropped here, so no envelope can open.
            Err(CardError::Restamp) => HostState::Idle,
            Err(CardError::Refused) => return Err(VisitError::Refused),
        };
        Ok(answer)
    }

    /// Open the visit and return the record that seals `HostReply::Opened`.
    /// Every attempt uses the context up. `current_grant` is asked again right
    /// before and after the secret is opened.
    pub fn open(
        &mut self,
        open: &VisitOpen,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
    ) -> Result<Vec<u8>, VisitError> {
        match self.state {
            HostState::Waiting { .. } => {}
            HostState::Ended => return Err(VisitError::Ended),
            HostState::Idle | HostState::Open { .. } => return Err(VisitError::Refused),
        }
        let HostState::Waiting { reservation, card } =
            std::mem::replace(&mut self.state, HostState::Idle)
        else {
            return Err(VisitError::Refused);
        };
        let refused = |_| VisitError::Refused;
        let host =
            verified_own(&card, self.cards.route(), Side::Host, now_ms).map_err(refused)?;
        let client = self.cards.verified(now_ms).map_err(refused)?;
        let key = self.keys.recipient().map_err(|_| VisitError::Refused)?;
        let (secret, commitment) = open_client_visit(
            reservation,
            &open.envelope,
            &client,
            &host,
            &key,
            now_ms,
            current_grant,
        )
        .map_err(|_| VisitError::Refused)?;
        let valid_until_ms = client.valid_until_ms().min(host.valid_until_ms());
        let mut records = Records::new(&commitment, &secret, Side::Host)?;
        let opened = HostReply::Opened
            .encode()
            .map_err(|_| VisitError::Refused)?;
        let (_, record) = records.seal(UNPROMPTED, &opened)?;
        self.state = HostState::Open {
            records,
            valid_until_ms,
        };
        Ok(record)
    }

    /// Open one request. The number identifies it for [`Self::seal_record`].
    pub fn open_record(
        &mut self,
        record: &[u8],
        now_ms: u64,
    ) -> Result<(u64, Zeroizing<Vec<u8>>), VisitError> {
        self.records(now_ms)?.open(UNPROMPTED, record)
    }

    /// Seal the answer to the request with the number `answers`.
    pub fn seal_record(
        &mut self,
        answers: u64,
        clear: &[u8],
        now_ms: u64,
    ) -> Result<Vec<u8>, VisitError> {
        let records = self.records(now_ms)?;
        if answers >= MAX_RECORDS {
            return Err(VisitError::Refused);
        }
        records.seal(answers, clear).map(|(_, record)| record)
    }

    /// The open visit. An expired card ends it and drops its keys.
    fn records(&mut self, now_ms: u64) -> Result<&mut Records, VisitError> {
        if matches!(self.state, HostState::Open { valid_until_ms, .. } if now_ms >= valid_until_ms)
        {
            self.state = HostState::Ended;
        }
        match &mut self.state {
            HostState::Open { records, .. } => Ok(records),
            HostState::Ended => Err(VisitError::Ended),
            HostState::Idle | HostState::Waiting { .. } => Err(VisitError::Refused),
        }
    }
}

enum ClientState {
    /// The hello is out.
    Greeting,
    /// The envelope is out. The host has not proved yet that it could open it.
    Opening {
        records: Records,
        deadline: Instant,
    },
    Open {
        records: Records,
        deadline: Instant,
    },
    Ended,
}

/// The next frame of the client.
#[derive(Debug)]
pub enum ClientStep {
    /// The first card had the wrong time or tenant.
    HelloAgain(VisitHello),
    Open(VisitOpen),
}

/// The client's end of the visit of one connection.
pub struct ClientVisit {
    keys: Arc<FileKeys>,
    /// Cards of the host.
    cards: PinnedCards,
    own: KeyCard,
    greeted_again: bool,
    state: ClientState,
}

fn client_card(
    keys: &FileKeys,
    route: &FileRoute,
    now_ms: u64,
) -> Result<KeyCard, VisitError> {
    let mut route = route.clone();
    route
        .tenant
        .get_or_insert_with(|| UNKNOWN_TENANT.to_owned());
    keys.card(&route, Side::Client, now_ms)
        .map_err(|_| VisitError::Refused)
}

impl ClientVisit {
    /// `issuer` is the key pinned for this host earlier, if any. `now_ms` is
    /// the client's own clock and only stamps this first card; from then on the
    /// host's time counts.
    pub fn start(
        keys: Arc<FileKeys>,
        route: FileRoute,
        issuer: Option<[u8; MESSAGE_PUBLIC_KEY_BYTES]>,
        now_ms: u64,
    ) -> Result<(Self, VisitHello), VisitError> {
        let own = client_card(&keys, &route, now_ms)?;
        let hello = VisitHello { card: own.clone() };
        let visit = Self {
            keys,
            cards: PinnedCards::new(route, Side::Host, issuer),
            own,
            greeted_again: false,
            state: ClientState::Greeting,
        };
        Ok((visit, hello))
    }

    /// The tenant, known at the latest after the host's first card. For the
    /// caller to store.
    #[must_use]
    pub fn tenant(&self) -> Option<&str> {
        self.cards.tenant()
    }

    /// The pinned issuer key of the host, for the caller to store.
    #[must_use]
    pub fn issuer_key(&self) -> Option<&[u8; MESSAGE_PUBLIC_KEY_BYTES]> {
        self.cards.issuer_key()
    }

    /// Answer the host's context.
    pub fn answer(
        &mut self,
        context: &VisitContext,
        arrival: Arrival<'_>,
    ) -> Result<ClientStep, VisitError> {
        match self.state {
            ClientState::Greeting => {}
            ClientState::Ended => return Err(VisitError::Ended),
            ClientState::Opening { .. } | ClientState::Open { .. } => {
                return Err(VisitError::Refused);
            }
        }
        let now_ms = context.host_time_ms;
        self.cards
            .accept(&context.card, arrival, now_ms)
            .map_err(|_| VisitError::Refused)?;
        let route = self.cards.route();
        let own = verified_own(&self.own, route, Side::Client, now_ms)
            .ok()
            .filter(|own| own.valid_until_ms().saturating_sub(now_ms) >= MIN_LEFT_MS);
        let Some(own) = own else {
            if self.greeted_again {
                return Err(VisitError::Refused);
            }
            let card = client_card(&self.keys, route, now_ms)?;
            self.own = card.clone();
            self.greeted_again = true;
            return Ok(ClientStep::HelloAgain(VisitHello { card }));
        };
        let host = self
            .cards
            .verified(now_ms)
            .map_err(|_| VisitError::Refused)?;
        let mut secret = Zeroizing::new([0_u8; 32]);
        getrandom::fill(secret.as_mut_slice()).map_err(|_| VisitError::Random)?;
        let destination = ClientVisitDestination {
            client: &own,
            host: &host,
            context_id: context.context,
        };
        let signer = self.keys.signer().map_err(|_| VisitError::Refused)?;
        let envelope = seal_client_visit(&destination, &signer, &secret, now_ms)
            .map_err(|_| VisitError::Refused)?;
        let commitment = destination.commitment().map_err(|_| VisitError::Refused)?;
        let records = Records::new(&commitment, &secret, Side::Client)?;
        let left_ms = own
            .valid_until_ms()
            .min(host.valid_until_ms())
            .checked_sub(now_ms)
            .ok_or(VisitError::Refused)?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(left_ms))
            .ok_or(VisitError::Refused)?;
        self.state = ClientState::Opening { records, deadline };
        Ok(ClientStep::Open(VisitOpen { envelope }))
    }

    /// Accept the host's first record. It proves that the host holds the
    /// receiving key of its card. Only then can requests be sealed.
    pub fn opened(&mut self, record: &[u8]) -> Result<(), VisitError> {
        self.end_expired();
        let clear = match &mut self.state {
            ClientState::Opening { records, .. } => records.open(UNPROMPTED, record)?.1,
            ClientState::Ended => return Err(VisitError::Ended),
            ClientState::Greeting | ClientState::Open { .. } => return Err(VisitError::Refused),
        };
        let opened = matches!(HostReply::decode(&clear), Ok(HostReply::Opened));
        match std::mem::replace(&mut self.state, ClientState::Ended) {
            ClientState::Opening { records, deadline } if opened => {
                self.state = ClientState::Open { records, deadline };
                Ok(())
            }
            // The host itself said something else.
            _ => Err(VisitError::Refused),
        }
    }

    /// Seal one request. The number belongs to its answer and is needed for
    /// [`Self::open_record`].
    pub fn seal_record(&mut self, clear: &[u8]) -> Result<(u64, Vec<u8>), VisitError> {
        self.records()?.seal(UNPROMPTED, clear)
    }

    /// Open the answer to the request with the number `answers`.
    pub fn open_record(
        &mut self,
        answers: u64,
        record: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, VisitError> {
        let records = self.records()?;
        if answers >= MAX_RECORDS {
            return Err(VisitError::Refused);
        }
        records.open(answers, record).map(|(_, clear)| clear)
    }

    fn end_expired(&mut self) {
        let (ClientState::Opening { deadline, .. } | ClientState::Open { deadline, .. }) =
            &self.state
        else {
            return;
        };
        if Instant::now() >= *deadline {
            self.state = ClientState::Ended;
        }
    }

    fn records(&mut self) -> Result<&mut Records, VisitError> {
        self.end_expired();
        match &mut self.state {
            ClientState::Open { records, .. } => Ok(records),
            ClientState::Ended => Err(VisitError::Ended),
            ClientState::Greeting | ClientState::Opening { .. } => Err(VisitError::Refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::keys::tests::{DAY, NOW, TestResult, direct, keys, route};

    fn host() -> TestResult<HostVisit> {
        Ok(HostVisit::new(
            Arc::new(keys(1)?),
            route(Some("tenant"))?,
            None,
        )?)
    }

    fn client(tenant: Option<&str>, clock_ms: u64) -> TestResult<(ClientVisit, VisitHello)> {
        Ok(ClientVisit::start(
            Arc::new(keys(10)?),
            route(tenant)?,
            None,
            clock_ms,
        )?)
    }

    /// Runs the visit up to the envelope and counts the additional hellos.
    fn envelope(
        host: &mut HostVisit,
        client: &mut ClientVisit,
        mut hello: VisitHello,
    ) -> TestResult<(VisitOpen, u8)> {
        let ends = route(None)?;
        let mut again = 0;
        loop {
            let context = host.hello(&hello, direct(&ends.client), NOW)?;
            match client.answer(&context, direct(&ends.host))? {
                ClientStep::Open(open) => return Ok((open, again)),
                ClientStep::HelloAgain(next) => {
                    again += 1;
                    hello = next;
                }
            }
        }
    }

    fn open_visit() -> TestResult<(HostVisit, ClientVisit)> {
        let mut host = host()?;
        let (mut client, hello) = client(Some("tenant"), NOW)?;
        let (open, again) = envelope(&mut host, &mut client, hello)?;
        assert_eq!(again, 0);
        let opened = host.open(&open, NOW, || true)?;
        client.opened(&opened)?;
        Ok((host, client))
    }

    #[test]
    fn complete_visit_carries_records_both_ways() -> TestResult {
        let mut host = host()?;
        let (mut client, hello) = client(Some("tenant"), NOW)?;
        let (open, _) = envelope(&mut host, &mut client, hello)?;
        assert_eq!(client.seal_record(b"early").err(), Some(VisitError::Refused));
        let opened = host.open(&open, NOW, || true)?;
        assert_eq!(client.seal_record(b"early").err(), Some(VisitError::Refused));
        let mut forged = opened.clone();
        forged[9] ^= 1;
        assert_eq!(client.opened(&forged), Err(VisitError::Refused));
        client.opened(&opened)?;
        assert_eq!(client.opened(&opened), Err(VisitError::Refused));

        for text in [&b"first"[..], b"second"] {
            let (number, request) = client.seal_record(text)?;
            let (seen, clear) = host.open_record(&request, NOW)?;
            assert_eq!((seen, clear.as_slice()), (number, text));
            let answer = host.seal_record(seen, b"answer", NOW)?;
            assert_eq!(client.open_record(number, &answer)?.as_slice(), b"answer");
        }
        assert_eq!(client.tenant(), Some("tenant"));
        assert!(client.issuer_key().is_some() && host.issuer_key().is_some());
        assert_eq!(
            format!("{host:?} {client:?}"),
            "HostVisit(..) ClientVisit(..)"
        );
        Ok(())
    }

    #[test]
    fn wrong_client_clock_and_unknown_tenant_do_not_block() -> TestResult {
        for (tenant, clock_ms, hellos) in [
            (Some("tenant"), NOW + DAY, 1),
            (Some("tenant"), NOW - DAY, 0),
            (Some("tenant"), NOW - 300 * DAY, 1),
            (None, NOW, 1),
        ] {
            let mut host = host()?;
            let (mut client, hello) = client(tenant, clock_ms)?;
            let (open, again) = envelope(&mut host, &mut client, hello)?;
            assert_eq!(again, hellos);
            client.opened(&host.open(&open, NOW, || true)?)?;
            assert_eq!(client.tenant(), Some("tenant"));
        }
        assert!(HostVisit::new(Arc::new(keys(1)?), route(None)?, None).is_err());
        Ok(())
    }

    #[test]
    fn a_context_for_a_new_card_opens_nothing() -> TestResult {
        let ends = route(Some("tenant"))?;
        let mut host = host()?;
        let (mut early, early_hello) = client(Some("tenant"), NOW + DAY)?;
        let (_, good_hello) = client(Some("tenant"), NOW)?;
        host.hello(&good_hello, direct(&ends.client), NOW)?;
        let context = host.hello(&early_hello, direct(&ends.client), NOW)?;
        assert!(matches!(host.state, HostState::Idle));
        // A client that skips the second hello gets nothing.
        early.own = good_hello.card.clone();
        let ClientStep::Open(open) = early.answer(&context, direct(&ends.host))? else {
            return Err("envelope expected".into());
        };
        assert_eq!(
            host.open(&open, NOW, || true).err(),
            Some(VisitError::Refused)
        );
        Ok(())
    }

    #[test]
    fn client_greets_again_only_once() -> TestResult {
        let ends = route(Some("tenant"))?;
        let mut host = host()?;
        let (mut client, hello) = client(Some("tenant"), NOW + DAY)?;
        let context = host.hello(&hello, direct(&ends.client), NOW)?;
        let ClientStep::HelloAgain(_) = client.answer(&context, direct(&ends.host))? else {
            return Err("second hello expected".into());
        };
        let later = NOW + 30 * DAY;
        let context = VisitContext {
            card: keys(1)?.card(&ends, Side::Host, later)?,
            context: [5; 32],
            host_time_ms: later,
        };
        assert_eq!(
            client.answer(&context, direct(&ends.host)).err(),
            Some(VisitError::Refused)
        );
        Ok(())
    }

    #[test]
    fn an_envelope_opens_once_and_only_its_own_context() -> TestResult {
        let ends = route(Some("tenant"))?;
        let mut host = host()?;
        let (mut client_visit, hello) = client(Some("tenant"), NOW)?;
        let (open, _) = envelope(&mut host, &mut client_visit, hello.clone())?;

        let mut other = self::host()?;
        other.hello(&hello, direct(&ends.client), NOW)?;
        assert_eq!(
            other.open(&open, NOW, || true).err(),
            Some(VisitError::Refused)
        );

        host.open(&open, NOW, || true)?;
        assert_eq!(
            host.open(&open, NOW, || true).err(),
            Some(VisitError::Refused)
        );

        // A failed attempt uses the context up as well.
        let mut host = self::host()?;
        let (mut client_visit, hello) = client(Some("tenant"), NOW)?;
        let (open, _) = envelope(&mut host, &mut client_visit, hello)?;
        let mut damaged = open.clone();
        if let Some(last) = damaged.envelope.last_mut() {
            *last ^= 1;
        }
        assert!(host.open(&damaged, NOW, || true).is_err());
        assert!(host.open(&open, NOW, || true).is_err());
        Ok(())
    }

    #[test]
    fn grant_withdrawn_while_opening_is_refused() -> TestResult {
        for allowed in 0..3 {
            let mut host = host()?;
            let (mut client, hello) = client(Some("tenant"), NOW)?;
            let (open, _) = envelope(&mut host, &mut client, hello)?;
            let asked = Cell::new(0);
            let grant = || {
                asked.set(asked.get() + 1);
                asked.get() <= allowed
            };
            assert_eq!(host.open(&open, NOW, grant).err(), Some(VisitError::Refused));
            assert!(host.open(&open, NOW, || true).is_err());
        }
        Ok(())
    }

    #[test]
    fn hellos_are_limited_and_cannot_touch_an_open_visit() -> TestResult {
        let ends = route(Some("tenant"))?;
        let (mut host, mut client_visit) = open_visit()?;
        let (_, hello) = client(Some("tenant"), NOW)?;
        assert_eq!(
            host.hello(&hello, direct(&ends.client), NOW).err(),
            Some(VisitError::Refused)
        );
        let (number, request) = client_visit.seal_record(b"still open")?;
        assert_eq!(host.open_record(&request, NOW)?.0, number);

        let mut host = self::host()?;
        for _ in 0..3 {
            host.hello(&hello, direct(&ends.client), NOW)?;
        }
        assert_eq!(
            host.hello(&hello, direct(&ends.client), NOW).err(),
            Some(VisitError::Refused)
        );
        Ok(())
    }

    #[test]
    fn direction_and_request_number_are_bound() -> TestResult {
        let (mut host, mut client) = open_visit()?;
        let (first, first_request) = client.seal_record(b"first")?;
        let (second, second_request) = client.seal_record(b"second")?;
        assert_eq!(
            client.open_record(first, &first_request).err(),
            Some(VisitError::Refused)
        );
        host.open_record(&first_request, NOW)?;
        host.open_record(&second_request, NOW)?;
        let first_answer = host.seal_record(first, b"one", NOW)?;
        let second_answer = host.seal_record(second, b"two", NOW)?;
        assert_eq!(
            host.open_record(&first_answer, NOW).err(),
            Some(VisitError::Refused)
        );
        assert!(client.open_record(first, &second_answer).is_err());
        assert!(client.open_record(second, &first_answer).is_err());
        assert_eq!(client.open_record(second, &second_answer)?.as_slice(), b"two");
        assert_eq!(client.open_record(first, &first_answer)?.as_slice(), b"one");
        assert!(host.seal_record(UNPROMPTED, b"x", NOW).is_err());
        assert!(host.seal_record(MAX_RECORDS, b"x", NOW).is_err());
        Ok(())
    }

    #[test]
    fn replay_window_admits_each_recent_record_once() -> TestResult {
        let (mut host, mut client) = open_visit()?;
        let mut requests = Vec::new();
        for _ in 0..70 {
            requests.push(client.seal_record(b"request")?.1);
        }
        host.open_record(&requests[1], NOW)?;
        host.open_record(&requests[0], NOW)?;

        // A forged high counter must not move the window.
        let mut forged = requests[2].clone();
        forged[..8].copy_from_slice(&(MAX_RECORDS - 1).to_be_bytes());
        assert_eq!(
            host.open_record(&forged, NOW).err(),
            Some(VisitError::Refused)
        );
        host.open_record(&requests[2], NOW)?;

        host.open_record(&requests[69], NOW)?;
        host.open_record(&requests[6], NOW)?;
        for index in [5, 6, 69, 0] {
            assert_eq!(
                host.open_record(&requests[index], NOW).err(),
                Some(VisitError::Refused)
            );
        }
        host.open_record(&requests[68], NOW)?;
        Ok(())
    }

    #[test]
    fn record_sizes_are_checked() -> TestResult {
        let (mut host, mut client) = open_visit()?;
        assert_eq!(client.seal_record(b"").err(), Some(VisitError::Refused));
        let long = vec![7; MAX_CLEAR_MESSAGE + 1];
        assert_eq!(client.seal_record(&long).err(), Some(VisitError::TooBig));
        let (_, request) = client.seal_record(&long[1..])?;
        assert_eq!(host.open_record(&request, NOW)?.1.len(), MAX_CLEAR_MESSAGE);
        for (len, error) in [
            (0, VisitError::Refused),
            (COUNTER_BYTES + TAG_BYTES, VisitError::Refused),
            (request.len() + 1, VisitError::TooBig),
        ] {
            assert_eq!(host.open_record(&vec![0; len], NOW).err(), Some(error));
        }
        Ok(())
    }

    #[test]
    fn expired_card_ends_the_visit() -> TestResult {
        let (mut host, mut client) = open_visit()?;
        let (number, request) = client.seal_record(b"request")?;
        host.open_record(&request, NOW + 6 * DAY)?;
        assert_eq!(
            host.seal_record(number, b"late", NOW + 7 * DAY).err(),
            Some(VisitError::Ended)
        );
        assert_eq!(
            host.seal_record(number, b"late", NOW).err(),
            Some(VisitError::Ended)
        );
        if let ClientState::Open { deadline, .. } = &mut client.state {
            *deadline = Instant::now();
        }
        assert_eq!(client.seal_record(b"late").err(), Some(VisitError::Ended));
        assert!(matches!(client.state, ClientState::Ended));
        Ok(())
    }

    #[test]
    fn counters_stop_at_the_limit() -> TestResult {
        let (mut host, mut client) = open_visit()?;
        if let ClientState::Open { records, .. } = &mut client.state {
            records.sent = MAX_RECORDS - 2;
        }
        let (_, before) = client.seal_record(b"before")?;
        let (_, last) = client.seal_record(b"last")?;
        for _ in 0..2 {
            assert_eq!(client.seal_record(b"more").err(), Some(VisitError::Ended));
        }
        host.open_record(&last, NOW)?;
        assert_eq!(
            host.open_record(&before, NOW).err(),
            Some(VisitError::Ended)
        );
        Ok(())
    }
}
