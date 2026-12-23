//! Human DoD requests over the protected, kernel-authenticated Unix session port.
//! No dispatcher owner, model route, terminal or defense authority is created here.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harw_protocol::SessionPort;
use harw_protocol::dod::{self, AnswerRequest, DodQuestionCursor, SnapshotRequest};
use harw_protocol::session_wire::features;
use harw_session_remote::{ConnectOptions, RemotePort};

use crate::cli::{DodAnswerArgs, DodInboxArgs, GlobalArgs};
use crate::dod_cmd::Outcome;

mod evidence;

const DEADLINE: Duration = Duration::from_secs(15);
const REQUEST_BYTES: u64 = 8192;

type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    InvalidRequest,
    Refused,
    Unavailable,
    UnknownOutcome,
}

impl FailureKind {
    fn name(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Refused => "refused",
            Self::Unavailable => "unavailable",
            Self::UnknownOutcome => "unknown_outcome",
        }
    }
    fn code(self) -> i32 {
        match self {
            Self::InvalidRequest => 2,
            Self::Refused => 3,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    kind: FailureKind,
    message: String,
    request_id: Option<String>,
    socket: Option<String>,
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            request_id: None,
            socket: None,
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(FailureKind::InvalidRequest, message)
    }
    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Unavailable, message)
    }
    fn refused(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Refused, message)
    }
    fn at(mut self, source: &Source) -> Self {
        self.socket = Some(source.socket.clone());
        self
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

struct Source {
    path: PathBuf,
    socket: String,
}

impl Source {
    fn from_path(path: PathBuf) -> Result<Self> {
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|_| Failure::unavailable("Arbeitsverzeichnis nicht lesbar"))?
                .join(path)
        };
        let socket = path
            .to_str()
            .filter(|value| {
                !value.chars().any(|c| {
                    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
            })
            .ok_or_else(|| Failure::invalid("Socket-Pfad muss UTF-8 ohne Steuerzeichen sein"))?
            .to_owned();
        Ok(Self { path, socket })
    }

    fn select(global: &GlobalArgs, explicit: Option<PathBuf>) -> Result<Self> {
        if let Some(path) = explicit {
            return Self::from_path(path);
        }
        let home = crate::home::resolve_home(global.home.clone())
            .map_err(|_| Failure::invalid("Harw-Verzeichnis nicht auflösbar"))?;
        let profile = global
            .profile
            .clone()
            .unwrap_or_else(|| harw_home::active_profile_name(&home));
        let profile = harw_home::profile_dir(&home, &profile)
            .map_err(|_| Failure::invalid("Harw-Profil nicht auflösbar"))?;
        let cwd = std::env::current_dir()
            .map_err(|_| Failure::unavailable("Arbeitsverzeichnis nicht lesbar"))?;
        Self::from_path(
            crate::session_serve::SessionServeConfig::for_profile(
                &home,
                &cwd,
                &profile,
                None,
                std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
            )
            .socket,
        )
    }
}

struct OperatorConnection(RemotePort);
impl std::ops::Deref for OperatorConnection {
    type Target = RemotePort;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for OperatorConnection {
    fn drop(&mut self) {
        self.0.connection().abort_transport();
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failure::unavailable("DoD-Laufzeit nicht verfügbar"))
}

fn query(args: &DodInboxArgs) -> Result<SnapshotRequest> {
    let question_after = args
        .after
        .as_ref()
        .map(|cursor| {
            let (epoch, revision) = cursor
                .rsplit_once(':')
                .ok_or_else(|| Failure::invalid("Fragen-Cursor braucht EPOCH:REVISION"))?;
            let cursor = DodQuestionCursor {
                owner_epoch: epoch.to_owned(),
                revision: revision
                    .parse()
                    .map_err(|_| Failure::invalid("Ungültige Cursor-Revision"))?,
            };
            if !cursor.valid() {
                return Err(Failure::invalid("Ungültiger Fragen-Cursor"));
            }
            Ok(cursor)
        })
        .transpose()?;
    let request = SnapshotRequest {
        include_inbox: true,
        question_after,
        receipt_request_id: args.receipt.clone(),
        ..SnapshotRequest::default()
    };
    request
        .validate()
        .map_err(|_| Failure::invalid("Ungültiger Fragen-Cursor oder Beleg-ID"))?;
    Ok(request)
}

async fn connect(source: &Source, answer: bool, bindings: bool) -> Result<OperatorConnection> {
    let mut options = ConnectOptions::new("Harw local DoD operator");
    options.requested_caps = Some(harw_protocol::ClientCaps::OBSERVE);
    options.features = [
        features::DOD_READ_V1,
        features::DOD_VERDICTS_V1,
        features::DOD_FEED_V1,
        features::DOD_INBOX_V1,
        features::DOD_INBOX_PAGES_V1,
        features::DOD_ASSIGNED_V1,
    ]
    .iter()
    .map(|feature| (*feature).to_owned())
    .collect();
    if bindings {
        options
            .features
            .push(features::DOD_LOCAL_BINDINGS_V1.to_owned());
    }
    if answer {
        options.features.push(features::DOD_ANSWER_V1.to_owned());
    }
    let attempt = async {
        let stream = tokio::net::UnixStream::connect(&source.path)
            .await
            .map_err(|_| Failure::unavailable("Lokaler DoD-Port nicht erreichbar"))?;
        // Authenticate before writing even HTTP/Hello, let alone the exact ticket.
        let peer = stream
            .peer_cred()
            .map_err(|_| Failure::refused("Gateway-Gegenstelle nicht prüfbar"))?;
        if peer.uid() != rustix::process::geteuid().as_raw() {
            return Err(Failure::refused(
                "Gateway-Socket gehört nicht dem aktuellen Benutzer",
            ));
        }
        let connection = harw_session_remote::conn::connect_io(stream, options)
            .await
            .map_err(|_| Failure::unavailable("Lokaler DoD-Protokollaufbau fehlgeschlagen"))?;
        let port = OperatorConnection(RemotePort::new(connection));
        for required in [features::DOD_READ_V1, features::DOD_INBOX_V1] {
            if !port
                .connection()
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == required)
            {
                return Err(Failure::refused(
                    "DoD-Inbox ist am gewählten Gateway nicht unabhängig freigegeben",
                ));
            }
        }
        if answer
            && !port
                .connection()
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::DOD_ANSWER_V1)
        {
            return Err(Failure::refused(
                "DoD-Antworten sind für diesen lokalen Operator nicht freigegeben",
            ));
        }
        Ok(port)
    };
    tokio::time::timeout(DEADLINE, attempt)
        .await
        .map_err(|_| Failure::unavailable("DoD-Verbindungsaufbau abgelaufen"))?
        .map_err(|error| error.at(source))
}

