//! File keys of one end and the pinned cards of the other end.

use std::num::{NonZeroU32, NonZeroU64};

use harw_protocol::cloud_files_v2::KeyCard;
use harw_protocol::e2ee::SealedControlPlane;
use harw_protocol::e2ee::credential::{
    EndpointPurposes, EndpointRole, MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS, MESSAGE_PUBLIC_KEY_BYTES,
    SignedEndpointCredential,
};
use harw_session_remote::endpoint_credentials::{
    EndpointEnrollment, EndpointIssue, EndpointIssuer, EndpointIssuerPin, EndpointScope,
    EndpointUse, SealedMessageSigner, SealedRecipientKey, VerifiedEndpointCredential,
};
use harw_types::NodeId;
use zeroize::Zeroizing;

const MAGIC: &[u8; 4] = b"HFK1";
const SEED_BYTES: usize = 32;
const SECRET_BYTES: usize = MAGIC.len() + 3 * SEED_BYTES;

const ISSUER: &str = "harw-files";
const VERSION: NonZeroU32 = NonZeroU32::MIN;
const REVISION: NonZeroU64 = NonZeroU64::MIN;
/// Cards start earlier than their time stamp, so that small clock differences
/// do not matter.
const EARLY_MS: u64 = 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error("invalid file keys or route")]
    Invalid,
    #[error("no random data available")]
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CardError {
    #[error("file key card refused")]
    Refused,
    /// Correctly signed by the right end, but for another tenant or time. The
    /// other end may send a new card.
    #[error("file key card needs a new stamp")]
    Restamp,
}

/// One end of a connection: its node and the fingerprint of its node key.
#[derive(Clone, PartialEq, Eq)]
pub struct FileEnd {
    pub node: NodeId,
    pub fingerprint: [u8; 32],
}

/// Both ends and the tenant of one connection.
///
/// It comes from the authentication of the connection, never from a message.
/// The host always knows the tenant. A client may not know it yet, because no
/// field of the handshake states it, and then learns it from the host's card on
/// a direct connection.
#[derive(Clone)]
pub struct FileRoute {
    pub host: FileEnd,
    pub client: FileEnd,
    pub tenant: Option<String>,
}

impl FileRoute {
    fn end(&self, side: Side) -> &FileEnd {
        match side {
            Side::Host => &self.host,
            Side::Client => &self.client,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Host,
    Client,
}

impl Side {
    pub(crate) fn other(self) -> Self {
        match self {
            Self::Host => Self::Client,
            Self::Client => Self::Host,
        }
    }
}

/// How a card reached this end.
#[derive(Clone, Copy)]
pub enum Arrival<'a> {
    /// Over a mutually authenticated connection with exactly this peer.
    Direct {
        node: &'a NodeId,
        fingerprint: &'a [u8; 32],
    },
    /// Through something that only forwards frames.
    Relayed,
}

/// The private file keys of one end. The envelope requires issuer, signing and
/// receiving key to differ.
pub struct FileKeys {
    issuer: Zeroizing<[u8; SEED_BYTES]>,
    signing: Zeroizing<[u8; SEED_BYTES]>,
    receiving: Zeroizing<[u8; SEED_BYTES]>,
}

hide_content!(FileEnd, FileRoute, FileKeys, PinnedCards);

impl FileKeys {
    pub fn generate() -> Result<Self, KeyError> {
        let seed = || -> Result<_, KeyError> {
            let mut seed = Zeroizing::new([0_u8; SEED_BYTES]);
            getrandom::fill(seed.as_mut_slice()).map_err(|_| KeyError::Random)?;
            Ok(seed)
        };
        Self {
            issuer: seed()?,
            signing: seed()?,
            receiving: seed()?,
        }
        .checked()
    }

    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let seeds = bytes
            .strip_prefix(MAGIC)
            .filter(|_| bytes.len() == SECRET_BYTES)
            .ok_or(KeyError::Invalid)?;
        let seed = |index: usize| {
            let mut seed = Zeroizing::new([0_u8; SEED_BYTES]);
            seed.copy_from_slice(&seeds[index * SEED_BYTES..][..SEED_BYTES]);
            seed
        };
        Self {
            issuer: seed(0),
            signing: seed(1),
            receiving: seed(2),
        }
        .checked()
    }

    /// `HFK1 | issuer | signing | receiving`. A secret: the caller stores it
    /// only encrypted or readable by its owner alone.
    #[must_use]
    pub fn to_secret_bytes(&self) -> Zeroizing<Vec<u8>> {
        let mut bytes = Zeroizing::new(Vec::<u8>::with_capacity(SECRET_BYTES));
        bytes.extend_from_slice(MAGIC);
        for seed in [&self.issuer, &self.signing, &self.receiving] {
            bytes.extend_from_slice(seed.as_slice());
        }
        bytes
    }

