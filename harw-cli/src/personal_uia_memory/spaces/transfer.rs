//! Reviewed copy of one exact fact to one other place of the same owner. The
//! copy is a separate record with its own revision. It goes to exactly the
//! named destination and never to a substitute, no grant moves with it, and
//! the source is only read. A later withdrawal there does not recall it.
//!
//! The source keeps its shared lock until the destination is committed. If
//! both are one store, the commit proves the source again from the state that
//! it holds. A repeated ID is answered from the destination alone, so a lost
//! acknowledgement never writes twice.

use super::{
    model::{Origin, Residence, TransferOrigin},
    mutations::{Outcome, Provenance, check_text, conflict},
    *,
};

const MODE: &str = "Die Übertragung nennt beide Speicherorte selbst. Lass --memory-mode weg.";
const SELECTOR: &str = "Gib genau einen Fakt als speicher:fakt an.";
const PRIVATE_SOURCE: &str = "Ein privater Speicher ist nie Quelle einer Übertragung. \
Schreibe den Text am Ziel bewusst neu.";
const PRIVATE_TARGET: &str =
    "In den privaten Speicher wird nur ein eigener lokaler Fakt übertragen.";
const SAME_STORE: &str = "Quelle und Ziel liegen im selben Speicherort. \
Nutze dafür write --derived-from.";
const OWN_END: &str = "Dieser Text hat ein eigenes Ablaufdatum, das am Ziel verloren ginge.";

fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

#[derive(Clone, Debug, Args, Serialize)]
pub(super) struct Transfer {
    /// Speicherort der Quelle. Ein privater Speicher ist nie eine.
    #[arg(long, value_enum)]
    from_mode: Mode,
    /// Quelle als speicher:fakt. Sie bleibt unverändert.
    #[arg(long)]
    from: String,
    /// Geprüfte Faktrevision der Quelle.
    #[arg(long)]
    expected_source_revision: u64,
    /// Speicherort des einzigen Ziels.
    #[arg(long, value_enum)]
    to_mode: Mode,
    /// Ziel als speicher:fakt. Benötigt Auswahl und Schreibrecht.
    #[arg(long)]
    to: String,
    /// Aktuelle Faktrevision am Ziel, beim Anlegen 0.
    #[arg(long)]
    expected_revision: u64,
}

fn exact(text: &str) -> Result<RecordSelector, HostError> {
    if text.contains(',') {
        return Err(denied(SELECTOR));
    }
    RecordSelector::selection(text)
        .and_then(|mut selected| selected.pop())
        .ok_or_else(|| denied(SELECTOR))
}

impl Transfer {
    /// Everything that the names alone decide. `pin` decides what depends on
    /// the source itself.
    pub(super) fn check(&self, mode: Mode) -> Result<(), String> {
        if mode != Mode::Hosted {
            return Err(MODE.into());
        }
        match (self.from_mode, self.to_mode) {
            (Mode::Private, _) => return Err(PRIVATE_SOURCE.into()),
            (Mode::Hosted, Mode::Private) => return Err(PRIVATE_TARGET.into()),
            (Mode::Local, _) | (Mode::Hosted, Mode::Hosted | Mode::Local) => {}
        }
        for name in [&self.from, &self.to] {
            exact(name).map_err(|_| SELECTOR)?;
        }
        Ok(())
    }

    /// Whether one side is the store of the installed assistant.
    pub(super) fn hosted(&self) -> bool {
        self.from_mode == Mode::Hosted || self.to_mode == Mode::Hosted
    }

    /// The only transfer that needs no installed assistant.
    pub(super) fn within_device(&self) -> bool {
        self.from_mode == Mode::Local && self.to_mode == Mode::Private
    }
}

/// Exactly what the owner reviewed at the source. The confirmation covers it.
#[derive(PartialEq, Eq, Serialize)]
struct Proof {
    namespace: Namespace,
    selector: RecordSelector,
    revision: NonZeroU64,
    digest: ContentDigest,
    read: NonZeroU64,
    origins: Vec<Origin>,
    external: Option<mounts::Root>,
    sensitive: bool,
}

/// One opened source. No `Debug`, because it holds the text.
pub(super) struct Incoming {
    proof: Proof,
    residence: Residence,
    text: Zeroizing<String>,
    deadline: Timestamp,
    /// Source and destination are the same store.
    pub(super) inside: bool,
    /// The source as the preview shows it, without the text.
    source: Value,
}