async fn read_inbox(
    global: &GlobalArgs,
    socket: Option<PathBuf>,
    request: SnapshotRequest,
    bindings: bool,
) -> Result<dod::Snapshot> {
    let receipt_requested = request.receipt_request_id.is_some();
    let source = Source::select(global, socket)?;
    let snapshot = async {
        let port = connect(&source, receipt_requested, bindings).await?;
        if (request.question_after.is_some() || receipt_requested)
            && !port
                .connection()
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::DOD_INBOX_PAGES_V1)
        {
            return Err(Failure::refused(
                "Gateway unterstützt keine exakte Seiten-/Antwortabfrage",
            ));
        }
        tokio::time::timeout(DEADLINE, port.dod_snapshot(request))
            .await
            .map_err(|_| Failure::unavailable("DoD-Leseanfrage abgelaufen"))?
            .map_err(|_| Failure::unavailable("DoD-Inbox nicht lesbar"))
    }
    .await
    .map_err(|error| error.at(&source))?;
    snapshot
        .validate()
        .map_err(|_| Failure::unavailable("Ungültige Gateway-Inbox").at(&source))?;
    Ok(snapshot)
}

/// The owner can inspect an existing receipt during an explicit learning
/// review. No operator connection or answer method crosses this boundary.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) async fn assigned_snapshot(
    global: &GlobalArgs,
    receipt: Option<String>,
) -> std::result::Result<dod::Snapshot, String> {
    let request = query(&DodInboxArgs {
        socket: None,
        after: None,
        receipt,
    })
    .map_err(|error| error.to_string())?;
    read_inbox(global, None, request, false)
        .await
        .map_err(|error| error.to_string())
}

pub(crate) fn inbox(global: &GlobalArgs, args: DodInboxArgs) -> Outcome {
    finish((|| {
        let request = query(&args)?;
        let receipt_requested = request.receipt_request_id.is_some();
        let snapshot = runtime()?.block_on(read_inbox(global, args.socket, request, true))?;
        Ok((
            inbox_text(&snapshot, receipt_requested),
            serde_json::to_value(snapshot)
                .map_err(|_| Failure::unavailable("DoD-Ausgabe nicht darstellbar"))?,
        ))
    })())
}

