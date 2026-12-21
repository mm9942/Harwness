//! Two independently sampled, single-use values, shared only in this process.
//! The accepting half must observe the dialer's value under the exact launch
//! and the dialer must see the accepting half's value on its own socket.
//! No application handshake, key material, signature or user data is sent.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use super::{EXPIRED, REFUSED, Result};

const PROBE_WINDOW: Duration = Duration::from_secs(8);
const MAX_READERS: usize = 4;
const TOKEN_BYTES: usize = 32;
type Secret = Zeroizing<[u8; TOKEN_BYTES]>;

struct Tokens {
    challenge: Secret,
    response: Secret,
}

impl Tokens {
    fn new() -> Result<Self> {
        fn random() -> Result<Secret> {
            let mut secret = Zeroizing::new([0; TOKEN_BYTES]);
            getrandom::fill(secret.as_mut()).map_err(|_| REFUSED)?;
            Ok(secret)
        }
        let challenge = random()?;
        let response = random()?;
        if bool::from(challenge[..].ct_eq(&response[..])) {
            return Err(REFUSED);
        }
        Ok(Self {
            challenge,
            response,
        })
    }
}

/// Production implements this only for the service's own publication witness.
pub(super) trait Launch: Clone {
    fn same(&self, other: &Self) -> bool;
    fn same_service(&self, other: &Self) -> bool;
    fn while_live<T>(&self, effect: impl FnOnce() -> T) -> Option<T>;
}

pub(super) struct Trial<P> {
    launch: P,
    tokens: Tokens,
    until: Instant,
}

enum Phase<P> {
    Fresh(Tokens),
    Checking {
        trial: Arc<Trial<P>>,
        claim: Option<oneshot::Sender<()>>,
    },
    Verified(P),
    Committed(P),
    Refused,
}

pub(super) struct Gate<P> {
    phase: Mutex<Phase<P>>,
    readers: Semaphore,
}

pub(super) enum Admission<P> {
    Reject,
    Probe(Arc<Trial<P>>),
    Application,
}

pub(super) struct Flight<'a, P> {
    gate: &'a Gate<P>,
    trial: Arc<Trial<P>>,
    answered: oneshot::Receiver<()>,
}

