//! `harw device add`: a new device with the code it shows.
//!
//! The device itself only gives the code. Role, duration and access come from
//! the person at the terminal. A device becomes an owner device only here,
//! with a typed word before the first write.

use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind, IsTerminal as _, Read as _},
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_protocol::{
    device_access::{Approval, AssistantAccess, Choice, Enrollment, Kind, Reply, Row, State, Term},
    uia::{AssistantCapability, AssistantInstanceId},
};
use harw_types::PermissionTier;
use qrcode::{EcLevel, QrCode, render::unicode::Dense1x2};

use super::{
    code::{self, CodeError, MAX_TEXT_LEN, PREFIX, decode_enrollment, decode_file},
    console::{can_ask, configured, public_key},
    gate::{Gate, REQUESTS, Trouble, prepared},
    menu::{Answer, Question, ask_for, confirm, duration, incomplete, step_keys},
    requests::with_gate,
    words::Words,
};
use crate::{
    admin::enroll::{self, ServerIdentity, approval_scan},
    cli::GlobalArgs,
    device_access::take_worker_lock,
    session_listener::PEERS_FILE,
};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const ADD: &str = "harw device add";
/// Typed in full to give a device all rights.
pub(super) const OWNER_WORD: &str = "yes-owner";
const ASSISTANT_RIGHTS: [AssistantCapability; 3] = [
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
];

pub(super) fn run(
    g: &GlobalArgs,
    home: &Path,
    dir: &Path,
    file: Option<&Path>,
) -> Result<(), String> {
    // Before anything is read or written.
    if g.json || !can_ask() {
        return Err(Words::of(home).text(
            "device_access.add_needs_terminal",
            "This command asks questions and needs a terminal. Nothing was changed.",
        ));
    }
    with_gate(g, home, dir, |gate| {
        let Some((config, node)) = configured(home) else {
            return Err(gate.explain(Trouble::Unreadable, ""));
        };
        let enrollment = input(gate, file)?;
        let done = add(gate, &enrollment)?;
        let key = public_key(&config, &node);
        let profile = key
            .as_deref()
            .and_then(|key| ServerIdentity::of_gateway(home, &config, &node, key).ok())
            .and_then(|server| server.profile_json(dir, &config.harness.admin.tenant).ok());
        show_profile(gate, profile.as_deref(), key.as_deref());
        gate.screen.say(&done);
        Ok(())
    })
}

// ── The code ────────────────────────────────────────────────────────────

fn input(gate: &Gate<'_>, file: Option<&Path>) -> Result<Enrollment, String> {
    let words = gate.words;
    if let Some(path) = file {
        return from_file(words, path);
    }
    if !io::stdin().is_terminal() {
        let limit = u64::try_from(MAX_TEXT_LEN + 1).unwrap_or(u64::MAX);
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| unreadable(words))?;
        return String::from_utf8(bytes)
            .map_err(|_| CodeError::Invalid)
            .and_then(|text| decode_enrollment(&text))
            .map_err(|error| refused(words, error));
    }
    let typed = gate
        .screen
        .line(&words.text(
            "device_access.add_enter_code",
            "Paste the code of the new device, or enter the path of its file:",
        ))?
        .filter(|line| !line.trim().is_empty())
        .ok_or_else(|| cancelled(words))?;
    if typed.starts_with("HARW:") {
        decode_enrollment(&typed).map_err(|error| refused(words, error))
    } else {
        from_file(words, Path::new(typed.trim()))
    }
}

pub(super) fn from_file(words: Words, path: &Path) -> Result<Enrollment, String> {
    let read = || -> io::Result<Vec<u8>> {
        // A pipe or a device could block or never end.
        if !std::fs::metadata(path)?.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if !u64::try_from(bytes.len()).is_ok_and(|len| len <= MAX_FILE_BYTES) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    };
    let bytes = read().map_err(|_| unreadable(words))?;
    decode_file(&bytes).map_err(|error| refused(words, error))
}

fn unreadable(words: Words) -> String {
    words.text(
        "device_access.add_file_unreadable",
        "The file could not be read. Nothing was added.",
    )
}