fn link_text(binding: Option<dod::ApplicationBinding>) -> String {
    use dod::ApplicationActivity as Activity;
    let Some(link) = binding else {
        return "Zuordnung unbekannt".to_owned();
    };
    let short =
        |digest: harw_types::ContentDigest| digest.to_string().chars().take(12).collect::<String>();
    let peer = format!("Gerät {}", short(link.peer));
    let target = match link.activity {
        Activity::Peer => return peer,
        Activity::Session { session } => return format!("{peer} · Sitzung {}", short(session)),
        Activity::Terminal {
            terminal,
            generation,
        } => format!("Terminal {} · Generation {generation}", short(terminal)),
        Activity::Work { session, work } => {
            format!("Sitzung {} · Auftrag {}", short(session), short(work))
        }
    };
    let evidence = link.record.map_or_else(|| "unbekannt".to_owned(), short);
    format!("{peer} · {target} · Befund {evidence}")
}

fn inbox_text(snapshot: &dod::Snapshot, receipt_requested: bool) -> String {
    let mut lines = evidence::summary(snapshot);
    let Some(inbox) = &snapshot.inbox else {
        lines.push("DoD-Inbox ist derzeit nicht verfügbar.".to_owned());
        return lines.join("\n");
    };
    lines.push(format!(
        "DoD · {} offene Fragen · Quelle {}",
        inbox.pending_total,
        if inbox.source_current {
            "aktuell"
        } else {
            "nicht aktuell"
        }
    ));
    if inbox.coverage_gap || inbox.question_gap {
        lines.push("Abdeckung unvollständig; gespeicherte Historie prüfen.".to_owned());
    }
    if let Some(window) = &snapshot.application {
        lines.push(format!(
            "Lokale Anwendungsereignisse · Host-Epoche {} · {} sichtbar · {} verworfen",
            window.host_epoch,
            window.rows.len(),
            window.dropped
        ));
        for row in window.rows.iter().rev().take(6) {
            lines.push(format!(
                "  #{} · {} UTC (Unix) · {:?} · {}",
                row.sequence,
                row.observed_unix,
                row.event,
                link_text(row.binding)
            ));
        }
    } else {
        lines.push("Lokale Anwendungsereignisse nicht verfügbar.".to_owned());
    }
    for question in &inbox.questions {
        lines.push(
            serde_json::to_string(question)
                .unwrap_or_else(|_| "Frage nicht darstellbar".to_owned()),
        );
    }
    if let Some(cursor) = &inbox.question_next {
        lines.push(format!(
            "Nächste Seite: --after {}:{}",
            cursor.owner_epoch, cursor.revision
        ));
    }
    if let Some(receipt) = &inbox.receipt {
        lines.push(format!(
            "Gespeicherte Antwort: {}",
            serde_json::to_string(receipt).unwrap_or_default()
        ));
    } else if receipt_requested {
        lines.push("Ein fehlender Beleg beweist kein früheres Nichtausführen.".to_owned());
    }
    lines.join("\n")
}

fn read_request(path: &Path) -> Result<AnswerRequest> {
    let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only())
        .map_err(|_| Failure::invalid("Antwortdatei nicht sicher lesbar"))?;
    if !file
        .metadata()
        .map_err(|_| Failure::invalid("Antwortdatei nicht prüfbar"))?
        .is_file()
    {
        return Err(Failure::invalid(
            "Antwortdatei muss eine reguläre Datei sein",
        ));
    }
    let mut bytes = Vec::new();
    file.take(REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::invalid("Antwortdatei nicht lesbar"))?;
    if bytes.len() as u64 > REQUEST_BYTES {
        return Err(Failure::invalid("Antwortdatei ist zu groß"));
    }
    // Serde diagnostics can contain a decoded attacker-controlled field name.
    let request: AnswerRequest = serde_json::from_slice(&bytes).map_err(|error| {
        Failure::invalid(format!(
            "Ungültige Antwortdatei (Zeile {}, Spalte {})",
            error.line(),
            error.column()
        ))
    })?;
    request
        .validate()
        .map_err(|_| Failure::invalid("Ungültige Anfrage-ID oder Fragenticket"))?;
    Ok(request)
}

