//! Standing diagnosis grants. The phone keeps the grant and offers it again
//! on every visit. The relay holds a renewed lease and remembers which grants
//! their viewer gave up, in memory only.
//!
//! An answered end makes the phone delete its grant. Only a complete device
//! list or the viewer's own withdrawal proves one. Anything unknown is an
//! error, which ends and admits nothing.
use harw_protocol::endpoint::{MAX_LEASE_SECS, MAX_STANDING_ROWS, StandingGrant, StandingRow};

use super::*;

const MAX_STANDING: usize = 32;

/// A standing grant which a phone has offered. The phone is the durable
/// authority. This row outlives a lease, never the process.
pub(super) struct Standing {
    grant: StandingGrant,
    phone: Member,
    viewer: Member,
    /// The share of the last offer. Only its phone can confirm an end with it.
    target: EndpointRef,
    /// Given up by its viewer. The id stays refused until the phone confirms.
    ended: bool,
    done: watch::Sender<bool>,
}

/// The same device and key, also after its membership was issued again.
/// Otherwise a grant could return which its viewer gave up.
fn same_phone(first: &Member, second: &Member) -> bool {
    first.tenant == second.tenant
        && first.user_id == second.user_id
        && first.device == second.device
        && first.node == second.node
        && first.key_fingerprint == second.key_fingerprint
}

fn is_owner(rows: &[(Member, bool)], member: &Member) -> bool {
    rows.iter().any(|(row, owner)| *owner && row == member)
}

/// Whether both exact devices of this share hold the Owner role now.
pub(super) fn owners(rows: &[(Member, bool)], grant: &Grant) -> bool {
    is_owner(rows, &grant.viewer) && is_owner(rows, &grant.target)
}

/// The current viewer of a standing grant, or the proven reason of its end.
/// `rows` is a complete list. A phone without the Owner role is refused, but
/// that ends nothing.
fn standing_viewer(
    rows: &[(Member, bool)],
    phone: &Member,
    expected: &DiagnosticViewer,
) -> Result<Result<Member, StandingEnd>, PortError> {
    if !is_owner(rows, phone) {
        return Err(PortError::NotFound);
    }
    let Some((row, owner)) = rows.iter().find(|(row, _)| viewer(row) == *expected) else {
        return Ok(Err(StandingEnd::DeviceRevoked));
    };
    if !owner {
        return Ok(Err(StandingEnd::NotOwnerDevice));
    }
    if !same_owner(phone, row) {
        return Err(PortError::NotFound);
    }
    Ok(Ok(row.clone()))
}

impl Meter {
    /// One accepted poll of the owner. `false`: the viewer gave the share up,
    /// and nothing was renewed.
    pub(super) fn poll(&mut self, now: Instant, standing: bool) -> bool {
        if self.withheld {
            return false;
        }
        self.beat(now);
        self.started = true;
        if standing {
            self.expires = now + Duration::from_secs(u64::from(MAX_LEASE_SECS));
        }
        true
    }
}

impl Registry {
    /// End the standing shares of `phone` before its next one. An offer of
    /// another grant also confirms the end of the earlier ones.
    fn replace(&mut self, phone: &Member, id: u64) {
        self.grants.retain(|grant| {
            let over = grant.standing.is_some() && same_phone(&grant.target, phone);
            if over && let Ok(mut meter) = grant.meter.lock() {
                meter.ended = true;
            }
            !over
        });
        self.shadows
            .retain(|shadow| !same_phone(&shadow.target, phone));
        self.standing.retain(|row| {
            let other = same_phone(&row.phone, phone) && row.grant.id != id;
            if other {
                row.done.send_replace(true);
            }
            !other
        });
    }

    /// Drop the grants of this user whose device is proven to be gone. `rows`
    /// is the complete list of `member`'s user. The mark of a grant which its
    /// viewer gave up stays, because its phone may return.
    fn prune(&mut self, member: &Member, rows: &[(Member, bool)]) {
        self.standing.retain(|row| {
            row.phone.tenant != member.tenant
                || row.phone.user_id != member.user_id
                || (rows.iter().any(|(device, _)| *device == row.viewer)
                    && (row.ended
                        || rows
                            .iter()
                            .any(|(device, _)| same_phone(device, &row.phone))))
        });
    }