impl<P: Launch> Gate<P> {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            phase: Mutex::new(Phase::Fresh(Tokens::new()?)),
            readers: Semaphore::new(MAX_READERS),
        })
    }

    pub(super) fn begin(&self, publication: &P, until: Instant) -> Result<Flight<'_, P>> {
        let mut phase = self.phase.lock().map_err(|_| REFUSED)?;
        if !matches!(&*phase, Phase::Fresh(_)) {
            return Err(REFUSED);
        }
        let Phase::Fresh(tokens) = std::mem::replace(&mut *phase, Phase::Refused) else {
            return Err(REFUSED);
        };
        if Instant::now() >= until {
            return Err(EXPIRED);
        }
        publication
            .while_live(|| {
                let trial = Arc::new(Trial {
                    launch: publication.clone(),
                    tokens,
                    until,
                });
                let (claim, answered) = oneshot::channel();
                *phase = Phase::Checking {
                    trial: Arc::clone(&trial),
                    claim: Some(claim),
                };
                Flight {
                    gate: self,
                    trial,
                    answered,
                }
            })
            .ok_or(REFUSED)
    }

    pub(super) fn is_verified(&self) -> bool {
        let Ok(phase) = self.phase.lock() else {
            return false;
        };
        match &*phase {
            Phase::Verified(launch) => launch.while_live(|| ()).is_some(),
            Phase::Committed(_) => true,
            _ => false,
        }
    }

    pub(super) fn committed(&self, publication: &P) -> Result<()> {
        let mut phase = self.phase.lock().map_err(|_| REFUSED)?;
        match &*phase {
            Phase::Verified(original) if original.same(publication) => {
                *phase = Phase::Committed(publication.clone());
                Ok(())
            }
            Phase::Committed(original) if original.same(publication) => Ok(()),
            _ => Err(REFUSED),
        }
    }

    pub(super) fn admission(&self, ingress: &P) -> Admission<P> {
        let Ok(phase) = self.phase.lock() else {
            return Admission::Reject;
        };
        ingress
            .while_live(|| match &*phase {
                Phase::Checking {
                    trial,
                    claim: Some(_),
                } if trial.launch.same(ingress) && Instant::now() < trial.until => {
                    Admission::Probe(Arc::clone(trial))
                }
                Phase::Verified(launch) if launch.same(ingress) => Admission::Application,
                Phase::Committed(launch) if launch.same_service(ingress) => Admission::Application,
                _ => Admission::Reject,
            })
            .unwrap_or(Admission::Reject)
    }

    fn claim(&self, ticket: &Arc<Trial<P>>, ingress: &P) -> Option<oneshot::Sender<()>> {
        let mut phase = self.phase.lock().ok()?;
        let Phase::Checking { trial, claim } = &mut *phase else {
            return None;
        };
        if !Arc::ptr_eq(trial, ticket) || !trial.launch.same(ingress) {
            return None;
        }
        ingress
            .while_live(|| {
                if Instant::now() >= trial.until {
                    return None;
                }
                claim.take()
            })
            .flatten()
    }

    pub(super) async fn reply<I: AsyncRead + AsyncWrite + Unpin>(
        &self,
        ticket: &Arc<Trial<P>>,
        ingress: &P,
        mut stream: I,
    ) {
        let Ok(_reader) = self.readers.try_acquire() else {
            return;
        };
        let until = (Instant::now() + PROBE_WINDOW).min(ticket.until);
        let _ = timeout_at(until, async {
            let mut input = Zeroizing::new([0u8; TOKEN_BYTES]);
            stream.read_exact(&mut input[..]).await.ok()?;
            if !bool::from(ticket.tokens.challenge[..].ct_eq(&input[..])) {
                return None;
            }
            // Wrong or short requests do not consume the real ticket. Once
            // claimed, a partial write can only fail this flight, never retry it.
            let acknowledged = self.claim(ticket, ingress)?;
            stream.write_all(&ticket.tokens.response[..]).await.ok()?;
            stream.flush().await.ok()?;
            acknowledged.send(()).ok()
        })
        .await;
    }
}

impl<P: Launch> Flight<'_, P> {
    pub(super) async fn confirm<I: AsyncRead + AsyncWrite + Unpin>(
        mut self,
        mut stream: I,
        still_current: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let trial = Arc::clone(&self.trial);
        timeout_at(trial.until, async {
            stream
                .write_all(&trial.tokens.challenge[..])
                .await
                .map_err(|_| REFUSED)?;
            stream.flush().await.map_err(|_| REFUSED)?;
            let mut response = Zeroizing::new([0u8; TOKEN_BYTES]);
            stream
                .read_exact(&mut response[..])
                .await
                .map_err(|_| REFUSED)?;
            if !bool::from(response[..].ct_eq(&trial.tokens.response[..])) {
                return Err(REFUSED);
            }
            (&mut self.answered).await.map_err(|_| REFUSED)
        })
        .await
        .map_err(|_| EXPIRED)??;
        still_current()?;
        let mut phase = self.gate.phase.lock().map_err(|_| REFUSED)?;
        if !matches!(&*phase, Phase::Checking { trial: current, claim: None }
            if Arc::ptr_eq(current, &trial))
        {
            return Err(REFUSED);
        }
        trial
            .launch
            .while_live(|| {
                if Instant::now() >= trial.until {
                    return Err(EXPIRED);
                }
                *phase = Phase::Verified(trial.launch.clone());
                Ok(())
            })
            .ok_or(REFUSED)?
    }
}

impl<P> Drop for Flight<'_, P> {
    fn drop(&mut self) {
        if let Ok(mut phase) = self.gate.phase.lock()
            && matches!(&*phase, Phase::Checking { trial, .. } if Arc::ptr_eq(trial, &self.trial))
        {
            *phase = Phase::Refused;
        }
    }
}
