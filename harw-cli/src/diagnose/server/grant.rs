//! Foreground opt-in for one existing creator-bound, ordinary hosted session.
//! The issuing operator keeps an exclusive OS lock for at most ten minutes.
//! A stale file from process death or a different device grants nothing.

use std::{
    fs::{File, TryLockError},
    io::{self, BufRead, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use harw_config::UiLanguage;
use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_protocol::endpoint::{
    CaptureBudget, DiagnosticOperation, DiagnosticViewer, GrantTerms, MAX_LEASE_SECS,
};
use harw_session_host::{membership::VerifiedUserMembership as Member, record::RecordStore};
use harw_tui::i18n::tr_for;
use harw_types::{DeviceId, NodeId, SessionId, TenantId};
use serde::{Deserialize, Serialize};

use crate::{
    admin::membership::Registry,
    personal_uia_provision::{lock_current_remote, open_private},
    session_serve_remote::remote_state_dir_for_profile,
};

use super::super::{DISABLED, confirm, no_subscribe, purpose_text, random_id, terms_text};
use super::projection::seconds as whole_seconds;
use super::watch::{Control, View};

const LIMIT: u64 = 4096;
/// Display updates without confirmation before the operator is pointed to
/// ending the whole grant.
const UNCONFIRMED: u8 = 5;
const NO_CAPTURE: &str = "Keine laufende Erfassung.";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub viewer: DiagnosticViewer,
    tenant: TenantId,
    user: String,
    pub session: SessionId,
    pub server: NodeId,
    pub pin: [u8; 32],
    pub runtime_epoch: u64,
    pub revision: u64,
    pub capture: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context: bool,
    /// Missing for a context-only grant, and only there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<GrantTerms>,
    pub duration: u16,
    issued_ms: u64,
}

fn viewer(member: &Member) -> DiagnosticViewer {
    DiagnosticViewer {
        tenant: member.tenant.clone(),
        node: member.node.clone(),
        device: member.device.clone(),
        key_fingerprint: member.key_fingerprint,
        membership_revision: member.issued_revision,
    }
}

fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn name(device: &DeviceId) -> String {
    format!(
        ".diagnose-{}.json",
        blake3::hash(device.as_str().as_bytes()).to_hex()
    )
}

pub(super) fn valid_file(directory: &File, name: &Path, file: &File) -> io::Result<bool> {
    ensure_private_regular(file)?;
    Ok(file.metadata()?.nlink() == 1 && same_file_at(directory.as_fd(), name, file)?)
}

pub(super) fn held(file: &File) -> bool {
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

impl Grant {
    pub(super) fn remaining(&self) -> Option<Duration> {
        if !(1..=MAX_LEASE_SECS).contains(&self.duration) {
            return None;
        }
        let elapsed = now()?.checked_sub(self.issued_ms)?;
        Duration::from_secs(u64::from(self.duration))
            .checked_sub(Duration::from_millis(elapsed))
            .filter(|remaining| !remaining.is_zero())
    }

    /// Everything that captures may record under this grant.
    pub(super) fn budget(&self) -> CaptureBudget {
        self.terms
            .as_ref()
            .map(|terms| CaptureBudget::new(terms.max_events, terms.max_bytes))
            .unwrap_or_default()
    }

    /// An inspection names its session, which must be the shared one. Every
    /// other operation names none and always means the shared session.
    pub(super) fn covers(&self, operation: &DiagnosticOperation) -> bool {
        match operation {
            DiagnosticOperation::Inspect { session }
            | DiagnosticOperation::InspectV2 { session } => *session == self.session,
            _ => true,
        }
    }

    pub(super) fn read(dir: &File, member: &Member) -> Option<Self> {
        let key = name(&member.device);
        let path = Path::new(&key);
        let file = open_beneath(dir.as_fd(), path, OpenMode::read_only()).ok()?;
        if !valid_file(dir, path, &file).ok()? || !held(&file) {
            return None;
        }
        let before = file.metadata().ok()?;
        if before.len() == 0 || before.len() > LIMIT {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        let after = file.metadata().ok()?;
        if bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !valid_file(dir, path, &file).ok()?
            || !held(&file)
        {
            return None;
        }
        let grant = serde_json::from_slice::<Self>(&bytes).ok()?;
        if !grant.viewer.valid()
            || grant.viewer != viewer(member)
            || grant.tenant != member.tenant
            || grant.user != member.user_id
            || grant.revision == 0
            || grant.context
                && (grant.capture
                    || !harw_protocol::endpoint::context::valid_session(grant.session.as_str()))
            || grant.context != grant.terms.is_none()
            || grant
                .terms
                .as_ref()
                .is_some_and(|terms| !terms.valid() || terms.rights.capture != grant.capture)
            || grant.remaining().is_none()
        {
            return None;
        }
        Some(grant)
    }
}

pub(super) struct Held(pub(super) File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

fn publish(dir: &File, grant: &Grant) -> Result<Held, String> {
    let name = name(&grant.viewer.device);
    let path = Path::new(&name);
    let file = open_beneath(
        dir.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )
    .map_err(|_| DISABLED)?;
    if !valid_file(dir, path, &file).map_err(|_| DISABLED)? {
        return Err(DISABLED.into());
    }
    // A previous crash may leave bytes behind. Truncate while a shared
    // lock still marks the grant inactive, before obtaining the live lock.
    file.try_lock_shared()
        .map_err(|_| "Für dieses Gerät ist bereits eine Diagnose aktiv.")?;
    file.set_len(0).map_err(|_| DISABLED)?;
    file.unlock().map_err(|_| DISABLED)?;
    file.try_lock().map_err(|_| DISABLED)?;
    let mut held = Held(file);
    let bytes = serde_json::to_vec(grant).map_err(|_| DISABLED)?;
    if bytes.len() as u64 > LIMIT {
        return Err(DISABLED.into());
    }
    held.0.write_all(&bytes).map_err(|_| DISABLED)?;
    if !valid_file(dir, path, &held.0).map_err(|_| DISABLED)? {
        return Err(DISABLED.into());
    }
    Ok(held)
}

/// Only „s“ is a command. Everything else is ignored. The thread is detached,
/// because reading from the terminal cannot be cancelled.
fn stop_commands() -> Result<tokio::sync::mpsc::Receiver<()>, String> {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    std::thread::Builder::new()
        .name("harw-diagnose-input".into())
        .spawn(move || {
            loop {
                let mut line = Vec::new();
                match io::stdin().lock().take(32).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) if !line.trim_ascii().eq_ignore_ascii_case(b"s") => {}
                    Ok(_) => {
                        if sender.blocking_send(()).is_err() {
                            return;
                        }
                    }
                }
            }
        })
        .map_err(|_| DISABLED)?;
    Ok(receiver)
}

fn status_line(
    language: UiLanguage,
    remaining_secs: u16,
    context: bool,
    view: Option<&View>,
) -> String {
    let mut line = format!("Noch {remaining_secs} s");
    if context {
        return line;
    }
    let Some(view) = view else {
        line.push_str(" · Erfassungen und Abos unbekannt");
        return line;
    };
    for (leases, one, many) in [
        (&view.captures, "Erfassung", "Erfassungen"),
        (&view.subscriptions, "Abo", "Abos"),
    ] {
        let label = if leases.len() == 1 { one } else { many };
        line.push_str(&format!(" · {} {label}", leases.len()));
        if let Some(longest) = leases.iter().max() {
            line.push_str(&format!(" (bis {longest} s)"));
        }
    }
    if !view.purposes.is_empty() {
        let names: Vec<_> = view
            .purposes
            .iter()
            .map(|purpose| purpose_text(language, *purpose))
            .collect();
        line.push_str(&format!(
            " · {} {}",
            tr_for(language, "personal.endpoint_purpose", "Purpose"),
            names.join(", ")
        ));
    }
    line
}

/// Follows a requested stop until the gateway confirms it or nothing runs.
fn stop_progress(pending: &mut Option<(u64, u8)>, view: Option<&View>) -> Option<&'static str> {
    let (request, updates) = pending.as_mut()?;
    if let Some(view) = view {
        if view.stopped >= *request {
            *pending = None;
            return Some("Laufende Erfassungen beendet. Die Freigabe bleibt aktiv.");
        }
        if view.captures.is_empty() {
            *pending = None;
            return Some(NO_CAPTURE);
        }
    }
    *updates = updates.saturating_add(1);
    (*updates == UNCONFIRMED)
        .then_some("Das Gateway hat den Stopp nicht bestätigt. Strg+C beendet die ganze Freigabe.")
}

/// Replaces the status line in place. Notices remain above it.
fn draw(notice: Option<&str>, status: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if let Some(notice) = notice {
        writeln!(out, "\r\x1b[2K{notice}")?;
    }
    write!(out, "\r\x1b[2K{status}")?;
    out.flush()
}

/// Without terms, only the context of the session is granted.
pub(crate) async fn allow(
    home: &Path,
    profile: &str,
    device: String,
    session: String,
    seconds: u16,
    terms: Option<GrantTerms>,
) -> Result<(), String> {
    let context = terms.is_none();
    let capture = terms.as_ref().is_some_and(|terms| terms.rights.capture);
    if terms.as_ref().is_some_and(|terms| !terms.valid())
        || context && !harw_protocol::endpoint::context::valid_session(&session)
    {
        return Err(DISABLED.into());
    }
    let language = crate::onboarding::setup_language(home).unwrap_or_default();
    let device = DeviceId::try_from_str(device).map_err(|_| DISABLED)?;
    let session = SessionId::try_from_str(session).map_err(|_| DISABLED)?;
    let remote = remote_state_dir_for_profile(home, profile)?;
    let dir = open_private(&remote).map_err(|_| DISABLED)?;
    let registry = Registry::open(remote.clone())?;
    let member = registry.owner_provisioning_membership(&device)?;
    let identity = crate::attach_cmd::load_node_identity(home, profile).await?;
    let pin =
        harw_node_transport::node_key_fingerprint(&identity.identity.public_key).ok_or(DISABLED)?;
    let store = RecordStore::new(&remote.join("host"));
    let check = || -> Result<u64, String> {
        if profile != harw_home::active_profile_name(home)
            || registry.owner_provisioning_membership(&device)? != member
        {
            return Err(DISABLED.into());
        }
        let epoch = store
            .owner_provisioning_epoch(
                &session,
                &member.tenant,
                &device,
                &member.node,
                member.key_fingerprint,
            )
            .map_err(|_| DISABLED)?;
        let record = store
            .load(&session)
            .map_err(|_| DISABLED)?
            .ok_or(DISABLED)?;
        if !record.fresh_human_origin || record.session_id != session {
            return Err(DISABLED.into());
        }
        Ok(epoch.get())
    };
    let runtime_epoch = check()?;
    if !(1..=MAX_LEASE_SECS).contains(&seconds) || !viewer(&member).valid() {
        return Err(DISABLED.into());
    }
    let scope = if context {
        "Nur Kontextzähler, Auslassungen und pseudonyme Modell-, Werkzeug- und Skill-IDs"
    } else if capture {
        "Sitzungsstatus, Anbindung und zeitlich begrenzte Fortschrittserfassung"
    } else {
        "Sitzungsstatus und Anbindung ohne Fortschrittserfassung"
    };
    let mut details = String::new();
    if let Some(terms) = &terms {
        details.push('\n');
        details.push_str(&terms_text(language, terms, true));
        if !terms.rights.subscribe {
            details.push('\n');
            details.push_str(no_subscribe(language));
        }
    }
    confirm(&format!(
        "Gerät {} · Node {} · Sitzung {} · Servergeneration {runtime_epoch}\n{scope} für höchstens {seconds} Sekunden.{details}",
        device.as_str().escape_default(),
        member.node.as_str().escape_default(),
        session.as_str().escape_default(),
    ))?;
    let mut stop = stop_commands()?;
    let (grant, held) = {
        let _policy = lock_current_remote(&remote, &dir)?;
        if check()? != runtime_epoch {
            return Err(DISABLED.into());
        }
        let grant = Grant {
            viewer: viewer(&member),
            tenant: member.tenant.clone(),
            user: member.user_id.clone(),
            server: identity.node_id().clone(),
            pin,
            session: session.clone(),
            runtime_epoch,
            capture,
            context,
            terms,
            duration: seconds,
            revision: random_id()?,
            issued_ms: now().ok_or(DISABLED)?,
        };
        let held = publish(&dir, &grant)?;
        (grant, held)
    };
    println!(
        "Ferndiagnose für {} aktiv. Strg+C beendet die Freigabe sofort.",
        device.as_str().escape_default()
    );
    if capture {
        println!("„s“ und Enter beendet nur die laufenden Erfassungen.");
    }
    let deadline = tokio::time::sleep(Duration::from_secs(u64::from(seconds)));
    tokio::pin!(deadline);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    let mut control = Control::default();
    let mut pending = None;
    loop {
        let (notice, view): (Option<&str>, Option<View>) = tokio::select! {
            _ = &mut deadline => break,
            _ = &mut interrupt => break,
            Some(()) = stop.recv(), if capture => {
                let view = View::read(&dir, &grant);
                let notice = if view.as_ref().is_some_and(|view| view.captures.is_empty()) {
                    NO_CAPTURE
                } else if let Some(request) = control.stop(&dir, &grant) {
                    pending = Some((request, 0));
                    "Stopp der laufenden Erfassungen angefordert."
                } else {
                    "Der Stopp wurde nicht übermittelt. Strg+C beendet die ganze Freigabe."
                };
                (Some(notice), view)
            }
            _ = timer.tick() => {
                if profile != harw_home::active_profile_name(home)
                    || registry.owner_provisioning_membership(&device).ok().as_ref() != Some(&member)
                    || store.durable_epoch().ok().map(|epoch| epoch.get()) != Some(runtime_epoch)
                { break; }
                let view = View::read(&dir, &grant);
                (stop_progress(&mut pending, view.as_ref()), view)
            }
        };
        // The gateway applies the same wall-clock limit to this grant.
        let Some(remaining) = grant.remaining() else {
            break;
        };
        let remaining = remaining.min(
            deadline
                .deadline()
                .saturating_duration_since(tokio::time::Instant::now()),
        );
        let status = status_line(language, whole_seconds(remaining), context, view.as_ref());
        // Without a visible state the operator can no longer supervise it.
        if draw(notice, &status).is_err() {
            break;
        }
    }
    drop(held);
    let _ = writeln!(io::stdout(), "\r\x1b[2KFerndiagnose beendet.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::watch::{Publisher, Scope, stop_request};
    use super::*;
    use harw_protocol::endpoint::{CapturePurpose, DiagnosticDestination};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(Member, Grant)> {
        let member = Member {
            tenant: TenantId::try_from_str("tenant")?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [5; 32],
            user_id: "owner".into(),
            issued_revision: 1,
        };
        let grant = Grant {
            viewer: viewer(&member),
            tenant: member.tenant.clone(),
            user: member.user_id.clone(),
            server: NodeId::try_from_str("server")?,
            pin: [4; 32],
            runtime_epoch: 3,
            revision: 9,
            session: SessionId::new(),
            capture: false,
            context: false,
            terms: Some(GrantTerms::legacy(false)),
            duration: 60,
            issued_ms: now().ok_or("time")?,
        };
        Ok((member, grant))
    }

    #[test]
    fn exact_foreground_grant_ends_on_file_close_even_after_a_crash() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let (member, grant) = fixture()?;
        let held = publish(&directory, &grant)?;
        assert!(Grant::read(&directory, &member).as_ref() == Some(&grant));
        assert!(publish(&directory, &grant).is_err());
        let mut replaced = member.clone();
        replaced.issued_revision += 1;
        assert!(Grant::read(&directory, &replaced).is_none());
        let mut foreign = member.clone();
        foreign.tenant = TenantId::try_from_str("other")?;
        assert!(Grant::read(&directory, &foreign).is_none());
        held.0.unlock()?;
        // Simulate process exit without the destructor truncating the bytes.
        assert!(held.0.metadata()?.len() > 0);
        assert!(Grant::read(&directory, &member).is_none());
        Ok(())
    }

    #[test]
    fn an_inspection_of_another_session_is_not_covered() -> TestResult {
        let (_, grant) = fixture()?;
        for (session, covered) in [(grant.session.clone(), true), (SessionId::new(), false)] {
            let short = DiagnosticOperation::Inspect {
                session: session.clone(),
            };
            assert_eq!(grant.covers(&short), covered);
            assert_eq!(
                grant.covers(&DiagnosticOperation::InspectV2 { session }),
                covered
            );
        }
        assert!(grant.covers(&DiagnosticOperation::Status));
        Ok(())
    }

    #[test]
    fn missing_or_contradictory_terms_grant_nothing() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let (member, grant) = fixture()?;
        let readable = |grant: &Grant| -> TestResult<bool> {
            let _held = publish(&directory, grant)?;
            Ok(Grant::read(&directory, &member).is_some())
        };
        assert!(readable(&grant)?);
        assert!(grant.budget().spent());
        let mut unstated = grant.clone();
        unstated.terms = None;
        assert!(!readable(&unstated)?);
        assert!(unstated.budget().spent());
        assert!(!serde_json::to_string(&unstated)?.contains("terms"));
        let mut mismatched = grant.clone();
        mismatched.capture = true;
        assert!(!readable(&mismatched)?);
        mismatched.terms = Some(GrantTerms::legacy(true));
        assert!(readable(&mismatched)?);
        assert!(!mismatched.budget().spent());
        let mut unbounded = GrantTerms::legacy(true);
        unbounded.max_bytes = 0;
        mismatched.terms = Some(unbounded);
        assert!(!readable(&mismatched)?);
        // Context and ordinary diagnosis never mix.
        let mut context = grant;
        context.context = true;
        assert!(!readable(&context)?);
        Ok(())
    }

    #[test]
    fn an_export_right_is_kept_only_with_its_destination() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let (member, mut grant) = fixture()?;
        let preview = DiagnosticOperation::BundlePreview {
            captures: Vec::new(),
            destination: DiagnosticDestination::File,
            retention_secs: 30,
        };
        let read = |grant: &Grant| -> TestResult<Option<Grant>> {
            let _held = publish(&directory, grant)?;
            Ok(Grant::read(&directory, &member))
        };
        let older = read(&grant)?.ok_or("older")?;
        assert!(older.terms.is_some_and(|terms| !terms.allows(&preview)));

        let mut terms = GrantTerms::legacy(false);
        terms.rights.export = true;
        grant.terms = Some(terms.clone());
        assert!(read(&grant)?.is_none());
        terms.destinations.push(DiagnosticDestination::File);
        grant.terms = Some(terms.clone());
        let stored = read(&grant)?.ok_or("export")?;
        assert!(stored.covers(&preview));
        assert_eq!(stored.terms.as_ref(), Some(&terms));
        assert!(terms.allows(&preview));
        Ok(())
    }

    #[test]
    fn operator_sees_only_live_state_of_exactly_this_grant() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let (_, grant) = fixture()?;
        let device = &grant.viewer.device;
        assert!(View::read(&directory, &grant).is_none());
        let mut view = View {
            scope: Scope::of(&grant),
            stopped: 0,
            captures: vec![120, 30],
            subscriptions: vec![20],
            purposes: vec![None, Some(CapturePurpose::Slow)],
        };
        let mut publisher = Publisher::default();
        publisher.publish(&directory, device, view.clone());
        assert_eq!(View::read(&directory, &grant), Some(view.clone()));
        view.captures.clear();
        publisher.publish(&directory, device, view.clone());
        assert_eq!(View::read(&directory, &grant), Some(view));
        let mut other = grant.clone();
        other.revision += 1;
        assert!(View::read(&directory, &other).is_none());
        // A terminated gateway leaves an unknown state, not zero captures.
        drop(publisher);
        assert!(View::read(&directory, &grant).is_none());
        Ok(())
    }

    #[test]
    fn stop_requests_are_numbered_and_bound_to_one_grant() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let (_, grant) = fixture()?;
        assert_eq!(stop_request(&directory, &grant), None);
        let mut control = Control::default();
        assert_eq!(control.stop(&directory, &grant), Some(1));
        assert_eq!(control.stop(&directory, &grant), Some(2));
        assert_eq!(stop_request(&directory, &grant), Some(2));
        let mut other = grant.clone();
        other.revision += 1;
        assert_eq!(stop_request(&directory, &other), None);
        drop(control);
        assert_eq!(stop_request(&directory, &grant), None);
        Ok(())
    }

    #[test]
    fn status_and_stop_progress_keep_unknown_apart_from_zero() -> TestResult {
        let (_, grant) = fixture()?;
        let mut view = View {
            scope: Scope::of(&grant),
            stopped: 0,
            captures: vec![12, 30],
            subscriptions: vec![20],
            purposes: Vec::new(),
        };
        let line = |remaining, context, view: Option<&View>| {
            status_line(UiLanguage::default(), remaining, context, view)
        };
        assert_eq!(
            line(118, false, Some(&view)),
            "Noch 118 s · 2 Erfassungen (bis 30 s) · 1 Abo (bis 20 s)"
        );
        assert_eq!(
            line(118, false, None),
            "Noch 118 s · Erfassungen und Abos unbekannt"
        );
        assert_eq!(line(118, true, None), "Noch 118 s");
        view.purposes = vec![None, Some(CapturePurpose::Slow)];
        let named = line(118, false, Some(&view));
        for purpose in &view.purposes {
            assert!(named.contains(purpose_text(UiLanguage::default(), *purpose)));
        }
        view.purposes.clear();

        let mut pending = Some((1, 0));
        assert_eq!(stop_progress(&mut pending, None), None);
        assert_eq!(stop_progress(&mut pending, Some(&view)), None);
        assert_eq!(pending, Some((1, 2)));
        view.stopped = 1;
        assert!(stop_progress(&mut pending, Some(&view)).is_some());
        assert_eq!(pending, None);
        assert_eq!(stop_progress(&mut pending, Some(&view)), None);

        let mut pending = Some((2, UNCONFIRMED - 1));
        assert!(stop_progress(&mut pending, None).is_some());
        assert!(pending.is_some());
        view.captures.clear();
        view.subscriptions.clear();
        assert_eq!(stop_progress(&mut pending, Some(&view)), Some(NO_CAPTURE));
        assert_eq!(
            line(5, false, Some(&view)),
            "Noch 5 s · 0 Erfassungen · 0 Abos"
        );
        Ok(())
    }
}