fn refused(words: Words, error: CodeError) -> String {
    match error {
        CodeError::TooLong => words.with(
            "device_access.add_code_too_long",
            "This code is too long. At most {count} characters are allowed.",
            &[("count", &MAX_TEXT_LEN.to_string())],
        ),
        CodeError::Foreign => words.with(
            "device_access.add_code_foreign",
            "This is not the code of a new device. Such a code starts with {prefix}",
            &[("prefix", PREFIX)],
        ),
        CodeError::Invalid => words.text(
            "device_access.add_code_invalid",
            "This code is damaged or incomplete. Nothing was added.",
        ),
    }
}

// ── The questions and the writes ────────────────────────────────────────

fn cancelled(words: Words) -> String {
    words.text("device_access.cancelled", "Cancelled. Nothing was changed.")
}

fn question(words: Words, text: String, details: Vec<String>) -> Question {
    Question {
        title: words.text("device_access.add_title", "Add a new device"),
        text: Some(text),
        details,
        keys: step_keys(words),
    }
}

fn open_step(words: Words, key: &str, english: &'static str, command: &str) -> String {
    words.with(key, english, &[("command", command)])
}

fn open_add(words: Words) -> String {
    open_step(
        words,
        "device_access.owner_open_add",
        "Not finished: the device has not been added yet. Start again with: {command}",
        ADD,
    )
}

fn open_apply(words: Words) -> String {
    open_step(
        words,
        "device_access.owner_open_apply",
        "Not finished: the device is approved, but the server has not put this into effect yet. Look again with: {command}",
        REQUESTS,
    )
}

fn open_role(words: Words, device: &str) -> String {
    open_step(
        words,
        "device_access.owner_open_role",
        "Not finished: the device is added, but it is not an owner device yet. Finish with: {command}",
        &format!(
            "harw device set-tier {} owner --yes-owner",
            super::clean(device)
        ),
    )
}

/// Everything from the comparison of the key codes to the last write. The
/// result says how far the device came.
pub(super) fn add(gate: &Gate<'_>, enrollment: &Enrollment) -> Result<String, String> {
    let words = gate.words;
    compare(gate, enrollment)?;
    let role = ask_role(gate, enrollment)?;
    if let Some(known) = registered(gate, enrollment)? {
        return already_added(words, &known, role);
    }
    let listing = gate.list().map_err(|trouble| gate.explain(trouble, ""))?;
    let approved = listing
        .rows
        .iter()
        .find(|row| {
            row.kind == Kind::Join
                && row.state == State::Applying
                && row.subject.node == enrollment.node
        })
        .cloned();
    if role == PermissionTier::Owner {
        return add_owner(gate, enrollment, approved);
    }
    if let Some(row) = approved {
        // Decided in an earlier run. Only the wait is left.
        let settled = gate.settle(row);
        return finished(settled.row.state, settled.note);
    }
    let details = vec![words.device(&enrollment.label)];
    let ask = question(
        words,
        words.text(
            "device_access.ask_duration",
            "How long should this access last?",
        ),
        details,
    );
    let term = duration(gate, ask, listing.term(role))?.ok_or_else(|| cancelled(words))?;
    let assistant = ask_assistant(gate)?;
    let row = propose(gate, enrollment)?;
    let name = Words::name(&row);
    let choice = Choice::Approve(Approval {
        term,
        role: Some(role),
        approvals: false,
        assistant: None,
    });
    let row = match confirm(gate, &row, &choice, &[])? {
        Answer::Decided(row) => row,
        Answer::Back => return Err(words.result(&row)),
        Answer::Trouble(trouble) => return Err(gate.explain(trouble, &name)),
    };
    let settled = gate.settle(row);
    let done = finished(settled.row.state, settled.note)?;
    let Some(assistant) = assistant else {
        return Ok(done);
    };
    let access = if settled.row.state == State::Applied {
        grant_assistant(gate, &settled.row, &assistant, term)?
    } else {
        assistant_open(words)
    };
    Ok(format!("{done}\n{access}"))
}

fn assistant_open(words: Words) -> String {
    words.text(
        "device_access.add_assistant_open",
        "The device has no access to an assistant yet. It can ask for it itself once it is added.",
    )
}