    fn checked(self) -> Result<Self, KeyError> {
        let zero = [0; SEED_BYTES];
        if *self.issuer == zero
            || *self.signing == zero
            || *self.receiving == zero
            || *self.issuer == *self.signing
            || *self.issuer == *self.receiving
            || *self.signing == *self.receiving
        {
            return Err(KeyError::Invalid);
        }
        Ok(self)
    }

    /// A new card of this end: its issuer key and a credential signed by it.
    pub fn card(&self, route: &FileRoute, side: Side, now_ms: u64) -> Result<KeyCard, KeyError> {
        let end = route.end(side);
        let scope = card_scope(route, route.tenant.as_deref().ok_or(KeyError::Invalid)?);
        let not_before_ms = now_ms.checked_sub(EARLY_MS).ok_or(KeyError::Invalid)?;
        let not_after_ms = not_before_ms
            .checked_add(MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS)
            .ok_or(KeyError::Invalid)?;
        let issuer = EndpointIssuer::from_seed(scope, ISSUER, VERSION, &self.issuer)
            .map_err(|_| KeyError::Invalid)?;
        let credential = issuer
            .issue(&EndpointIssue {
                logical_id: end.node.as_str(),
                node_id: &end.node,
                transport_fingerprint: end.fingerprint,
                role: EndpointRole::Device,
                recipient_version: VERSION,
                recipient_public_key: self.recipient()?.public_key(),
                signing_version: VERSION,
                signing_public_key: self.signer()?.public_key(),
                purposes: EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL)
                    .map_err(|_| KeyError::Invalid)?,
                not_before_ms,
                not_after_ms,
                enrollment_revision: REVISION,
                policy_revision: REVISION,
                serial: NonZeroU64::MIN,
            })
            .map_err(|_| KeyError::Invalid)?;
        let mut bytes = issuer.public_key().to_vec();
        bytes.extend_from_slice(&credential);
        KeyCard::new(bytes).map_err(|_| KeyError::Invalid)
    }

    pub(crate) fn signer(&self) -> Result<SealedMessageSigner, KeyError> {
        SealedMessageSigner::from_seed(VERSION, &self.signing).map_err(|_| KeyError::Invalid)
    }

    pub(crate) fn recipient(&self) -> Result<SealedRecipientKey, KeyError> {
        SealedRecipientKey::from_seed(VERSION, &self.receiving).map_err(|_| KeyError::Invalid)
    }
}

/// Both cards of a connection are issued below the host's node.
fn card_scope<'a>(route: &'a FileRoute, tenant: &'a str) -> EndpointScope<'a> {
    EndpointScope {
        deployment: route.host.node.as_str(),
        tenant,
        plane: SealedControlPlane::Client,
    }
}

/// Issuer key and signed credential of a card.
fn split_card(card: &KeyCard) -> Result<(&[u8; MESSAGE_PUBLIC_KEY_BYTES], &[u8]), CardError> {
    card.as_bytes().split_first_chunk().ok_or(CardError::Refused)
}

/// Checks a card of `side` against the route, under the issuer key that it
/// carries. Whether that issuer is the right one is decided by [`PinnedCards`].
fn verify_card<'card>(
    card: &'card KeyCard,
    route: &FileRoute,
    side: Side,
    tenant: &str,
    now_ms: u64,
) -> Result<VerifiedEndpointCredential<'card>, CardError> {
    let (issuer_key, credential) = split_card(card)?;
    let signed = SignedEndpointCredential::decode(credential).map_err(|_| CardError::Refused)?;
    let end = route.end(side);
    let scope = card_scope(route, tenant);
    let pin = EndpointIssuerPin::from_public_key(scope, ISSUER, VERSION, issuer_key)
        .map_err(|_| CardError::Refused)?;
    pin.verify(
        credential,
        &EndpointEnrollment {
            scope,
            // Digest and end of validity come from the card itself. Nobody
            // else enrolls it: each end issues its own card, and the trust
            // comes from the authenticated connection that pins its issuer.
            // Everything else is fixed or known from the route.
            credential_digest: signed.digest(),
            valid_until_ms: signed.credential().not_after_ms,
            logical_id: end.node.as_str(),
            node_id: &end.node,
            transport_fingerprint: end.fingerprint,
            role: &EndpointRole::Device,
            recipient_version: VERSION,
            signing_version: VERSION,
            enrollment_revision: REVISION.get(),
            policy_revision: REVISION.get(),
        },
        EndpointUse::SealedControl,
        now_ms,
    )
    .map_err(|_| CardError::Refused)
}

