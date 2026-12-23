//! Private self-dial before advertising a controlled candidate. A descriptor
//! alone does not establish that our new acceptor can answer on the pinned port.
//! The proof does not authorize an application or a recipient.
mod proof;
mod roots;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use harw_onion::{AcceptedOnionStream, IsolationScope, OnionClient, OnionPublication};
use tokio::time::{Instant, timeout_at};

use super::{PrivateDirectory, Result};
use proof::{Admission, Gate, Launch};
use roots::ProbeRoots;

const REFUSED: &str = "candidate reachability proof refused";
const EXPIRED: &str = "candidate reachability proof expired";
const MAX_BUDGET: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub(super) struct Reachability {
    gate: Arc<Gate<OnionPublication>>,
}

impl Reachability {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            gate: Arc::new(Gate::new()?),
        })
    }

    /// Keep application parsing out of the challenge path. A stream first
    /// classified as a probe is never reinterpreted, including across commit.
    pub(super) async fn admit(&self, stream: AcceptedOnionStream) -> Option<AcceptedOnionStream> {
        match self.gate.admission(stream.publication()) {
            Admission::Application => Some(stream),
            Admission::Reject => None,
            Admission::Probe(trial) => {
                let (io, ingress) = stream.into_parts();
                tokio::select! {
                    biased;
                    () = ingress.publication().retired() => {},
                    () = self.gate.reply(&trial, ingress.publication(), io) => {},
                }
                None
            }
        }
    }

    /// Exactly one caller may start this challenge. Dropping this future
    /// closes admission and drops the client's bootstrap and socket owner.
    pub(super) async fn verify(
        &self,
        directory: &PrivateDirectory,
        publication: &OnionPublication,
        budget: Duration,
    ) -> Result<()> {
        let until = Instant::now()
            .checked_add(budget.min(MAX_BUDGET))
            .ok_or(EXPIRED)?;
        let flight = self.gate.begin(publication, until)?;
        let attempt = async move {
            let roots = ProbeRoots::prepare(directory, publication.plane())?;
            let config = roots.config(directory)?;
            let client =
                OnionClient::launch(&config).map_err(|_| "candidate self-dial unavailable")?;
            roots.current(directory)?;
            let mut label = b"harw.onion.candidate-self-dial/v1\0".to_vec();
            label.extend(publication.generation().to_be_bytes());
            label.extend(publication.service_id().as_str().as_bytes());
            let isolation = IsolationScope::from_label(&label).map_err(|_| REFUSED)?;
            let remaining = until
                .checked_duration_since(Instant::now())
                .ok_or(EXPIRED)?;
            let io = client
                .dial_isolated(publication.locator(), isolation, remaining)
                .await
                .map_err(|_| "candidate self-dial failed")?;
            flight.confirm(io, || roots.current(directory)).await
        };
        tokio::select! {
            biased;
            () = publication.retired() => Err(REFUSED),
            result = timeout_at(until, attempt) => result.map_err(|_| EXPIRED)?,
        }
    }

    pub(super) fn is_verified(&self) -> bool {
        self.gate.is_verified()
    }

    /// Called only by the controller after its durable signed Commit. The
    /// original verified publisher may have retired in the meantime.
    pub(super) fn committed(&self, publication: &OnionPublication) -> Result<()> {
        self.gate.committed(publication)
    }
}

impl Launch for OnionPublication {
    fn same(&self, other: &Self) -> bool {
        self.same_launch(other)
    }

    fn same_service(&self, other: &Self) -> bool {
        self.service_id() == other.service_id()
            && self.plane() == other.plane()
            && self.locator() == other.locator()
            && self.locator_generation() == other.locator_generation()
    }

    fn while_live<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        self.with_live(effect)
    }
}