pub(crate) fn answer(global: &GlobalArgs, args: DodAnswerArgs) -> Outcome {
    finish((|| {
        let request = read_request(&args.request)?;
        let source = Source::select(global, args.socket)?;
        let receipt = runtime()?
            .block_on(async {
                let port = connect(&source, true, false).await?;
                let result = tokio::time::timeout(DEADLINE, port.dod_answer(request.clone())).await;
                match result {
                    Ok(result) => answer_response(&request, result),
                    Err(_) => Err(unknown_answer(&request)),
                }
            })
            .map_err(|error| error.at(&source))?;
        let text = format!(
            "DoD-Antwort gespeichert · {} · {:?}",
            receipt.request.request_id, receipt.disposition
        );
        Ok((
            text,
            serde_json::to_value(receipt)
                .map_err(|_| Failure::unavailable("Beleg nicht darstellbar"))?,
        ))
    })())
}

fn answer_response(
    request: &AnswerRequest,
    result: std::result::Result<dod::AnswerReceipt, harw_protocol::PortError>,
) -> Result<dod::AnswerReceipt> {
    match result {
        Ok(receipt) if receipt.request == *request && receipt.validate().is_ok() => Ok(receipt),
        // A generic RPC error can follow durable commit after authority changed.
        _ => Err(unknown_answer(request)),
    }
}

fn unknown_answer(request: &AnswerRequest) -> Failure {
    let mut failure = Failure::new(
        FailureKind::UnknownOutcome,
        "Antwortausgang unklar; keine Wiederholung ausgeführt. Antwortdatei behalten.",
    );
    failure.request_id = Some(request.request_id.clone());
    failure
}