/// Checks the card that this end made for itself.
pub(crate) fn verified_own<'card>(
    card: &'card KeyCard,
    route: &FileRoute,
    side: Side,
    now_ms: u64,
) -> Result<VerifiedEndpointCredential<'card>, CardError> {
    let tenant = route.tenant.as_deref().ok_or(CardError::Refused)?;
    verify_card(card, route, side, tenant, now_ms)
}

/// The issuer key and the newest card of one other end.
pub struct PinnedCards {
    route: FileRoute,
    other: Side,
    issuer: Option<Box<[u8; MESSAGE_PUBLIC_KEY_BYTES]>>,
    current: Option<KeyCard>,
}

impl PinnedCards {
    /// `issuer` is the key that the caller stored after an earlier connection
    /// with exactly this end.
    #[must_use]
    pub fn new(
        route: FileRoute,
        other: Side,
        issuer: Option<[u8; MESSAGE_PUBLIC_KEY_BYTES]>,
    ) -> Self {
        Self {
            route,
            other,
            issuer: issuer.map(Box::new),
            current: None,
        }
    }

    /// The pinned issuer key, for the caller to store.
    #[must_use]
    pub fn issuer_key(&self) -> Option<&[u8; MESSAGE_PUBLIC_KEY_BYTES]> {
        self.issuer.as_deref()
    }

    #[must_use]
    pub fn current(&self) -> Option<&KeyCard> {
        self.current.as_ref()
    }

    #[must_use]
    pub fn tenant(&self) -> Option<&str> {
        self.route.tenant.as_deref()
    }

    pub(crate) fn route(&self) -> &FileRoute {
        &self.route
    }

    /// Accept a card of the other end. Nothing changes unless this returns
    /// `Ok`.
    pub fn accept(
        &mut self,
        card: &KeyCard,
        arrival: Arrival<'_>,
        now_ms: u64,
    ) -> Result<(), CardError> {
        use CardError::{Refused, Restamp};
        let (issuer_key, credential) = split_card(card)?;
        match arrival {
            Arrival::Direct { node, fingerprint } => {
                let end = self.route.end(self.other);
                if *node != end.node || *fingerprint != end.fingerprint {
                    return Err(Refused);
                }
            }
            Arrival::Relayed => {
                if self.tenant().is_none() || self.issuer_key() != Some(issuer_key) {
                    return Err(Refused);
                }
            }
        }
        let signed = SignedEndpointCredential::decode(credential).map_err(|_| Refused)?;
        let claimed = signed.credential();
        let tenant = match (self.tenant(), self.other) {
            (Some(tenant), _) => tenant,
            // Only a client learns its tenant, and only from its host.
            (None, Side::Host) => claimed.tenant.as_str(),
            (None, Side::Client) => return Err(Refused),
        };
        if verify_card(card, &self.route, self.other, tenant, now_ms).is_err() {
            // Right apart from its own tenant and time, or refused.
            verify_card(
                card,
                &self.route,
                self.other,
                &claimed.tenant,
                claimed.not_before_ms,
            )?;
            return Err(Restamp);
        }
        if claimed.not_after_ms.saturating_sub(claimed.not_before_ms)
            > MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS
        {
            return Err(Refused);
        }
        let tenant = Some(tenant.to_owned());
        self.route.tenant = tenant;
        self.issuer = Some(Box::new(*issuer_key));
        self.current = Some(card.clone());
        Ok(())
    }

    /// Checks the current card again at `now_ms`.
    pub(crate) fn verified(
        &self,
        now_ms: u64,
    ) -> Result<VerifiedEndpointCredential<'_>, CardError> {
        let card = self.current().ok_or(CardError::Refused)?;
        let tenant = self.tenant().ok_or(CardError::Refused)?;
        verify_card(card, &self.route, self.other, tenant, now_ms)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub(crate) const NOW: u64 = 1_790_000_000_000;
    pub(crate) const DAY: u64 = 24 * 60 * 60 * 1000;

    /// Fixed keys; `seed` must differ by at least three.
    pub(crate) fn keys(seed: u8) -> TestResult<FileKeys> {
        let mut bytes = MAGIC.to_vec();
        for seed in [seed, seed + 1, seed + 2] {
            bytes.extend_from_slice(&[seed; SEED_BYTES]);
        }
        Ok(FileKeys::from_secret_bytes(&bytes)?)
    }

