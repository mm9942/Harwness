//! Human operator DoD requests over the already authenticated local session port.
//! This client never opens a dispatcher owner, starts triage or authorizes defense.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harw_protocol::SessionPort;
use harw_protocol::dod::{self, AnswerRequest, DodQuestionCursor, SnapshotRequest};
use harw_protocol::session_wire::features;
use harw_session_remote::{ConnectOptions, RemotePort, connect_unix};

use crate::cli::{DodAnswerArgs, DodInboxArgs, GlobalArgs};
use crate::output::Printer;

const DEADLINE: Duration = Duration::from_secs(15);
const REQUEST_BYTES: u64 = 8192;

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

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("DoD: {error}"))
}

fn socket(global: &GlobalArgs, explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = global
        .profile
        .clone()
        .unwrap_or_else(|| harw_home::active_profile_name(&home));
    let profile = harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    Ok(crate::session_serve::SessionServeConfig::for_profile(
        &home,
        &cwd,
        &profile,
        None,
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
    )
    .socket)
}

fn query(args: &DodInboxArgs) -> Result<SnapshotRequest, String> {
    let question_after = args
        .after
        .as_ref()
        .map(|cursor| {
            let (epoch, revision) = cursor
                .rsplit_once(':')
                .ok_or("Fragen-Cursor braucht EPOCH:REVISION")?;
            let cursor = DodQuestionCursor {
                owner_epoch: epoch.to_owned(),
                revision: revision.parse().map_err(|_| "Ungültige Cursor-Revision")?,
            };
            if !cursor.valid() {
                return Err("Ungültiger Fragen-Cursor");
            }
            Ok(cursor)
        })
        .transpose()
        .map_err(str::to_owned)?;
    let request = SnapshotRequest {
        include_inbox: true,
        question_after,
        receipt_request_id: args.receipt.clone(),
        ..SnapshotRequest::default()
    };
    request.validate().map_err(|error| error.to_string())?;
    Ok(request)
}

async fn connect(path: PathBuf, answer: bool) -> Result<OperatorConnection, String> {
    let mut options = ConnectOptions::new("Harw local DoD operator");
    options.requested_caps = Some(harw_protocol::ClientCaps::OBSERVE);
    options.features = [
        features::DOD_READ_V1,
        features::DOD_VERDICTS_V1,
        features::DOD_FEED_V1,
        features::DOD_INBOX_V1,
        features::DOD_INBOX_PAGES_V1,
    ]
    .iter()
    .map(|feature| (*feature).to_owned())
    .collect();
    if answer {
        options.features.push(features::DOD_ANSWER_V1.to_owned());
    }
    let connection = tokio::time::timeout(DEADLINE, connect_unix(path, options))
        .await
        .map_err(|_| "DoD-Verbindungsaufbau abgelaufen".to_owned())?
        .map_err(|error| format!("Lokaler DoD-Port nicht erreichbar: {error}"))?;
    for required in [features::DOD_READ_V1, features::DOD_INBOX_V1] {
        if !connection
            .hello_ack()
            .features
            .iter()
            .any(|feature| feature == required)
        {
            connection.abort_transport();
            return Err(
                "DoD-Inbox ist am gewählten Gateway nicht unabhängig freigegeben".to_owned(),
            );
        }
    }
    if answer
        && !connection
            .hello_ack()
            .features
            .iter()
            .any(|feature| feature == features::DOD_ANSWER_V1)
    {
        connection.abort_transport();
        return Err("DoD-Antworten sind für diesen lokalen Operator nicht freigegeben".to_owned());
    }
    Ok(OperatorConnection(RemotePort::new(connection)))
}

pub(crate) fn inbox(global: &GlobalArgs, args: DodInboxArgs) -> Result<(), String> {
    let request = query(&args)?;
    let receipt_requested = request.receipt_request_id.is_some();
    let socket = socket(global, args.socket)?;
    let snapshot = runtime()?.block_on(async {
        let port = connect(socket, request.receipt_request_id.is_some()).await?;
        if (request.question_after.is_some() || request.receipt_request_id.is_some())
            && !port
                .connection()
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::DOD_INBOX_PAGES_V1)
        {
            return Err("Gateway unterstützt keine exakte Seiten-/Antwortabfrage".to_owned());
        }
        tokio::time::timeout(DEADLINE, port.dod_snapshot(request))
            .await
            .map_err(|_| "DoD-Leseanfrage abgelaufen".to_owned())?
            .map_err(|error| format!("DoD-Inbox nicht lesbar: {error}"))
    })?;
    snapshot.validate().map_err(|error| error.to_string())?;
    let text = inbox_text(&snapshot, receipt_requested);
    Printer::new(global.output()).value(
        &text,
        serde_json::to_value(snapshot).map_err(|error| error.to_string())?,
    )
}