fn finish(result: Result<(String, serde_json::Value)>) -> Outcome {
    match result {
        Ok((text, json)) => Outcome::new(0, text, json),
        Err(error) => {
            let reconciliation = match (&error.socket, &error.request_id) {
                (Some(socket), Some(request_id)) => Some(
                    serde_json::json!({"command":"harw dod inbox", "socket":socket, "request_id":request_id}),
                ),
                _ => None,
            };
            let mut text = error.message.clone();
            if let Some(socket) = &error.socket {
                let quoted = format!("'{}'", socket.replace('\'', "'\\''"));
                text.push_str(&format!("\nQuelle: Unix-Socket {quoted}"));
                if let Some(request_id) = &error.request_id {
                    text.push_str(&format!(
                        "\nPrüfen: harw dod inbox --socket {quoted} --receipt {request_id}"
                    ));
                }
            }
            Outcome::new(
                error.kind.code(),
                text,
                serde_json::json!({"state":error.kind.name(),
                "message":error.message, "source":{"transport":"unix", "socket":error.socket},
                "request_id":error.request_id, "reconciliation":reconciliation}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> AnswerRequest {
        AnswerRequest {
            request_id: "8b4b5122-58f7-457c-82c7-592a2de777bb".into(),
            ticket: dod::QuestionTicket {
                owner_epoch: "7b4b5122-58f7-457c-82c7-592a2de777bb".into(),
                finding_id: "6b4b5122-58f7-457c-82c7-592a2de777bb".into(),
                record_digest: "a".repeat(64),
                revision: 91,
            },
            answer: dod::TriageAnswer::TreatNormally,
        }
    }

    #[test]
    fn post_dispatch_denial_cannot_prove_that_a_durable_answer_did_not_commit() {
        let request = request();
        for error in [
            harw_protocol::PortError::Denied("grant changed after commit".into()),
            harw_protocol::PortError::NotFound,
            harw_protocol::PortError::Revoked,
        ] {
            assert_eq!(
                answer_response(&request, Err(error)),
                Err(unknown_answer(&request))
            );
        }
    }

    #[test]
    fn query_rejects_malformed_or_zero_cursor_and_receipt_before_connect() {
        for after in [
            "no-cursor",
            "7b4b5122-58f7-457c-82c7-592a2de777bb:0",
            "other:1",
        ] {
            assert!(
                query(&DodInboxArgs {
                    socket: None,
                    after: Some(after.into()),
                    receipt: None
                })
                .is_err()
            );
        }
        assert!(
            query(&DodInboxArgs {
                socket: None,
                after: None,
                receipt: Some("not-a-uuid".into())
            })
            .is_err()
        );
    }

    #[test]
    fn query_retains_exact_owner_cursor_and_actor_receipt_request() -> Result<()> {
        let epoch = "7b4b5122-58f7-457c-82c7-592a2de777bb";
        let request = query(&DodInboxArgs {
            socket: None,
            after: Some(format!("{epoch}:91")),
            receipt: Some(epoch.into()),
        })?;
        assert_eq!(
            request.question_after,
            Some(DodQuestionCursor {
                owner_epoch: epoch.into(),
                revision: 91
            })
        );
        assert_eq!(request.receipt_request_id.as_deref(), Some(epoch));
        Ok(())
    }

    #[test]
    fn invalid_or_oversized_answer_file_cannot_reach_the_port()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("request.json");
        std::fs::write(&path, b"{}")?;
        assert!(read_request(&path).is_err());
        std::fs::write(&path, vec![b' '; REQUEST_BYTES as usize + 1])?;
        assert!(read_request(&path).is_err());
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias.json");
            std::os::unix::fs::symlink(&path, &alias)?;
            assert!(read_request(&alias).is_err());
        }
        Ok(())
    }

    #[test]
    fn answer_file_retains_exact_ticket_request_and_routing_choice()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("answer.json");
        let request = request();
        std::fs::write(&path, serde_json::to_vec(&request)?)?;
        assert_eq!(read_request(&path)?, request);
        assert!(path.exists());
        Ok(())
    }

    #[test]
    fn decoded_unknown_field_never_reaches_terminal_output()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("attack.json");
        let mut value = serde_json::to_value(request())?;
        value
            .as_object_mut()
            .ok_or("request object")?
            .insert("\u{1b}]52;c;bad\u{7}".into(), serde_json::Value::Null);
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        let error = read_request(&path).err().ok_or("expected parser refusal")?;
        let out = finish(Err(error));
        assert_eq!(out.code, 2);
        assert_eq!(out.json["state"], "invalid_request");
        assert!(!out.text.contains('\u{1b}') && !out.text.contains('\u{7}'));
        Ok(())
    }

    #[test]
    fn every_failure_has_json_and_unknown_reconciliation_retains_exact_socket() -> Result<()> {
        for kind in [
            FailureKind::InvalidRequest,
            FailureKind::Refused,
            FailureKind::Unavailable,
            FailureKind::UnknownOutcome,
        ] {
            let out = finish(Err(Failure::new(kind, "failure")));
            assert_eq!(out.json["state"], kind.name());
            assert_eq!(out.code, kind.code());
        }
        let source = Source::from_path(PathBuf::from("/tmp/harw ' alternate.sock"))?;
        let out = finish(Err(unknown_answer(&request()).at(&source)));
        assert_eq!(out.json["reconciliation"]["socket"], source.socket);
        assert!(
            out.text
                .contains("--socket '/tmp/harw '\\'' alternate.sock'")
        );
        assert_eq!(
            out.json["reconciliation"]["request_id"],
            request().request_id
        );
        assert!(Source::from_path(PathBuf::from("/tmp/bad\u{1b}.sock")).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires root, setpriv and python3; disposable kernel peer-credential fixture"]
    async fn foreign_uid_receives_no_http_or_answer_bytes()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;
        assert_eq!(rustix::process::geteuid().as_raw(), 0);
        let directory = tempfile::tempdir()?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o1777))?;
        let path = directory.path().join("foreign.sock");
        let script = r#"
import socket,sys,os
s=socket.socket(socket.AF_UNIX);s.settimeout(8);s.bind(sys.argv[1]);os.chmod(sys.argv[1],0o666);s.listen(1)
print('ready',flush=True)
c,_=s.accept();c.settimeout(8);data=c.recv(4096)
print('observed_input_bytes='+str(len(data)),flush=True)
c.close();s.close()
if data: raise SystemExit(1)
"#;
        let mut child = tokio::process::Command::new("/usr/bin/setpriv")
            .args([
                "--reuid=65534",
                "--regid=65534",
                "--clear-groups",
                "--no-new-privs",
                "/usr/bin/python3",
                "-I",
                "-c",
                script,
            ])
            .arg(&path)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/tmp")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut output = tokio::io::BufReader::new(child.stdout.take().ok_or("fixture stdout")?);
        let mut line = String::new();
        tokio::time::timeout(DEADLINE, output.read_line(&mut line)).await??;
        assert_eq!(line.trim(), "ready");
        let source = Source::from_path(path)?;
        let result = connect(&source, true, false).await;
        assert!(matches!(
            result,
            Err(Failure {
                kind: FailureKind::Refused,
                ..
            })
        ));
        line.clear();
        tokio::time::timeout(DEADLINE, output.read_line(&mut line)).await??;
        assert_eq!(line.trim(), "observed_input_bytes=0");
        assert!(
            tokio::time::timeout(DEADLINE, child.wait())
                .await??
                .success()
        );
        Ok(())
    }
}