impl Incoming {
    /// Prove the source once more from this state. A mounted file, its trust
    /// and the kind of its project are read again.
    pub(super) fn require_same(
        &self,
        state: &State,
        context: &Context<'_>,
        command: &Transfer,
    ) -> Result<(), HostError> {
        if pin(state, context, command, self.inside)?.proof != self.proof {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// Open one source under its own live read grant and those of its origins.
/// This is the only place where a mounted fact may become a copy.
fn pin(
    state: &State,
    context: &Context<'_>,
    command: &Transfer,
    inside: bool,
) -> Result<Incoming, HostError> {
    let mode = state.namespace.mode;
    if mode == Mode::Private {
        return Err(denied(PRIVATE_SOURCE));
    }
    if state.namespace.shared || mode != command.from_mode {
        return Err(unavailable());
    }
    let selector = exact(&command.from)?;
    let (record, value, read, deadline) = state.read_right(context, &selector)?;
    if record.revision.get() != command.expected_source_revision {
        return Err(conflict());
    }
    let external = state.online(&selector.space)?.external.as_ref();
    if external.is_some() && command.to_mode == Mode::Private {
        return Err(denied(PRIVATE_TARGET));
    }
    if external.is_none() && inside {
        return Err(denied(SAME_STORE));
    }
    if state.fact_ends(&selector, value).is_some() {
        return Err(denied(OWN_END));
    }
    for origin in &value.origins {
        state.open_body(context, &origin.selector)?;
    }
    let text = state.open_body(context, &selector)?;
    check_text(&text)?;
    // A copy remembers the mark where its store has no terms. What was derived
    // from such a copy is no less sensitive.
    let mut sensitive = !state.automatic_allowed(&selector);
    let parents = value.origins.iter().map(|origin| &origin.selector);
    for source in std::iter::once(&selector).chain(parents) {
        let (_, value) = state.live_record(source)?;
        sensitive |= value
            .transferred
            .as_ref()
            .is_some_and(|from| from.sensitive);
    }
    let residence = match external {
        Some(root) if root.key().is_some() => Residence::Project,
        Some(_) => Residence::Profile,
        None if mode == Mode::Hosted => Residence::Hosted,
        None => Residence::Local,
    };
    let origins: Vec<Value> = value
        .origins
        .iter()
        .map(|origin| json!({"source": origin.selector, "revision": origin.revision}))
        .collect();
    let source = json!({
        "mode": mode, "residence": residence, "selector": selector, "revision": record.revision,
        "mount": external.map(mounts::Root::label), "origins": origins,
        "transferred": value.transferred, "sensitive": sensitive, "node": context.storage_node(),
    });
    Ok(Incoming {
        proof: Proof {
            namespace: state.namespace.clone(),
            revision: record.revision,
            digest: value.digest,
            read: read.revision,
            origins: value.origins.clone(),
            external: external.cloned(),
            selector,
            sensitive,
        },
        residence,
        text,
        deadline,
        inside,
        source,
    })
}

impl State {
    /// Write the copy. The destination needs its own selection and write
    /// grant, exactly as for a text of the owner.
    pub(super) fn receive(
        &mut self,
        context: &Context<'_>,
        command: &Transfer,
        incoming: &Incoming,
        commit: bool,
    ) -> Result<Outcome, HostError> {
        if self.namespace.mode != command.to_mode || self.namespace.shared {
            return Err(unavailable());
        }
        let target = exact(&command.to)?;
        let space = self.online(&target.space)?;
        let readership = if space.shared {
            "approved_devices"
        } else {
            "own_device"
        };
        let replaces = space
            .records
            .get(&target.fact)
            .is_some_and(|record| record.value.is_some());
        let settings = self.rules(&target.space);
        let ended = self
            .grants
            .values()
            .filter(|grant| {
                grant.scope.right == Right::Read
                    && grant.scope.space == target.space
                    && grant.scope.fact.as_ref() == Some(&target.fact)
                    && context.now < grant.expires_at
            })
            .count();
        let written = self.write_fact(
            context,
            target.clone(),
            command.expected_revision,
            Provenance::Copied(TransferOrigin {
                residence: incoming.residence,
                revision: incoming.proof.revision,
                digest: incoming.proof.digest,
                at: context.now,
                sensitive: incoming.proof.sensitive,
            }),
            &incoming.text,
            commit,
        )?;
        let details = json!({
            "source": incoming.source,
            "destination": {
                "mode": command.to_mode, "selector": target,
                "expected_revision": command.expected_revision,
                "revision": written.record_revision, "replaces_text": replaces,
                "node": context.storage_node(), "settings": settings,
            },
            "readers": {
                "readership": readership, "read_grants_ended": ended,
                "requires_new_read_grants": true,
            },
            "digest": written.details["digest"],
            "retired_derived": written.details["retired_derived"],
            "source_unchanged": true, "separate_copy": true, "grants_moved": false,
            "later_withdrawal_recalls_copy": false,
        });
        Ok(Outcome {
            record_revision: written.record_revision,
            deadline: written.deadline.min(incoming.deadline),
            details,
        })
    }

    /// Whether the record still is the one of this revision. A suspended space
    /// still has it. One past its end is gone for every reader.
    fn holds(&self, selector: &RecordSelector, revision: NonZeroU64) -> bool {
        let now = Timestamp::now();
        self.spaces
            .get(&selector.space)
            .and_then(|space| space.records.get(&selector.fact))
            .filter(|record| record.revision == revision)
            .and_then(|record| record.value.as_ref())
            .is_some_and(|value| {
                self.record_end(selector).is_none_or(|end| now < end)
                    && !self.fact_ended(selector, value, now)
            })
    }
}

/// One store and the authority to use it.
struct Side<'c, 'a> {
    context: &'c Context<'a>,
    namespace: &'c Namespace,
}

/// What the destination already knows about this ID. It never opens the
/// source, which may be gone by now.
fn settled(
    to: &Side<'_, '_>,
    args: &SpaceArgs,
    command: &Transfer,
    check: &dyn Fn() -> Result<(), HostError>,
) -> Result<Option<Value>, HostError> {
    let mut store = store::Store::open(to.context.instance, to.namespace, false)?;
    let state = store.read()?;
    let id = args.mutation_id.as_deref().ok_or_else(unavailable)?;
    let (key, request) = change_identity(to.context, to.namespace, args, None)?;
    let Some(mut reply) = replay(&state, args, id, &key, request)? else {
        return Ok(None);
    };
    let target = exact(&command.to)?;
    let written = state
        .receipts
        .get(&key)
        .and_then(|receipt| receipt.record_revision);
    reply["destination_has_copy"] =
        json!(written.is_some_and(|revision| state.holds(&target, revision)));
    store.current()?;
    check()?;
    Ok(Some(reply))
}

fn copy(
    from: &Side<'_, '_>,
    to: &Side<'_, '_>,
    args: &SpaceArgs,
    command: &Transfer,
    scope: ContentDigest,
    check: &dyn Fn() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    command.check(args.mode).map_err(HostError::Denied)?;
    let args = SpaceArgs {
        mode: command.to_mode,
        mutation_id: args.mutation_id.clone(),
        confirm: args.confirm.clone(),
        action: Action::Transfer(command.clone()),
    };
    if let Some(reply) = settled(to, &args, command, check)? {
        return Ok(reply);
    }
    let open = || store::Store::existing(from.context.instance, from.namespace, false);
    let mut source = open()?;
    let state = source.read()?;
    let inside = from.namespace == to.namespace;
    let incoming = pin(&state, from.context, command, inside)?;
    source.current()?;
    // Two locks of one process on the same store exclude each other. Two
    // stores are always locked in this order: source, then destination.
    let held = if inside {
        drop((source, state));
        None
    } else {
        Some((source, state))
    };
    let again = || -> Result<(), HostError> {
        if let Some((source, state)) = &held {
            source.current()?;
            incoming.require_same(state, from.context, command)?;
        } else {
            let mut source = open()?;
            incoming.require_same(&source.read()?, from.context, command)?;
            source.current()?;
        }
        check()
    };
    let scope = digest(&("uia-space-transfer-review/v1", scope, &incoming.proof))?;
    let mut report = execute_with(
        to.context,
        to.namespace,
        &args,
        None,
        scope,
        Some(&incoming),
        // Inside one store the commit holds the lock and proves the source.
        || if inside { check() } else { again() },
    )?;
    // Another process settled this ID in between. Its answer is the same one
    // as above, and the destination is no longer open here.
    if report["state"] == "replayed" {
        return settled(to, &args, command, check)?.ok_or_else(unavailable);
    }
    // Only a preview shows the text. The owner confirms exactly this one.
    if report["state"] == "preview" {
        again()?;
        if Timestamp::now() >= incoming.deadline {
            return Err(HostError::Revoked);
        }
        report["text"] = json!(incoming.text.as_str());
    }
    Ok(report)
}

/// Both sides are local stores of this device or of its installed assistant.
pub(super) fn on_device(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    args: &SpaceArgs,
    command: &Transfer,
) -> Result<Value, String> {
    local::with_live(
        home,
        device,
        requested,
        Mode::Local,
        &args.action,
        |context, namespace, scope, check| {
            let target = local::namespace(context, command.to_mode)?;
            copy(
                &Side { context, namespace },
                &Side {
                    context,
                    namespace: &target,
                },
                args,
                command,
                scope,
                check,
            )
        },
    )
}

/// At least one side is the hosted store. `context` and `namespace` are its
/// own, and the caller holds the guards of the installed assistant.
pub(super) fn with_hosted(
    context: &Context<'_>,
    namespace: &Namespace,
    profile: &str,
    args: &SpaceArgs,
    command: &Transfer,
    scope: ContentDigest,
    check: &dyn Fn() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    let hosted = Side { context, namespace };
    if command.from_mode == command.to_mode {
        return copy(&hosted, &hosted, args, command, scope, check);
    }
    let beside = local::Beside::open(context, profile, Mode::Local)?;
    // A device grant or a disclosure reaches no local store.
    let near = Context {
        home: context.home,
        instance: beside.directory(),
        owner: context.owner,
        identity: context.identity.clone(),
        send: None,
        device_grant: None,
        processor: None,
        source_epoch: None,
        now: context.now,
    };
    let device = Side {
        context: &near,
        namespace: beside.namespace(),
    };
    let check = || -> Result<(), HostError> {
        beside.current(context)?;
        check()
    };
    if command.from_mode == Mode::Hosted {
        copy(&hosted, &device, args, command, scope, &check)
    } else {
        copy(&device, &hosted, args, command, scope, &check)
    }
}

#[cfg(test)]
mod tests;