/// A device that was not added is an error; one that waits is not.
fn finished(state: State, note: String) -> Result<String, String> {
    match state {
        State::Applied | State::Applying => Ok(note),
        State::Open | State::Refused | State::Superseded | State::Lapsed | State::Failed => {
            Err(note)
        }
    }
}

fn compare(gate: &Gate<'_>, enrollment: &Enrollment) -> Result<(), String> {
    let words = gate.words;
    let key = data_encoding::HEXLOWER
        .decode(enrollment.public_key_hex.as_bytes())
        .map_err(|_| refused(words, CodeError::Invalid))?;
    let text = words.with(
        "device_access.add_compare",
        "Compare this key code with the one shown on the device: {value}",
        &[("value", &enroll::fingerprint(&key))],
    );
    let details = vec![
        words.device(&enrollment.label),
        words.device_id(enrollment.node.as_str()),
    ];
    let options = vec![
        (
            false,
            words.text(
                "device_access.add_compare_different",
                "They differ, stop here",
            ),
        ),
        (
            true,
            words.text("device_access.add_compare_same", "Both are the same"),
        ),
    ];
    if question(words, text, details).ask(gate, options)? == Some(true) {
        Ok(())
    } else {
        Err(cancelled(words))
    }
}

fn ask_role(gate: &Gate<'_>, enrollment: &Enrollment) -> Result<PermissionTier, String> {
    let words = gate.words;
    let options = [
        PermissionTier::Observer,
        PermissionTier::Operator,
        PermissionTier::Maintainer,
        PermissionTier::Owner,
    ]
    .into_iter()
    .map(|role| (role, words.role(Some(role))))
    .collect();
    question(
        words,
        words.text(
            "device_access.add_ask_role",
            "Which role should the device get?",
        ),
        vec![words.device(&enrollment.label)],
    )
    .ask(gate, options)?
    .ok_or_else(|| cancelled(words))
}

/// The registry entry of this device, also a revoked or an ended one.
fn registered(gate: &Gate<'_>, enrollment: &Enrollment) -> Result<Option<DeviceRecord>, String> {
    let node = enrollment.node.as_str();
    Ok(known_devices(gate)?
        .into_iter()
        .find(|record| record.node_id.as_str() == node || record.device.as_str() == node))
}

fn known_devices(gate: &Gate<'_>) -> Result<Vec<DeviceRecord>, String> {
    if gate.no_server_yet() {
        return Ok(Vec::new());
    }
    approval_scan(&DeviceRegistry::new(gate.dir))
        .map(|scan| scan.known().cloned().collect())
        .map_err(|_| gate.explain(Trouble::Unreadable, ""))
}

fn already_added(
    words: Words,
    known: &DeviceRecord,
    role: PermissionTier,
) -> Result<String, String> {
    let text = words.with(
        "device_access.add_known",
        "{name} is already in the list of devices. Nothing was changed.",
        &[("name", &super::clean(&known.label))],
    );
    if known.revoked {
        // A revoked device never returns this way.
        return Err(text);
    }
    if role == PermissionTier::Owner && known.tier == PermissionTier::Maintainer {
        return Ok(format!(
            "{text}\n{}",
            open_role(words, known.device.as_str())
        ));
    }
    Ok(text)
}

struct ChosenAssistant {
    instance: AssistantInstanceId,
    name: String,
}

/// `None` for no access, also when there is no assistant to choose.
fn ask_assistant(gate: &Gate<'_>) -> Result<Option<ChosenAssistant>, String> {
    let words = gate.words;
    if gate.no_server_yet() {
        return Ok(None);
    }
    let (assistants, complete) = match gate.owner().and_then(|owner| owner.accesses()) {
        Ok(stored) => (stored.assistants, stored.complete),
        Err(_) => (Vec::new(), false),
    };
    if assistants.is_empty() {
        if !complete {
            gate.screen.say(&incomplete(words));
        }
        return Ok(None);
    }
    let mut options = vec![(
        None,
        words.text(
            "device_access.add_no_assistant",
            "No access to an assistant",
        ),
    )];
    options.extend(assistants.into_iter().map(|(instance, name)| {
        let text = super::clean(&name);
        (Some(ChosenAssistant { instance, name }), text)
    }));
    let mut details = vec![words.text("device_access.permissions", "Permissions:")];
    details.extend(ASSISTANT_RIGHTS.map(|right| format!("  - {}", words.permission(right))));
    if !complete {
        details.push(incomplete(words));
    }
    let text = words.text(
        "device_access.add_ask_assistant",
        "May the device use a personal assistant?",
    );
    question(words, text, details)
        .ask(gate, options)?
        .ok_or_else(|| cancelled(words))
}