    pub(crate) fn route(tenant: Option<&str>) -> TestResult<FileRoute> {
        Ok(FileRoute {
            host: FileEnd {
                node: NodeId::try_from_str("host-1")?,
                fingerprint: [0xa1; 32],
            },
            client: FileEnd {
                node: NodeId::try_from_str("phone-1")?,
                fingerprint: [0xa2; 32],
            },
            tenant: tenant.map(str::to_owned),
        })
    }

    pub(crate) fn direct(end: &FileEnd) -> Arrival<'_> {
        Arrival::Direct {
            node: &end.node,
            fingerprint: &end.fingerprint,
        }
    }

    #[test]
    fn secret_bytes_round_trip_and_reject_other_input() -> TestResult {
        let generated = FileKeys::generate()?;
        let bytes = generated.to_secret_bytes();
        assert_eq!(bytes.len(), 100);
        let restored = FileKeys::from_secret_bytes(&bytes)?;
        assert_eq!(*restored.to_secret_bytes(), *bytes);
        assert_eq!(format!("{restored:?}"), "FileKeys(..)");

        let mut wrong_magic = bytes.to_vec();
        wrong_magic[3] = b'2';
        let mut longer = bytes.to_vec();
        longer.push(1);
        let mut equal = bytes.to_vec();
        equal.copy_within(4..36, 68);
        let mut zero = bytes.to_vec();
        zero[36..68].fill(0);
        for refused in [&wrong_magic, &longer, &equal, &zero, &bytes[..99].to_vec()] {
            assert_eq!(
                FileKeys::from_secret_bytes(refused).err(),
                Some(KeyError::Invalid)
            );
        }
        Ok(())
    }

    #[test]
    fn first_card_must_come_directly_from_the_right_end() -> TestResult {
        let route = route(Some("tenant"))?;
        let card = keys(1)?.card(&route, Side::Client, NOW)?;
        let mut pinned = PinnedCards::new(route.clone(), Side::Client, None);
        let other_print = [0xff; 32];
        for arrival in [
            Arrival::Relayed,
            direct(&route.host),
            Arrival::Direct {
                node: &route.client.node,
                fingerprint: &other_print,
            },
        ] {
            assert_eq!(pinned.accept(&card, arrival, NOW), Err(CardError::Refused));
        }
        assert!(pinned.current().is_none() && pinned.issuer_key().is_none());
        pinned.accept(&card, direct(&route.client), NOW)?;
        assert_eq!(pinned.current(), Some(&card));
        assert!(pinned.verified(NOW).is_ok());
        assert!(pinned.verified(NOW + 8 * DAY).is_err());
        assert_eq!(format!("{pinned:?} {route:?}"), "PinnedCards(..) FileRoute(..)");
        Ok(())
    }

    #[test]
    fn card_of_another_end_is_refused() -> TestResult {
        let expected = route(Some("tenant"))?;
        let mut other_node = expected.clone();
        other_node.client.node = NodeId::try_from_str("phone-2")?;
        let mut other_print = expected.clone();
        other_print.client.fingerprint = [0xa3; 32];
        let mut other_host = expected.clone();
        other_host.host.node = NodeId::try_from_str("host-2")?;
        let mut pinned = PinnedCards::new(expected.clone(), Side::Client, None);
        for route in [&other_node, &other_print, &other_host] {
            let card = keys(1)?.card(route, Side::Client, NOW)?;
            assert_eq!(
                pinned.accept(&card, direct(&expected.client), NOW),
                Err(CardError::Refused)
            );
        }
        let reflected = keys(1)?.card(&expected, Side::Host, NOW)?;
        let mut changed = keys(1)?
            .card(&expected, Side::Client, NOW)?
            .as_bytes()
            .to_vec();
        if let Some(last) = changed.last_mut() {
            *last ^= 1;
        }
        for card in [reflected, KeyCard::new(changed)?, KeyCard::new(vec![1; 40])?] {
            assert_eq!(
                pinned.accept(&card, direct(&expected.client), NOW),
                Err(CardError::Refused)
            );
        }
        Ok(())
    }

    #[test]
    fn other_tenant_or_time_asks_for_a_new_card_and_stores_nothing() -> TestResult {
        let expected = route(Some("tenant"))?;
        let mut pinned = PinnedCards::new(expected.clone(), Side::Client, None);
        for (tenant, now_ms) in [
            ("other", NOW),
            ("tenant", NOW + DAY),
            ("tenant", NOW - 8 * DAY),
        ] {
            let card = keys(1)?.card(&route(Some(tenant))?, Side::Client, now_ms)?;
            assert_eq!(
                pinned.accept(&card, direct(&expected.client), NOW),
                Err(CardError::Restamp)
            );
            assert!(pinned.current().is_none() && pinned.issuer_key().is_none());
        }
        Ok(())
    }

    #[test]
    fn longer_lifetime_than_allowed_is_refused() -> TestResult {
        use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let route = route(Some("tenant"))?;
        let card = keys(1)?.card(&route, Side::Client, NOW)?;
        let (issuer_key, credential) = split_card(&card)?;
        let mut long = SignedEndpointCredential::decode(credential)
            .map_err(|_| "credential")?
            .credential()
            .clone();
        long.not_after_ms += 1;
        let transcript = long
            .issuer_signature_transcript()
            .map_err(|_| "transcript")?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[1; 32])?.sign(&transcript, &mut signature)?;
        let mut bytes = issuer_key.to_vec();
        bytes.extend(
            SignedEndpointCredential::encode(&long, &signature).map_err(|_| "signed credential")?,
        );
        let mut pinned = PinnedCards::new(route.clone(), Side::Client, None);
        assert_eq!(
            pinned.accept(&KeyCard::new(bytes)?, direct(&route.client), NOW),
            Err(CardError::Refused)
        );
        Ok(())
    }

    #[test]
    fn issuer_changes_only_over_the_direct_connection() -> TestResult {
        let route = route(Some("tenant"))?;
        let first = keys(1)?.card(&route, Side::Host, NOW)?;
        let renewed = keys(1)?.card(&route, Side::Host, NOW + DAY)?;
        let replaced = keys(10)?.card(&route, Side::Host, NOW + DAY)?;
        let mut pinned = PinnedCards::new(route.clone(), Side::Host, None);
        pinned.accept(&first, direct(&route.host), NOW)?;
        let stored = pinned.issuer_key().copied();

        let mut pinned = PinnedCards::new(route.clone(), Side::Host, stored);
        pinned.accept(&renewed, Arrival::Relayed, NOW + DAY)?;
        assert_eq!(
            pinned.accept(&replaced, Arrival::Relayed, NOW + DAY),
            Err(CardError::Refused)
        );
        assert_eq!(pinned.current(), Some(&renewed));
        assert_eq!(pinned.issuer_key().copied(), stored);
        pinned.accept(&replaced, direct(&route.host), NOW + DAY)?;
        assert_ne!(pinned.issuer_key().copied(), stored);
        assert_eq!(
            pinned.accept(&renewed, Arrival::Relayed, NOW + DAY),
            Err(CardError::Refused)
        );
        Ok(())
    }

    #[test]
    fn only_a_client_learns_its_tenant_and_only_directly() -> TestResult {
        let known = route(Some("tenant"))?;
        let host_card = keys(1)?.card(&known, Side::Host, NOW)?;
        let client_card = keys(10)?.card(&known, Side::Client, NOW)?;
        let (issuer, _) = split_card(&host_card)?;
        let mut client = PinnedCards::new(route(None)?, Side::Host, Some(*issuer));
        assert_eq!(
            client.accept(&host_card, Arrival::Relayed, NOW),
            Err(CardError::Refused)
        );
        client.accept(&host_card, direct(&known.host), NOW)?;
        assert_eq!(client.tenant(), Some("tenant"));
        let mut host = PinnedCards::new(route(None)?, Side::Client, None);
        assert_eq!(
            host.accept(&client_card, direct(&known.client), NOW),
            Err(CardError::Refused)
        );
        Ok(())
    }

    #[test]
    fn both_ends_renew_at_once() -> TestResult {
        let route = route(Some("tenant"))?;
        let (host_keys, client_keys) = (keys(1)?, keys(10)?);
        let mut at_host = PinnedCards::new(route.clone(), Side::Client, None);
        let mut at_client = PinnedCards::new(route.clone(), Side::Host, None);
        for now_ms in [NOW, NOW + 6 * DAY] {
            let host_card = host_keys.card(&route, Side::Host, now_ms)?;
            let client_card = client_keys.card(&route, Side::Client, now_ms)?;
            at_host.accept(&client_card, direct(&route.client), now_ms)?;
            at_client.accept(&host_card, direct(&route.host), now_ms)?;
            assert_eq!(at_host.current(), Some(&client_card));
            assert_eq!(at_client.current(), Some(&host_card));
        }
        assert!(at_host.verified(NOW + 12 * DAY).is_ok());
        Ok(())
    }
}