    /// The viewer who gave up this grant, while its phone has not confirmed.
    fn given_up(&self, phone: &Member, id: u64) -> Option<Member> {
        self.standing
            .iter()
            .find(|row| row.ended && row.grant.id == id && same_phone(&row.phone, phone))
            .map(|row| row.viewer.clone())
    }

    /// End the access of `viewer` at once. `None`: it holds no such grant.
    /// The receiver tells when the phone confirms, if it is connected.
    fn give_up(&mut self, viewer: &Member, id: u64) -> Option<Option<watch::Receiver<bool>>> {
        let row = self
            .standing
            .iter_mut()
            .find(|row| row.grant.id == id && row.viewer == *viewer)?;
        row.ended = true;
        let mut connected = false;
        for grant in &self.grants {
            if grant.standing == Some(id)
                && same_phone(&grant.target, &row.phone)
                && let Ok(mut meter) = grant.meter.lock()
            {
                meter.withheld = true;
                connected = true;
            }
        }
        self.shadows.retain(|shadow| {
            shadow.standing != Some(id) || !same_phone(&shadow.target, &row.phone)
        });
        Some(connected.then(|| row.done.subscribe()))
    }

    /// The phone's own withdrawal of its last share. The lease may be gone
    /// already, so this looks at the row.
    pub(super) fn confirm(&mut self, phone: &Member, target: &EndpointRef) {
        self.standing.retain(|row| {
            let over = same_phone(&row.phone, phone) && row.target == *target;
            if over {
                row.done.send_replace(true);
            }
            !over
        });
    }

    /// Keep the row of this phone and grant, so that a waiting viewer still
    /// learns of the end.
    fn record(&mut self, grant: StandingGrant, viewer: Member, share: &Grant, ended: bool) {
        let phone = share.target.clone();
        let target = share.descriptor.target.clone();
        if let Some(row) = self
            .standing
            .iter_mut()
            .find(|row| row.grant.id == grant.id && same_phone(&row.phone, &phone))
        {
            row.grant = grant;
            row.phone = phone;
            row.viewer = viewer;
            row.target = target;
            row.ended = ended;
        } else {
            self.standing.push(Standing {
                grant,
                phone,
                viewer,
                target,
                ended,
                done: watch::channel(false).0,
            });
        }
    }

    /// Whether another standing share of `phone` fits. Nothing is evicted.
    fn admits_standing(&self, phone: &Member, viewer: &Member, id: u64) -> bool {
        let timed = self
            .grants
            .iter()
            .any(|grant| grant.standing.is_none() && same_phone(&grant.target, phone));
        // The viewer names a grant by its id only.
        let taken = self.standing.iter().any(|row| {
            row.grant.id == id && row.viewer == *viewer && !same_phone(&row.phone, phone)
        });
        let shares = self
            .grants
            .iter()
            .filter(|grant| !same_phone(&grant.target, phone))
            .count();
        let rows = self
            .standing
            .iter()
            .filter(|row| !same_phone(&row.phone, phone))
            .count();
        !timed && !taken && shares < MAX_OFFERS && rows < MAX_STANDING
    }

    /// The grants `viewer` holds, each with its current share.
    fn held(&self, viewer: &Member) -> Vec<(StandingRow, Option<Arc<Grant>>)> {
        self.standing
            .iter()
            .filter(|row| !row.ended && row.viewer == *viewer)
            .map(|row| {
                let share = self
                    .grants
                    .iter()
                    .find(|grant| {
                        grant.standing == Some(row.grant.id)
                            && same_phone(&grant.target, &row.phone)
                    })
                    .cloned();
                let row = StandingRow {
                    id: row.grant.id,
                    node: row.phone.node.clone(),
                    device: row.phone.device.clone(),
                    domain: row.grant.domain,
                    terms: row.grant.terms.clone(),
                    since: row.grant.since,
                    target: None,
                };
                (row, share)
            })
            .collect()
    }
}

impl Binding {
    /// The complete device list of this user. Read it before the relay's own
    /// registry is locked.
    fn devices(&self) -> Result<Vec<(Member, bool)>, PortError> {
        self.carrier
            .connection
            .endpoint_user_members()
            .ok_or(PortError::NotFound)
    }