/// The request of this device. An open one is continued, never doubled.
fn propose(gate: &Gate<'_>, enrollment: &Enrollment) -> Result<Row, String> {
    prepare_first_device(gate)
        .and_then(|()| {
            gate.call(Kind::Join, prepared, |owner| {
                owner.propose(enrollment.clone())
            })
        })
        .and_then(|reply| match reply {
            Reply::Row { row, .. } => Ok(row),
            _ => Err(Trouble::Unchecked),
        })
        .map_err(|trouble| gate.explain(trouble, ""))
}

/// Before the first device there is no pin file, but reviewing a request and
/// starting a server both need one. An empty one gives nobody access. An
/// existing file is never touched, nor anything of a running server.
fn prepare_first_device(gate: &Gate<'_>) -> Result<(), Trouble> {
    let dir = gate.dir;
    if gate.no_server_yet() {
        crate::session_serve::private_dir(dir).map_err(|_| Trouble::Unchecked)?;
    }
    let path = dir.join(PEERS_FILE);
    match path.symlink_metadata() {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(Trouble::Unchecked),
    }
    let Some(_worker) = take_worker_lock(dir).map_err(prepared)? else {
        return Ok(());
    };
    // Both guards end here, before the request list takes its own.
    let _policy = DeviceRegistry::new(dir)
        .lock_policy_for_write()
        .map_err(|_| Trouble::Unchecked)?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(file) => file
            .sync_all()
            .and_then(|()| File::open(dir)?.sync_all())
            .map_err(|_| Trouble::Unchecked),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err(Trouble::Unchecked),
    }
}

/// A second, separately confirmed request for the added device. Whatever
/// becomes of it, the device stays added.
fn grant_assistant(
    gate: &Gate<'_>,
    joined: &Row,
    assistant: &ChosenAssistant,
    term: Term,
) -> Result<String, String> {
    let words = gate.words;
    let name = Words::name(joined);
    let access = AssistantAccess {
        instance: assistant.instance.clone(),
        name: assistant.name.clone(),
        permissions: ASSISTANT_RIGHTS.to_vec(),
    };
    let row = match ask_for(gate, joined, &access) {
        Ok(row) => row,
        // The chosen assistant does not fit this device. Nobody typed an ID.
        Err(Trouble::Missing) => return Ok(assistant_open(words)),
        Err(trouble) => return Ok(gate.explain(trouble, &name)),
    };
    let choice = gate.approvals(&row).map(|approvals| {
        Choice::Approve(Approval {
            term,
            role: None,
            approvals,
            assistant: Some(access),
        })
    });
    let choice = match choice {
        Ok(choice) => choice,
        Err(trouble) => return Ok(gate.explain(trouble, &name)),
    };
    Ok(match confirm(gate, &row, &choice, &[])? {
        Answer::Decided(row) => gate.settle(row).note,
        Answer::Back => words.result(&row),
        Answer::Trouble(trouble) => gate.explain(trouble, &name),
    })
}

// ── The owner device ────────────────────────────────────────────────────

/// What the first step of an owner device records. The role Owner itself is
/// never part of an approval.
fn owner_join() -> Choice {
    Choice::Approve(Approval {
        term: Term::UntilRevoked,
        role: Some(PermissionTier::Maintainer),
        // An owner device decides requests only with this, and the change of
        // the role afterwards does not set it.
        approvals: true,
        assistant: None,
    })
}

