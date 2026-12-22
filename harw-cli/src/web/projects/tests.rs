//! Tests von [`Projects`]: was wann gesendet wird. Ein mitlesender Host nimmt
//! jede Anfrage auf und gibt vorbereitete Antworten.

use std::collections::VecDeque;
use std::future::ready;

use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, AttachParams, CreateParams, FrameEnvelope, HelloAck,
    HelloParams, HistoryParams, InterruptParams, ProjectsResult, RespondResult, SessionSummary,
    SetEffortParams, SetModeParams, SetModelParams, SubmitParams, SubmitResult,
};
use harw_protocol::{FrameSource, PortFuture};
use harw_types::SessionId;

use super::*;
use crate::test_support::{TestError, TestResult, ctx};

/// Eine vorbereitete Antwort des Hosts.
enum Reply {
    Json(Value),
    Error(PortError),
    /// Der Host antwortet nie.
    Silent,
}

#[derive(Default)]
struct FakeHost {
    /// Jede Anfrage mit der Nummer ihrer Verbindung.
    sent: std::sync::Mutex<Vec<(usize, &'static str, Value)>>,
    replies: std::sync::Mutex<VecDeque<Reply>>,
    opened: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicUsize,
}

impl FakeHost {
    fn next(&self, line: usize, method: &'static str, params: Value) -> Reply {
        if let Ok(mut sent) = self.sent.lock() {
            sent.push((line, method, params));
        }
        self.replies
            .lock()
            .ok()
            .and_then(|mut replies| replies.pop_front())
            .unwrap_or(Reply::Error(PortError::NotFound))
    }

    fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Alles, was etwas ändern kann.
    fn changes(&self) -> Vec<(usize, &'static str, Value)> {
        self.sent
            .lock()
            .map(|sent| {
                sent.iter()
                    .filter(|(_, method, _)| {
                        !matches!(
                            *method,
                            "projects" | "project_memory" | "project_memory_sources"
                        )
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn push(&self, reply: Reply) {
        if let Ok(mut replies) = self.replies.lock() {
            replies.push_back(reply);
        }
    }
}

struct FakeLine {
    host: Arc<FakeHost>,
    number: usize,
}

impl Line for FakeLine {
    fn port(&self) -> &dyn SessionPort {
        self
    }
}

impl Drop for FakeLine {
    fn drop(&mut self) {
        self.host
            .closed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct FakeDoor(Arc<FakeHost>);

impl Door for FakeDoor {
    fn serves(&self, uid: u32) -> bool {
        uid == 1000
    }

    fn open(&self) -> LineFuture<'_> {
        let number = self
            .0
            .opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let line = FakeLine {
            host: Arc::clone(&self.0),
            number,
        };
        Box::pin(ready(Ok(Box::new(line) as Box<dyn Line>)))
    }
}

macro_rules! never_dispatched {
    ($(fn $method:ident($input:ty) -> $output:ty;)*) => {
        $(fn $method(&self, _: $input) -> PortFuture<'_, $output> {
            Box::pin(ready(Err(PortError::NotFound)))
        })*
    };
}

macro_rules! recorded {
    ($(fn $method:ident($input:ty) -> $output:ty;)*) => {
        $(fn $method(&self, params: $input) -> PortFuture<'_, $output> {
            let params = serde_json::to_value(&params).unwrap_or_default();
            let reply = self.host.next(self.number, stringify!($method), params);
            Box::pin(async move {
                match reply {
                    Reply::Json(value) => {
                        serde_json::from_value(value).map_err(|_| PortError::NotFound)
                    }
                    Reply::Error(error) => Err(error),
                    Reply::Silent => std::future::pending().await,
                }
            })
        })*
    };
}

impl SessionPort for FakeLine {
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(ready(Err(PortError::NotFound)))
    }

    never_dispatched! {
        fn hello(HelloParams) -> HelloAck;
        fn create(CreateParams) -> SessionSummary;
        fn attach(AttachParams) -> (AttachAck, Box<dyn FrameSource>);
        fn detach(SessionId) -> ();
        fn history(HistoryParams) -> Vec<FrameEnvelope>;
        fn submit(SubmitParams) -> SubmitResult;
        fn interrupt(InterruptParams) -> ();
        fn resume(SessionId) -> ();
        fn close(SessionId) -> ();
        fn respond(ApprovalRespondParams) -> RespondResult;
        fn set_model(SetModelParams) -> ();
        fn set_mode(SetModeParams) -> ();
        fn set_effort(SetEffortParams) -> ();
    }

    recorded! {
        fn projects(ProjectsParams) -> ProjectsResult;
        fn project_create(ProjectCreateParams) -> ProjectCreateResult;
        fn project_memory(ProjectMemoryTarget) -> ProjectMemoryView;
        fn project_memory_update(ProjectMemoryUpdateParams) -> ProjectMemoryChange;
        fn project_memory_sources(ProjectMemoryTarget)
            -> harw_protocol::project_memory::ProjectMemorySourcesResult;
        fn project_memory_relink(ProjectMemoryRelinkParams) -> ProjectMemoryChange;
        fn project_memory_delete(ProjectMemoryDeleteParams) -> ProjectMemoryChange;
    }
}

fn projects(replies: impl IntoIterator<Item = Value>) -> (Arc<FakeHost>, Projects) {
    let host = Arc::new(FakeHost::default());
    for reply in replies {
        host.push(Reply::Json(reply));
    }
    let projects = Projects::through(Arc::new(FakeDoor(Arc::clone(&host))));
    (host, projects)
}

fn isolated(revision: u64) -> Value {
    json!({
        "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
        "part_id": "b2".repeat(32), "revision": revision, "state": "isolated",
        "settings": {"read_general": true, "include_unknown_origin": true,
                     "read_projects": false, "released": false},
        "selected": [{"project_id": "c3".repeat(16), "release_epoch": 1}]
    })
}

fn ordinary() -> Value {
    json!({"project_key": "notes", "label": "Notes", "revision": 0, "state": "ordinary"})
}

fn sources() -> Value {
    json!({"sources": [
        {"project_id": "d4".repeat(16), "label": "Garden", "release_epoch": 2}
    ]})
}

fn question() -> Value {
    json!({
        "result": "confirmation_required",
        "challenge": {
            "confirmation": "ab".repeat(32),
            "expires_at": (Timestamp::now() + Duration::from_secs(100)).to_string(),
        }
    })
}

/// Stellt eine Anfrage so, wie die Webseite sie sendet.
async fn ask(projects: &Projects, request: Value) -> TestResult<Value> {
    let request: ProjectRequest =
        serde_json::from_value(request).map_err(ctx("a request of the page"))?;
    let output = projects.execute(request).await.map_err(ctx("an answer"))?;
    let data = output.data.ok_or(TestError::Missing("data"))?;
    let text: Value = serde_json::from_str(&output.text).map_err(ctx("text is JSON"))?;
    assert_eq!(text, data);
    Ok(data)
}

fn review_id(answer: &Value, step: &str) -> TestResult<String> {
    if answer["state"] != "review" || answer["step"] != step {
        return Err(TestError::Unexpected(answer.to_string()));
    }
    answer["review"]
        .as_str()
        .map(str::to_owned)
        .ok_or(TestError::Missing("review"))
}

async fn confirm(projects: &Projects, review: &str) -> TestResult<Value> {
    ask(projects, json!({"action": "confirm", "review": review})).await
}

fn create() -> Value {
    json!({"action": "preview_create", "name": "Notes", "isolated": {"released": true}})
}

#[tokio::test]
async fn every_preview_only_reads() -> TestResult {
    let mut locked = isolated(3);
    locked["state"] = json!("locked");
    for (view, request) in [
        (None, create()),
        (
            Some(isolated(3)),
            json!({"action": "preview_update", "project": "notes", "revision": "3",
                   "change": {"released": true}}),
        ),
        (
            Some(locked),
            json!({"action": "preview_relink", "project": "notes", "revision": "3",
                   "decision": "moved"}),
        ),
        (
            Some(isolated(3)),
            json!({"action": "preview_delete", "project": "notes", "revision": "3",
                   "name": " Notes"}),
        ),
    ] {
        let replies = view.into_iter().flat_map(|view| [view, sources()]);
        let (host, projects) = projects(replies);
        let answer = ask(&projects, request).await?;
        review_id(&answer, "preview")?;
        assert_eq!(answer["expires_in"], 300);
        assert!(host.changes().is_empty());
        // Bis zur Nachfrage des Hosts bleibt keine Verbindung offen.
        assert_eq!(FakeHost::count(&host.opened), 1);
        assert_eq!(FakeHost::count(&host.closed), 1);
    }
    Ok(())
}

#[tokio::test]
async fn a_challenge_waits_for_a_second_confirmation_on_the_same_line() -> TestResult {
    let mut memory = isolated(1);
    memory["settings"] = json!({"read_general": false, "include_unknown_origin": false,
                                "read_projects": false, "released": true});
    memory["selected"] = json!([]);
    let (host, projects) = projects([question(), json!({"result": "created", "memory": memory})]);
    let first = ask(&projects, create()).await?;
    let asked = confirm(&projects, &review_id(&first, "preview")?).await?;
    let second = review_id(&asked, "host")?;
    assert_eq!(asked["effect"], first["effect"]);
    assert!(!asked.to_string().contains(&"ab".repeat(32)));

    let sent = host.changes();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.get("confirmation").is_none());

    let done = confirm(&projects, &second).await?;
    assert_eq!(done["state"], "done");
    assert_eq!(done["kind"], "create");
    assert_eq!(done["project"]["revision"], "1");
    let sent = host.changes();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].0, sent[0].0);
    let mut expected = sent[0].2.clone();
    expected["confirmation"] = json!("ab".repeat(32));
    assert_eq!(sent[1].2, expected);
    assert_eq!(FakeHost::count(&host.opened), FakeHost::count(&host.closed));