    pub(super) fn standing_peers(
        &self,
        member: &Member,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let rows = self.devices()?;
        if !is_owner(&rows, member) {
            return Err(PortError::NotFound);
        }
        let mut peers: Vec<_> = rows
            .into_iter()
            .filter(|(row, owner)| *owner && same_owner(member, row) && viewer(row).valid())
            .map(|(row, _)| row)
            .collect();
        let truncated = peers.len() > MAX_STANDING_ROWS;
        peers.truncate(MAX_STANDING_ROWS);
        let response = EndpointResponse::StandingPeers {
            phone: viewer(member),
            peers: peers.iter().map(viewer).collect(),
            truncated,
        };
        proof.peers.append(&mut peers);
        Ok(response)
    }

    /// Lease a grant which this phone keeps. One that its viewer gave up is
    /// leased too, but withheld from every viewer: only then has the phone a
    /// target to confirm the end with.
    pub(super) fn offer_standing(
        &self,
        member: &Member,
        runtime_epoch: u64,
        grant_revision: u64,
        offer: StandingGrant,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let mut local = self.published.try_lock().map_err(|_| PortError::NotFound)?;
        if local.is_some() {
            return Err(PortError::NotFound);
        }
        let id = offer.id;
        let given_up = self.relay.directory(now)?.given_up(member, id);
        let mut withheld = given_up.is_some();
        let (mut recipient, rows) = if let Some(recipient) = given_up {
            (recipient, None)
        } else {
            let rows = self.devices()?;
            match standing_viewer(&rows, member, &offer.viewer)? {
                Ok(recipient) => (recipient, Some(rows)),
                Err(reason) => {
                    // The phone sends no withdrawal after this direct answer.
                    let mut directory = self.relay.directory(now)?;
                    directory.prune(member, &rows);
                    directory.replace(member, id);
                    directory.standing.retain(|row| {
                        row.ended || row.grant.id != id || !same_phone(&row.phone, member)
                    });
                    return Ok(EndpointResponse::StandingEnded { id, reason });
                }
            }
        };
        let mut directory = self.relay.directory(now)?;
        if let Some(rows) = &rows {
            directory.prune(member, rows);
        }
        // Given up while the memberships were read.
        if let Some(former) = directory.given_up(member, id) {
            withheld = true;
            recipient = former;
        }
        if !directory.admits_standing(member, &recipient, id) {
            return Err(PortError::NotFound);
        }
        directory.replace(member, id);
        let descriptor = EndpointDescriptor {
            target: EndpointRef {
                node: member.node.clone(),
                runtime_epoch,
                grant_revision,
                route_epoch: self.carrier.route_epoch(),
            },
            kind: EndpointKind::Android,
            domain: offer.domain,
            allow_capture: offer.terms.rights.capture,
            remaining_secs: MAX_LEASE_SECS,
        };
        let (queue, inbox) = mpsc::channel(MAX_PENDING);
        let grant = Arc::new(Grant {
            descriptor: descriptor.clone(),
            terms: offer.terms.clone(),
            viewer: recipient.clone(),
            target: member.clone(),
            owner: Arc::downgrade(&self.carrier),
            standing: Some(id),
            queue,
            meter: Mutex::new(Meter {
                expires: now + Duration::from_secs(u64::from(MAX_LEASE_SECS)),
                withheld,
                ..Meter::new(now, true)
            }),
        });
        directory.record(offer, recipient, &grant, withheld);
        directory.grants.push(grant.clone());
        if withheld {
            proof.closing = Some(grant.clone());
        } else {
            proof.include(&grant, &grant.viewer);
        }
        *local = Some(Published {
            grant,
            inbox,
            in_flight: None,
            leases: Vec::new(),
            withdrawing: None,
            sequence: 0,
        });
        Ok(EndpointResponse::Offered {
            endpoint: descriptor,
        })
    }

    /// Connected grants come first, so the row limit drops a mere status.
    pub(super) fn standing_grants(
        &self,
        member: &Member,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let rows = self.devices()?;
        let mut held = {
            let mut directory = self.relay.directory(now)?;
            directory.prune(member, &rows);
            if is_owner(&rows, member) {
                directory.held(member)
            } else {
                Vec::new()
            }
        };
        held.retain(|(row, _)| self.readable(row.domain));
        // The same test as in the directory, so both name the same target.
        for (row, share) in &mut held {
            row.target = share
                .as_ref()
                .filter(|grant| grant.visible(member, &self.carrier).is_some())
                .map(|grant| grant.descriptor.target.clone());
        }
        held.sort_by_key(|(row, _)| row.target.is_none());
        let truncated = held.len() > MAX_STANDING_ROWS;
        held.truncate(MAX_STANDING_ROWS);
        let mut grants = Vec::with_capacity(held.len());
        for (row, share) in held {
            if row.target.is_some()
                && let Some(grant) = &share
            {
                proof.include(grant, &grant.target);
            }
            grants.push(row);
        }
        Ok(EndpointResponse::StandingGrants {
            viewer: viewer(member),
            grants,
            truncated,
        })
    }

