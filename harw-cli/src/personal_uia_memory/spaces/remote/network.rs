//! Network I/O is outside all application locks. The source receives only
//! the approved source instance, two commitments, a nonce and an operation.
//! The whole bounded set is rechecked just before a model or the user sees it.

use std::{sync::Arc, time::Duration};

use harw_onion::OnionClient;
use harw_protocol::internal_probe::memory::{MemoryPage, MemoryRead, Operation};
use harw_session_remote::{
    ConnectCancellation,
    internal_probe::{InternalProbeDialer, read_memory},
};
use harw_types::NodeId;
use tokio::{runtime::Runtime, task::JoinSet};

use crate::session_listener::{MemoryPins, MemoryRoute, memory_source_pins, open_memory_route};

use super::{
    client::{Access, Selection},
    *,
};

pub(super) const ERROR: &str =
    "Fernquelle, Leserecht oder Zielbindung nicht verfügbar. Keine automatische Wiederholung.";
const TIMEOUT: Duration = Duration::from_secs(40);

pub(in super::super) enum Prepared {
    Pinned(MemoryPins),
    Done(Value),
}

impl Offer {
    fn matches_pins(&self, pins: &MemoryPins) -> bool {
        self.valid()
            && self.reader == pins.origin
            && self.source == pins.destination
            && pins.current()
    }
}

impl Processor {
    pub(super) fn resolve(&self, home: &Path) -> Result<Option<inference::Resolved>, String> {
        match (&self.provider, &self.model) {
            (None, None) if !self.allow_api => Ok(None),
            (Some(provider), Some(model)) => {
                let route = inference::Resolved::select(
                    home,
                    Mode::Local,
                    provider,
                    model,
                    self.allow_api,
                )?;
                if !route.destination.valid_remote_use() {
                    return Err(ERROR.into());
                }
                Ok(Some(route))
            }
            _ => Err(ERROR.into()),
        }
    }
}

pub(in super::super) fn prepare(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    args: &SpaceArgs,
    command: &Command,
    input: Option<&str>,
) -> Result<Prepared, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| ERROR)?;
    let profile = harw_home::active_profile_name(home);
    if let Command::Share { .. } = command {
        if args.mode != Mode::Hosted {
            return Err(ERROR.into());
        }
        let offer: Offer = parse(input).map_err(|_| ERROR)?;
        let pins = runtime.block_on(memory_source_pins(
            home,
            &profile,
            device,
            &offer.reader.node,
        ))?;
        if !offer.matches_pins(&pins) {
            return Err(ERROR.into());
        }
        return Ok(Prepared::Pinned(pins));
    }
    if args.mode != Mode::Local {
        return Err(ERROR.into());
    }
    let access = Access::new(home, device, requested, &profile);
    match command {
        Command::Offer { peer, processor } => {
            let node = NodeId::try_from_str(peer).map_err(|_| ERROR)?;
            let holder = access.owner()?;
            let model = processor.resolve(home)?;
            let pins = runtime
                .block_on(open_memory_route(home, &profile, device, &node))?
                .pins;
            let offer = Offer {
                reader: pins.origin.clone(),
                source: pins.destination.clone(),
                owner: holder.0,
                reader_instance: holder.1.clone(),
                device: device.clone(),
                processor: model.as_ref().map(|m| m.destination.clone()),
            };
            if access.owner()? != holder
                || !offer.matches_pins(&pins)
                || model.as_ref().is_some_and(|m| !m.current(home))
            {
                return Err(ERROR.into());
            }
            Ok(Prepared::Done(
                json!({"offer":offer, "permission_granted":false}),
            ))
        }
        Command::Attach { .. } => {
            let ticket: Ticket = parse(input).map_err(|_| ERROR)?;
            if !ticket.valid()
                || ticket.offer.device != *device
                || access.owner()? != (ticket.offer.owner, ticket.offer.reader_instance.clone())
            {
                return Err(ERROR.into());
            }
            let node = &ticket.offer.source.identity.node;
            let pins = runtime
                .block_on(open_memory_route(home, &profile, device, node))?
                .pins;
            if !ticket.offer.matches_pins(&pins) {
                return Err(ERROR.into());
            }
            Ok(Prepared::Pinned(pins))
        }
        Command::Read { alias } => access
            .display(&runtime, std::slice::from_ref(alias), None)
            .map(Prepared::Done),
        Command::Search { sources, limit } => access
            .display(&runtime, sources, Some((input.ok_or(ERROR)?, *limit)))
            .map(Prepared::Done),
        Command::Ask {
            sources,
            processor,
            expires_at,
        } => access
            .ask(
                &runtime,
                args,
                sources,
                processor,
                expires_at,
                input.ok_or(ERROR)?,
            )
            .map(Prepared::Done),
        _ => Err(ERROR.into()),
    }
}

