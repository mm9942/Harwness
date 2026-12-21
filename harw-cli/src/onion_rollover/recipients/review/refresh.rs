//! Explicitly reauthorize the unchanged roster after another membership
//! advanced the registry revision. Only the roster file may be updated.
use super::*;

pub(super) struct Inspection<'a> {
    pub(super) config: &'a Controller,
    pub(super) directory: &'a PrivateDirectory,
    pub(super) name: &'a str,
    pub(super) file: &'a File,
    pub(super) bytes: &'a [u8],
    pub(super) primary: &'a Journal,
    pub(super) remote: &'a PrivateDirectory,
    pub(super) profile: &'a str,
}

impl Inspection<'_> {
    fn stable(&self) -> Result<()> {
        self.directory.still_owned()?;
        self.remote.still_owned()?;
        let file = self.directory.file(self.name)?.ok_or(CONFLICT)?;
        let mut bytes = Vec::new();
        (&file)
            .take(MAX + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CONFLICT)?;
        if bytes != self.bytes || !self.directory.same_file(self.name, self.file)? {
            return Err(CONFLICT);
        }
        Ok(())
    }

    fn snapshot(&self, group: &Group) -> Result<Value> {
        self.stable()?;
        let main = self.primary.current()?;
        let anchor = self.primary.anchor()?;
        let active = active_record(&main, anchor)?;
        let (root, published) =
            ClientPublicationFence::retained(&self.remote.path)?.ok_or(INVALID)?;
        // A crash between the primary CAS and publication fence can retain
        // only its exact signed predecessor. This review never promotes it.
        if root != anchor
            || (published != active
                && !main.completed.last().is_some_and(|last| {
                    last.offer.offer.candidate == main.active
                        && last.offer.offer.prior_record == published
                        && last.decision.as_ref().is_some_and(|decision| {
                            matches!(decision.decision.kind, DecisionKind::Commit { .. })
                        })
                }))
        {
            return Err(CONFLICT);
        }
        let intent = group.reviewed_decision(self.primary)?;
        let mut participants = vec![summary(self.primary, &main)];
        for member in &group.members {
            let view =
                member.verify_for_refresh(&main, intent.is_some_and(|(_, forward)| forward))?;
            participants.push(summary(&member.journal, &view));
        }
        Ok(json!({
            "profile":self.profile,"service":self.config.scope.service,
            "server":self.config.scope.node,"server_pin":HEXLOWER.encode(&self.config.scope.transport_fingerprint),
            "tenant":self.config.scope.tenant,"active_record":HEXLOWER.encode(&active),
            "published":HEXLOWER.encode(&published),
            "group_decision":intent.map(|(stamp,committed)|json!({
                "digest":HEXLOWER.encode(&stamp),"primary_committed":committed,
            })),
            "participants":participants,
        }))
    }

    pub(super) fn run(self, args: &Arguments) -> std::result::Result<(), String> {
        let config = self.config;
        let anchor = self.primary.anchor()?;
        let controller = self.primary.directory();
        let refresh = || {
            policy::Roster::refresh(
                controller,
                self.remote,
                &config.scope,
                anchor,
                &config.recipients,
            )
        };
        let (previous, review, _locks) = refresh()?;
        if recipient_pin(self.remote, &config.scope)?
            != config.recipient_public_key_hex.to_ascii_lowercase()
        {
            return Err(INVALID.into());
        }
        let main = self.primary.current()?;
        let group = Group {
            authorization: None,
            members: config
                .recipients
                .iter()
                .map(|role| open_existing(role, self.remote, &main, anchor))
                .collect::<Result<Vec<_>>>()?,
        };
        let observed = self.snapshot(&group)?;
        let summary = json!({
            "operation":"refresh_required_client_roster_v1",
            "config":args.config,"previous_revision":previous,"policy_revision":review.revision,
            "review":observed,
        });
        let approval =
            serde_json::to_vec(&(&summary, digest(self.bytes), &review)).map_err(|_| INVALID)?;
        let token = HEXLOWER.encode(&digest(&approval));
        let Some(confirm) = &args.confirm else {
            println!("{}", json!({"review":summary,"confirm":token}));
            return Ok(());
        };
        if confirm != &token || self.snapshot(&group)? != observed {
            return Err(CONFLICT.into());
        }
        let (before, current, _current_locks) = refresh()?;
        if current != review || before != previous {
            return Err(CONFLICT.into());
        }
        if review.revision != previous {
            review.install(controller)?;
        }
        let (after, current, _after_locks) = refresh()?;
        if current != review || after != review.revision || self.snapshot(&group)? != observed {
            return Err(CONFLICT.into());
        }
        println!("{}", json!({"applied":true,"review":summary}));
        Ok(())
    }
}

fn summary(journal: &Journal, view: &View) -> Value {
    let scope = journal.scope();
    json!({
        "node":scope.recipient_node, "device_pin":HEXLOWER.encode(&scope.recipient_fingerprint),
        "enrollment_revision":scope.enrollment_revision,
        "enrolled_policy_revision":scope.policy_revision,
        "authority":scope.authority_id,"authority_version":scope.authority_version,
        "authority_pin":HEXLOWER.encode(&digest(journal.public_key())),
        "active_generation":view.active.generation,"checkpoint":HEXLOWER.encode(&view.checkpoint),
        "journal_revision":HEXLOWER.encode(&view.revision),
        "pending_generation":view.pending.as_ref().map(|offer|offer.offer.candidate.generation),
        "staged":view.staged
    })
}