    /// Giving up only reduces access, so it needs no Owner role.
    pub(super) async fn withdraw_standing(
        &self,
        member: &Member,
        id: u64,
        now: Instant,
    ) -> Result<EndpointResponse, PortError> {
        let connected = self
            .relay
            .directory(now)?
            .give_up(member, id)
            .ok_or(PortError::NotFound)?;
        let confirmed = if let Some(mut done) = connected {
            // A phone which is gone has confirmed nothing.
            tokio::time::timeout(QUERY_TIMEOUT, async move {
                done.wait_for(|confirmed| *confirmed).await.is_ok()
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        Ok(EndpointResponse::StandingWithdrawn { id, confirmed })
    }

    /// Whether a standing share is proven to be over at this poll.
    pub(super) fn standing_end(
        &self,
        grant: &Grant,
        phone: &Member,
    ) -> Result<Option<StandingEnd>, PortError> {
        if grant.given_up()? {
            return Ok(Some(StandingEnd::Withdrawn));
        }
        let rows = self.devices()?;
        Ok(standing_viewer(&rows, phone, &viewer(&grant.viewer))?.err())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{grant, member};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LEASE: Duration = Duration::from_secs(60);

    fn offer(viewing: &Member, id: u64) -> StandingGrant {
        StandingGrant {
            id,
            viewer: viewer(viewing),
            domain: DiagnosticDomain::Stream,
            terms: StandingGrant::terms(true, true),
            since: 5,
        }
    }

    fn share(viewing: &Member, phone: &Member, id: u64, now: Instant) -> TestResult<Arc<Grant>> {
        let source = grant(viewing, phone, Meter::new(now, true), now + LEASE)?;
        let mut share = Arc::into_inner(source).ok_or("shared")?;
        share.standing = Some(id);
        Ok(Arc::new(share))
    }

    fn offered(
        registry: &mut Registry,
        viewing: &Member,
        phone: &Member,
        id: u64,
        now: Instant,
    ) -> TestResult<Arc<Grant>> {
        let share = share(viewing, phone, id, now)?;
        registry.record(offer(viewing, id), viewing.clone(), &share, false);
        registry.grants.push(share.clone());
        Ok(share)
    }

    #[test]
    fn a_poll_renews_only_a_standing_lease() {
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        let fixed = || Meter {
            expires: now + LEASE,
            ..Meter::new(now, true)
        };
        let mut timed = fixed();
        assert!(timed.poll(later, false));
        assert!(timed.started && timed.heartbeat == later);
        assert_eq!(timed.expires, now + LEASE);

        let mut standing = fixed();
        assert!(standing.poll(later, true));
        assert_eq!(
            standing.expires,
            later + Duration::from_secs(u64::from(MAX_LEASE_SECS))
        );

        let mut withheld = Meter {
            withheld: true,
            ..fixed()
        };
        assert!(!withheld.poll(later, true));
        assert!(!withheld.started && withheld.heartbeat == now);
        assert_eq!(withheld.expires, now + LEASE);
    }

    #[test]
    fn only_a_complete_list_proves_the_end_of_a_viewer() -> TestResult {
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let expected = viewer(&laptop);
        let find = |rows: &[(Member, bool)]| standing_viewer(rows, &phone, &expected);
        let row = |device: &Member, owner| (device.clone(), owner);

        assert!(matches!(
            find(&[row(&phone, true), row(&laptop, true)]),
            Ok(Ok(found)) if found == laptop
        ));
        assert!(matches!(
            find(&[row(&phone, true)]),
            Ok(Err(StandingEnd::DeviceRevoked))
        ));
        let replaced = Member {
            issued_revision: laptop.issued_revision + 1,
            ..laptop.clone()
        };
        assert!(matches!(
            find(&[row(&phone, true), row(&replaced, true)]),
            Ok(Err(StandingEnd::DeviceRevoked))
        ));
        assert!(matches!(
            find(&[row(&phone, true), row(&laptop, false)]),
            Ok(Err(StandingEnd::NotOwnerDevice))
        ));
        // The phone's own role ends nothing.
        for rows in [
            vec![row(&phone, false), row(&laptop, true)],
            vec![row(&laptop, true)],
            Vec::new(),
        ] {
            assert!(find(&rows).is_err());
        }
        assert!(standing_viewer(&[row(&phone, true)], &phone, &viewer(&phone)).is_err());
        Ok(())
    }

    #[test]
    fn both_exact_devices_need_the_owner_role() -> TestResult {
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let share = share(&laptop, &phone, 7, Instant::now())?;
        let rows = |first, second| [(laptop.clone(), first), (phone.clone(), second)];
        assert!(owners(&rows(true, true), &share));
        assert!(!owners(&rows(true, false), &share));
        assert!(!owners(&rows(false, true), &share));
        assert!(!owners(&rows(true, true)[..1], &share));
        Ok(())
    }

    #[test]
    fn giving_up_ends_access_and_keeps_the_id_refused() -> TestResult {
        let now = Instant::now();
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let mut registry = Registry::default();
        let share = offered(&mut registry, &laptop, &phone, 7, now)?;
        registry.remember(share.shadow(EndpointPresence::Offline, 1));
        assert!(registry.give_up(&laptop, 8).is_none());
        assert!(registry.give_up(&phone, 7).is_none());
        assert!(!share.withheld() && registry.given_up(&phone, 7).is_none());
        assert_eq!(registry.held(&laptop).len(), 1);
        assert!(registry.held(&phone).is_empty());

        assert!(registry.give_up(&laptop, 7).ok_or("held")?.is_some());
        assert!(share.withheld());
        assert!(registry.shadows.is_empty() && registry.held(&laptop).is_empty());
        assert!(share.lost(now).is_none());
        assert!(registry.given_up(&phone, 7).is_some_and(|by| by == laptop));
        // A membership issued again does not bring the grant back.
        let reissued = Member {
            issued_revision: phone.issued_revision + 1,
            ..phone.clone()
        };
        assert!(registry.given_up(&reissued, 7).is_some());

        registry.suspend(0)?;
        assert!(registry.grants.is_empty() && registry.shadows.is_empty());
        // Without a share there is nobody to wait for, but the id is known.
        assert!(registry.give_up(&laptop, 7).ok_or("ended")?.is_none());
        Ok(())
    }

    #[test]
    fn an_older_viewer_gets_no_standing_ui_row() -> TestResult {
        let now = Instant::now();
        let laptop = member("laptop", 1)?;
        let mut registry = Registry::default();
        for (id, name, domain) in [
            (1, "phone", DiagnosticDomain::Stream),
            (2, "tablet", DiagnosticDomain::Ui),
        ] {
            let share = share(&laptop, &member(name, 2)?, id, now)?;
            let offer = StandingGrant {
                domain,
                ..offer(&laptop, id)
            };
            registry.record(offer, laptop.clone(), &share, false);
        }
        for (extended, expected) in [(false, vec![1]), (true, vec![1, 2])] {
            let mut held = registry.held(&laptop);
            held.retain(|(row, _)| readable(row.domain, extended));
            let ids: Vec<_> = held.iter().map(|(row, _)| row.id).collect();
            assert_eq!(ids, expected);
        }
        Ok(())
    }

    #[test]
    fn only_the_phone_confirms_with_its_last_share() -> TestResult {
        let now = Instant::now();
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let mut registry = Registry::default();
        let share = offered(&mut registry, &laptop, &phone, 7, now)?;
        let done = registry
            .give_up(&laptop, 7)
            .flatten()
            .ok_or("a connected phone")?;
        let target = share.descriptor.target.clone();
        let other = EndpointRef {
            grant_revision: target.grant_revision + 1,
            ..target.clone()
        };
        registry.withdraw(&laptop, &target);
        registry.withdraw(&phone, &other);
        assert!(!*done.borrow() && registry.standing.len() == 1);

        // The phone has taken the end, so its lease is gone already.
        share.meter.lock().map_err(|_| "meter")?.ended = true;
        registry.purge(now);
        assert!(registry.grants.is_empty() && registry.shadows.is_empty());
        registry.withdraw(&phone, &target);
        assert!(*done.borrow() && registry.standing.is_empty());
        assert!(registry.give_up(&laptop, 7).is_none());
        Ok(())
    }

    #[test]
    fn an_offer_of_another_grant_confirms_the_earlier_end() -> TestResult {
        let now = Instant::now();
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let tablet = member("tablet", 3)?;
        let mut registry = Registry::default();
        let share = offered(&mut registry, &laptop, &phone, 7, now)?;
        offered(&mut registry, &laptop, &tablet, 9, now)?;
        let done = registry
            .give_up(&laptop, 7)
            .flatten()
            .ok_or("a connected phone")?;

        // The same grant again only replaces the share.
        registry.replace(&phone, 7);
        assert!(share.meter.lock().is_ok_and(|meter| meter.ended));
        assert!(!*done.borrow() && registry.given_up(&phone, 7).is_some());
        assert_eq!(registry.grants.len(), 1);

        registry.replace(&phone, 8);
        assert!(*done.borrow() && registry.given_up(&phone, 7).is_none());
        assert_eq!(registry.held(&laptop).len(), 1);
        Ok(())
    }

    #[test]
    fn a_new_share_of_an_ended_grant_keeps_the_waiting_viewer() -> TestResult {
        let now = Instant::now();
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let mut registry = Registry::default();
        offered(&mut registry, &laptop, &phone, 7, now)?;
        let done = registry
            .give_up(&laptop, 7)
            .flatten()
            .ok_or("a connected phone")?;
        registry.replace(&phone, 7);
        let mut next = Arc::into_inner(share(&laptop, &phone, 7, now)?).ok_or("shared")?;
        next.descriptor.target.grant_revision += 1;
        registry.record(offer(&laptop, 7), laptop.clone(), &next, true);
        assert_eq!(registry.standing.len(), 1);
        assert!(registry.held(&laptop).is_empty());
        registry.withdraw(&phone, &next.descriptor.target);
        assert!(*done.borrow());
        Ok(())
    }

    #[test]
    fn limits_refuse_an_offer_and_evict_nothing() -> TestResult {
        let now = Instant::now();
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let mut registry = Registry::default();
        registry
            .grants
            .push(grant(&laptop, &phone, Meter::new(now, true), now + LEASE)?);
        assert!(!registry.admits_standing(&phone, &laptop, 7));
        registry.grants.clear();
        assert!(registry.admits_standing(&phone, &laptop, 7));

        for id in 1..=u64::try_from(MAX_STANDING)? {
            let other = member(&format!("phone-{id}"), 3)?;
            let share = share(&laptop, &other, id, now)?;
            registry.record(offer(&laptop, id), laptop.clone(), &share, true);
            // An id names one grant for this viewer, also an ended one.
            assert!(!registry.admits_standing(&phone, &laptop, id));
            assert!(registry.admits_standing(&other, &laptop, id));
        }
        assert!(!registry.admits_standing(&phone, &laptop, 100));
        assert_eq!(registry.standing.len(), MAX_STANDING);
        Ok(())
    }

    #[test]
    fn a_complete_list_drops_only_the_grants_of_missing_devices() -> TestResult {
        let now = Instant::now();
        let (laptop, desktop) = (member("laptop", 1)?, member("desktop", 4)?);
        let (phone, tablet) = (member("phone", 2)?, member("tablet", 3)?);
        let foreign = |device: Member| Member {
            user_id: "another".into(),
            ..device
        };
        let mut registry = Registry::default();
        offered(&mut registry, &laptop, &phone, 1, now)?;
        offered(&mut registry, &laptop, &tablet, 2, now)?;
        offered(
            &mut registry,
            &foreign(member("a", 5)?),
            &foreign(member("b", 6)?),
            3,
            now,
        )?;
        registry.give_up(&laptop, 2).ok_or("held")?;
        let ids = |registry: &Registry| {
            let rows = registry.standing.iter();
            rows.map(|row| row.grant.id).collect::<Vec<_>>()
        };

        let listed = |device: &Member| (device.clone(), true);
        registry.prune(&laptop, &[listed(&laptop), listed(&phone), listed(&tablet)]);
        assert_eq!(ids(&registry), [1, 2, 3]);
        // Both phones are missing. The given-up grant keeps its mark.
        registry.prune(&laptop, &[listed(&laptop)]);
        assert_eq!(ids(&registry), [2, 3]);
        registry.prune(&desktop, &[listed(&desktop), listed(&tablet)]);
        assert_eq!(ids(&registry), [3]);
        Ok(())
    }
}