struct Link {
    route: MemoryRoute,
    client: OnionClient,
}

/// Each origin has its own Tor state and exactly one client. Each operation
/// still opens a fresh authenticated service channel and capability negotiation.
pub(super) struct Pool {
    selection: Arc<Selection>,
    peers: Vec<Option<Arc<Link>>>,
}

impl Pool {
    pub(super) fn open(runtime: &Runtime, selection: Selection) -> Result<Arc<Self>, String> {
        if !selection.current() {
            return Err(ERROR.into());
        }
        let selection = Arc::new(selection);
        let mut routes = BTreeMap::<String, Option<Arc<Link>>>::new();
        let peers = runtime.block_on(async {
            let mut peers = Vec::new();
            for (_, row) in &selection.rows {
                let offer = &row.ticket.offer;
                let node = &offer.source.identity.node;
                if !routes.contains_key(node.as_str()) {
                    let access = &selection.access;
                    let result = tokio::time::timeout(
                        Duration::from_secs(8),
                        open_memory_route(&access.home, &access.profile, &access.device, node),
                    )
                    .await;
                    let link = result
                        .ok()
                        .and_then(Result::ok)
                        .filter(|r| offer.matches_pins(&r.pins) && selection.current())
                        .and_then(|route| {
                            let client = OnionClient::launch(&route.client).ok()?;
                            Some(Arc::new(Link { route, client }))
                        });
                    routes.insert(node.as_str().to_owned(), link);
                }
                peers.push(routes.get(node.as_str()).cloned().flatten());
            }
            peers
        });
        Ok(Arc::new(Self { selection, peers }))
    }

    pub(super) fn selection(&self) -> &Selection {
        &self.selection
    }

    pub(super) fn current(&self) -> bool {
        self.selection.current() && self.peers.iter().flatten().all(|l| l.route.current())
    }

    /// Missing or denied sources are indistinguishable and never populate a
    /// hit. Even rechecks compare the pinned record digest and exact expiry.
    pub(super) async fn fetch(self: &Arc<Self>, operation: Operation) -> Vec<Option<MemoryPage>> {
        let mut tasks = JoinSet::new();
        let mut output: Vec<_> = (0..self.peers.len()).map(|_| None).collect();
        if !self.current() {
            return output;
        }
        for (index, link) in self.peers.iter().enumerate() {
            if let Some(link) = link {
                let pool = self.clone();
                let link = link.clone();
                tasks.spawn(async move { (index, pool.one(&link, index, operation).await) });
            }
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok((index, page)) = joined {
                output[index] = page;
            }
        }
        output
    }

    async fn one(&self, link: &Link, index: usize, operation: Operation) -> Option<MemoryPage> {
        let (_, row) = self.selection.rows.get(index)?;
        let ticket = &row.ticket;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).ok()?;
        let command = MemoryRead {
            instance: ticket.instance.clone(),
            share: ticket.id().ok()?,
            consumer: ticket.offer.consumer().ok()?,
            operation,
            nonce,
        };
        let current = || {
            ticket.offer.matches_pins(&link.route.pins)
                && self.selection.current()
                && Timestamp::now() < row.expires_at
        };
        let page = read_memory(
            &InternalProbeDialer::Onion(&link.client),
            &link.route.target,
            &link.route.local,
            &command,
            TIMEOUT,
            &ConnectCancellation::new(),
            current,
        )
        .await
        .ok()?;
        if page.digest != ticket.record_digest
            || page.expires_at != ticket.expires_at
            || !current()
            || !page.current(&command)
            || page
                .text
                .as_deref()
                .is_some_and(|text| !client::admissible_text(text))
        {
            return None;
        }
        Some(page)
    }
}