/// Two steps: the device is added without an end, then it becomes an owner
/// device. Every stop names the step that is still open.
fn add_owner(
    gate: &Gate<'_>,
    enrollment: &Enrollment,
    approved: Option<Row>,
) -> Result<String, String> {
    let words = gate.words;
    let first = !known_devices(gate)?
        .iter()
        .any(|record| record.tier == PermissionTier::Owner && !record.revoked);
    if first {
        gate.screen.say(&words.text(
            "device_access.owner_first",
            "This is the first owner device of this server. It gets all rights.",
        ));
    }
    let prompt = words.with(
        "device_access.owner_confirm",
        "Type {word} to give this device all rights:",
        &[("word", OWNER_WORD)],
    );
    if gate.screen.line(&prompt)?.as_deref() != Some(OWNER_WORD) {
        return Err(cancelled(words));
    }
    let stopped = |text: String| format!("{text}\n{}", open_add(words));
    let row = match approved {
        Some(row) => row,
        None => {
            let row = propose(gate, enrollment).map_err(stopped)?;
            if row.state == State::Open {
                let name = Words::name(&row);
                let failed = |trouble| stopped(gate.explain(trouble, &name));
                let reviewed = gate.review(&row, &owner_join()).map_err(failed)?;
                let effect = words.effect(&row, reviewed.before.as_ref(), &reviewed.after);
                gate.screen.say(&effect.join("\n"));
                gate.decide(reviewed).map_err(failed)?
            } else {
                row
            }
        }
    };
    let device = row.subject.device.clone();
    // An earlier run may have approved something else for this device.
    let as_owner = row
        .decision
        .as_ref()
        .is_some_and(|decision| decision.choice == owner_join());
    let settled = gate.settle(row);
    match settled.row.state {
        State::Applied => {}
        State::Applying => {
            return Err(format!("{}\n{}", settled.note, open_apply(words)));
        }
        State::Open | State::Refused | State::Superseded | State::Lapsed | State::Failed => {
            return Err(stopped(settled.note));
        }
    }
    if !as_owner || super::set_tier(gate.dir, device.as_str(), PermissionTier::Owner, true).is_err()
    {
        return Err(format!(
            "{}\n{}",
            settled.note,
            open_role(words, device.as_str())
        ));
    }
    Ok(words.with(
        "device_access.owner_done",
        "{name} is now an owner device.",
        &[("name", &Words::name(&settled.row))],
    ))
}

// ── The server profile ──────────────────────────────────────────────────

fn show_profile(gate: &Gate<'_>, profile: Option<&str>, key: Option<&[u8]>) {
    let words = gate.words;
    let Some(profile) = profile else {
        gate.screen.say(&words.text(
            "device_access.add_profile_unavailable",
            "The server profile for the new device is not available right now. The device stays added.",
        ));
        return;
    };
    gate.screen.say(&words.text(
        "device_access.add_profile_text",
        "Server profile for the new device:",
    ));
    gate.screen.say(profile);
    if let Some(key) = key {
        gate.screen.say(&words.with(
            "device_access.add_server_key",
            "Key code of this server: {value}",
            &[("value", &enroll::fingerprint(key))],
        ));
    }
    let text = code::profile_code(profile);
    if let Some(text) = &text {
        gate.screen.say(&words.text(
            "device_access.add_profile_code",
            "Code of this server, to paste on a computer that runs harw device join:",
        ));
        gate.screen.say(text);
    }
    let Some(image) = text.and_then(|text| qr_image(&text)) else {
        gate.screen.say(&words.text(
            "device_access.add_profile_no_qr",
            "The server profile does not fit into a QR code. Use the text instead.",
        ));
        return;
    };
    gate.screen.say(&words.text(
        "device_access.add_profile_qr",
        "Or scan this QR code with the new device:",
    ));
    gate.screen.say(&image);
}

/// Fixed black on white: scanners do not read codes inverted by a dark theme.
fn qr_image(text: &str) -> Option<String> {
    let code = [EcLevel::M, EcLevel::L]
        .into_iter()
        .find_map(|level| QrCode::with_error_correction_level(text, level).ok())?;
    let image = code.render::<Dense1x2>().quiet_zone(true).build();
    let lines: Vec<String> = image
        .lines()
        .map(|line| format!("\u{1b}[38;5;16;48;5;231m{line}\u{1b}[0m"))
        .collect();
    Some(lines.join("\n"))
}