    assert_eq!(
        confirm(&projects, &second).await?["state"],
        "review_expired"
    );
    assert_eq!(host.changes().len(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_uncertain_result_is_never_sent_again() -> TestResult {
    for (reply, state) in [
        (Reply::Json(json!({"result": "unknown"})), "unknown"),
        (Reply::Silent, "unknown"),
        (Reply::Error(PortError::Busy("x".into())), "busy"),
        (Reply::Error(PortError::Protocol("x".into())), "invalid"),
        (Reply::Error(PortError::Revoked), "denied"),
    ] {
        let (host, projects) = projects([]);
        host.push(reply);
        let review = review_id(&ask(&projects, create()).await?, "preview")?;
        let answer = confirm(&projects, &review).await?;
        assert_eq!(answer, json!({"state": state}));
        assert_eq!(
            confirm(&projects, &review).await?["state"],
            "review_expired"
        );
        assert_eq!(host.changes().len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn a_wrong_id_keeps_the_open_review() -> TestResult {
    let (host, projects) = projects([json!({"result": "unknown"})]);
    let review = review_id(&ask(&projects, create()).await?, "preview")?;
    assert_eq!(
        confirm(&projects, "other").await?["state"],
        "review_expired"
    );
    let other = json!({"action": "discard", "review": "other"});
    assert_eq!(ask(&projects, other).await?["state"], "ok");
    assert!(host.changes().is_empty());
    assert_eq!(confirm(&projects, &review).await?["state"], "unknown");
    Ok(())
}

#[tokio::test]
async fn discarding_and_replacing_end_the_held_line() -> TestResult {
    let (host, projects) = projects([question(), question()]);
    for replace in [false, true] {
        let review = review_id(&ask(&projects, create()).await?, "preview")?;
        let held = review_id(&confirm(&projects, &review).await?, "host")?;
        assert_eq!(
            FakeHost::count(&host.opened),
            FakeHost::count(&host.closed) + 1
        );
        let next = if replace {
            create()
        } else {
            json!({"action": "discard", "review": held})
        };
        ask(&projects, next).await?;
        assert_eq!(FakeHost::count(&host.opened), FakeHost::count(&host.closed));
        assert_eq!(confirm(&projects, &held).await?["state"], "review_expired");
    }
    assert_eq!(host.changes().len(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_expired_review_is_gone_with_its_line() -> TestResult {
    let (host, projects) = projects([question()]);
    let old = review_id(&ask(&projects, create()).await?, "preview")?;
    tokio::time::sleep(PREVIEW_LIFETIME + Duration::from_secs(1)).await;
    assert_eq!(confirm(&projects, &old).await?["state"], "review_expired");
    assert!(host.changes().is_empty());

    let review = review_id(&ask(&projects, create()).await?, "preview")?;
    let held = review_id(&confirm(&projects, &review).await?, "host")?;
    tokio::time::sleep(CHALLENGE_LIFETIME).await;
    assert_eq!(FakeHost::count(&host.opened), FakeHost::count(&host.closed));
    assert_eq!(confirm(&projects, &held).await?["state"], "review_expired");
    assert_eq!(host.changes().len(), 1);
    Ok(())
}

#[test]
fn a_challenge_ends_before_the_host_forgets_it() {
    let after = |seconds| challenge_lifetime(Timestamp::now() + Duration::from_secs(seconds));
    assert_eq!(after(3), None);
    assert!(after(60).is_some_and(|left| left <= Duration::from_secs(55)));
    assert_eq!(after(900), Some(Duration::from_secs(115)));
    assert_eq!(
        challenge_lifetime(Timestamp::now() - Duration::from_secs(5)),
        None
    );
}

#[tokio::test]
async fn a_normal_project_is_created_without_switches_or_instance() -> TestResult {
    let (host, projects) = projects([json!({
        "result": "refused", "reason": "known_parent",
        "existing": {"project_key": "garden", "label": "Garden"}
    })]);
    let preview = ask(
        &projects,
        json!({"action": "preview_create", "name": "Notes"}),
    )
    .await?;
    assert_eq!(
        preview["effect"],
        json!({"kind": "create", "name": "Notes", "isolated": null})
    );
    let answer = confirm(&projects, &review_id(&preview, "preview")?).await?;
    assert_eq!(
        answer,
        json!({"state": "refused", "reason": "known_parent", "existing": "Garden"})
    );
    let sent = host.changes();
    let request = sent[0].2.as_object().ok_or(TestError::Missing("request"))?;
    let mut names: Vec<&str> = request.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["memory", "name", "request_id"]);
    assert_eq!(request["memory"], "normal");
    assert_eq!(request["request_id"].as_str().map(str::len), Some(32));
    Ok(())
}

fn update(revision: &str, change: Value) -> Value {
    json!({"action": "preview_update", "project": "notes", "revision": revision, "change": change})
}

/// Sendet eine Änderung und gibt Wirkung und gesendete Anfrage zurück.
async fn updated(view: Value, revision: &str, change: Value) -> TestResult<(Value, Value)> {
    let (host, projects) = projects([view, sources(), json!({"result": "unknown"})]);
    let preview = ask(&projects, update(revision, change)).await?;
    confirm(&projects, &review_id(&preview, "preview")?).await?;
    let request = host
        .changes()
        .pop()
        .ok_or(TestError::Missing("a sent change"))?;
    Ok((preview["effect"].clone(), request.2))
}

#[tokio::test]
async fn an_ordinary_project_takes_sources_but_no_switches() -> TestResult {
    for name in [
        "read_general",
        "include_unknown_origin",
        "read_projects",
        "released",
    ] {
        let (host, projects) = projects([ordinary(), sources()]);
        let mut change = json!({});
        change[name] = json!(false);
        let answer = ask(&projects, update("0", change)).await?;
        assert_eq!(answer, json!({"state": "unavailable"}));
        assert!(host.changes().is_empty());
    }
    let pin = json!({"id": "d4".repeat(16), "epoch": "2"});
    let (effect, sent) = updated(ordinary(), "0", json!({"sources": [pin]})).await?;
    assert_eq!(effect["added"], json!(["Garden"]));
    assert_eq!(
        sent,
        json!({
            "target": {"project_key": "notes"},
            "expected_revision": 0,
            "sources": [{"project_id": "d4".repeat(16), "release_epoch": 2}]
        })
    );
    Ok(())
}

#[tokio::test]
async fn only_real_changes_are_shown_and_sent() -> TestResult {
    let (effect, sent) = updated(
        isolated(3),
        "3",
        json!({"read_general": false, "read_projects": false,
               "sources": [{"id": "d4".repeat(16), "epoch": "2"}]}),
    )
    .await?;
    // Die älteren Einträge enden mit; gesendet wird nur der eine Schalter.
    assert_eq!(
        effect["switches"],
        json!([
            {"name": "read_general", "to": false},
            {"name": "include_unknown_origin", "to": false}
        ])
    );
    assert_eq!(effect["added"], json!(["Garden"]));
    assert_eq!(effect["removed"], json!([null]));
    assert_eq!(sent["read_general"], false);
    for absent in ["include_unknown_origin", "read_projects", "released"] {
        assert!(sent.get(absent).is_none(), "{absent}");
    }

    let kept = json!([{"id": "c3".repeat(16), "epoch": "1"}]);
    let stale = json!([{"id": "d4".repeat(16), "epoch": "1"}]);
    for (revision, change, state) in [
        ("3", json!({}), "invalid"),
        (
            "3",
            json!({"read_general": true, "sources": kept}),
            "invalid",
        ),
        ("3", json!({"sources": stale}), "unavailable"),
        (
            "3",
            json!({"sources": [{"id": "x", "epoch": "1"}]}),
            "invalid",
        ),
        (
            "3",
            json!({"read_general": false, "include_unknown_origin": true}),
            "invalid",
        ),
        ("2", json!({"released": true}), "changed"),
    ] {
        let (host, projects) = projects([isolated(3), sources()]);
        let answer = ask(&projects, update(revision, change.clone())).await?;
        assert_eq!(answer, json!({"state": state}), "{change}");
        assert!(host.changes().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn unreadable_sources_stay_unknown_and_cannot_be_added() -> TestResult {
    let (_, unread) = projects([isolated(3)]);
    let answer = ask(&unread, json!({"action": "open", "project": "notes"})).await?;
    assert_eq!(answer["sources"], Value::Null);
    let project = &answer["project"];
    assert_eq!(project["revision"], "3");
    assert_eq!(project["unknown_origin_entries"], Value::Null);
    assert_eq!(project["selected"][0]["label"], Value::Null);

    let (host, projects) = projects([isolated(3)]);
    let pin = json!({"id": "d4".repeat(16), "epoch": "2"});
    let answer = ask(&projects, update("3", json!({"sources": [pin]}))).await?;
    assert_eq!(answer["state"], "unavailable");
    assert!(host.changes().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_delete_sends_the_typed_name_unchanged() -> TestResult {
    let (host, projects) = projects([isolated(3), sources(), json!({"result": "unavailable"})]);
    let preview = ask(
        &projects,
        json!({"action": "preview_delete", "project": "notes", "revision": "3",
               "name": " notes", "delete_chats": true}),
    )
    .await?;
    let answer = confirm(&projects, &review_id(&preview, "preview")?).await?;
    assert_eq!(answer["state"], "unavailable");
    let sent = host.changes();
    assert_eq!(sent[0].2["name"], " notes");
    assert_eq!(sent[0].2["delete_chats"], true);
    assert!(sent[0].2["target"].get("instance_id").is_none());
    Ok(())
}

#[tokio::test]
async fn the_list_skips_chats_without_a_project_and_says_when_it_is_cut() -> TestResult {
    let page = |key: &str| {
        json!({
            "projects": [{"project_key": key, "label": key, "session_count": 1,
                          "last_activity": "2026-12-22T00:00:00Z", "active_count": 0}],
            "next_cursor": "more", "share": {"mode": "continue", "tier": "owner"}
        })
    };
    let (host, projects) = projects([page(""), page("notes"), page("garden"), page("late")]);
    let answer = ask(&projects, json!({"action": "list"})).await?;
    let rows = answer["projects"]
        .as_array()
        .ok_or(TestError::Missing("projects"))?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["key"], "notes");
    assert_eq!(rows[0]["memory"], Value::Null);
    assert_eq!(answer["truncated"], true);
    assert_eq!(FakeHost::count(&host.closed), 1);
    Ok(())
}

#[tokio::test]
async fn a_missing_socket_means_no_host() -> TestResult {
    let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let projects = Projects::new(HostLink::with_socket(dir.path().join("session.sock")));
    for request in [
        json!({"action": "support"}),
        json!({"action": "list"}),
        create(),
    ] {
        assert_eq!(ask(&projects, request).await?, json!({"state": "no_host"}));
    }
    Ok(())
}