fn inbox_text(snapshot: &dod::Snapshot, receipt_requested: bool) -> String {
    let Some(inbox) = &snapshot.inbox else {
        return "DoD-Inbox ist derzeit nicht verfügbar.".to_owned();
    };
    let mut lines = vec![format!(
        "DoD · {} offene Fragen · Quelle {}",
        inbox.pending_total,
        if inbox.source_current {
            "aktuell"
        } else {
            "nicht aktuell"
        }
    )];
    if inbox.coverage_gap || inbox.question_gap {
        lines.push("Abdeckung unvollständig; gespeicherte Historie prüfen.".to_owned());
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
        lines.push(
            "Ein fehlender gespeicherter Beleg beweist kein früheres Nichtausführen.".to_owned(),
        );
    }
    lines.join("\n")
}

fn read_request(path: &Path) -> Result<AnswerRequest, String> {
    let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only())
        .map_err(|error| format!("Antwortdatei nicht sicher lesbar: {error}"))?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("Antwortdatei muss eine reguläre Datei sein".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > REQUEST_BYTES {
        return Err("Antwortdatei ist zu groß".to_owned());
    }
    let request: AnswerRequest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Ungültige Antwortdatei: {error}"))?;
    request.validate().map_err(|error| error.to_string())?;
    Ok(request)
}

pub(crate) fn answer(global: &GlobalArgs, args: DodAnswerArgs) -> Result<(), String> {
    let request = read_request(&args.request)?;
    let socket = socket(global, args.socket)?;
    let receipt = runtime()?.block_on(async {
        let port = connect(socket, true).await?;
        let result = tokio::time::timeout(DEADLINE, port.dod_answer(request.clone())).await;
        match result {
            Ok(Ok(receipt)) if receipt.request == request => {
                receipt.validate().map_err(|_| unknown_answer(&request))?;
                Ok(receipt)
            }
            Ok(Err(
                harw_protocol::PortError::Denied(_)
                | harw_protocol::PortError::NotFound
                | harw_protocol::PortError::Revoked,
            )) => Err("Diese exakte Antwort wurde vom Gateway abgelehnt.".to_owned()),
            _ => Err(unknown_answer(&request)),
        }
    })?;
    let text = format!(
        "DoD-Antwort gespeichert · {} · {:?}",
        receipt.request.request_id, receipt.disposition
    );
    Printer::new(global.output()).value(
        &text,
        serde_json::to_value(receipt).map_err(|error| error.to_string())?,
    )
}

fn unknown_answer(request: &AnswerRequest) -> String {
    format!(
        "Antwortausgang unklar; keine Wiederholung ausgeführt. Datei behalten und mit `harw dod inbox --receipt {}` am selben Gateway abgleichen.",
        request.request_id
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn query_retains_exact_owner_cursor_and_actor_receipt_request() -> Result<(), String> {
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
    -> Result<(), Box<dyn std::error::Error>> {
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
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("answer.json");
        let request = AnswerRequest {
            request_id: "8b4b5122-58f7-457c-82c7-592a2de777bb".into(),
            ticket: dod::QuestionTicket {
                owner_epoch: "7b4b5122-58f7-457c-82c7-592a2de777bb".into(),
                finding_id: "6b4b5122-58f7-457c-82c7-592a2de777bb".into(),
                record_digest: "a".repeat(64),
                revision: 91,
            },
            answer: dod::TriageAnswer::TreatNormally,
        };
        std::fs::write(&path, serde_json::to_vec(&request)?)?;
        assert_eq!(read_request(&path).map_err(std::io::Error::other)?, request);
        assert!(unknown_answer(&request).contains(&request.request_id));
        assert!(
            path.exists(),
            "ambiguous recovery material remains caller-owned"
        );
        Ok(())
    }
}
