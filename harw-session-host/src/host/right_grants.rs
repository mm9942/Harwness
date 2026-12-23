//! The temporary rights of a hosted session, for `/agent grants` and
//! `/agent revoke <id> [reason]`.
//!
//! A root agent can give an orchestrator below it a right for a limited time.
//! This module only shows such rights and takes them back or refuses an open
//! request. Nothing here gives, extends or approves a right.
//!
//! The core of the session holds the rights, so the driver answers. Showing
//! needs `observe`, taking back needs `control`. Taking back only narrows what
//! agents may do: it also works while a turn runs, while the session waits for
//! an approval and while the host drains. No core is loaded for either.

use harw_protocol::session_wire::{CommandEffect, CommandRunResult, refusal_codes};
use harw_types::SessionId;
use serde_json::{Value, json};

use super::{HostConnection, Need, refused_run};
use crate::driver::sanitize_notice;
use crate::error::HostError;
use crate::ops::SessionAction;

const USAGE: &str = "Aufruf: /agent grants | /agent revoke <id> [Begründung]";
const TEXT_UNSUPPORTED: &str = "Dieser Server unterstützt das nicht";
const TEXT_NOT_LOADED: &str = "Die Sitzung ist hier gerade nicht geladen. Befristete Rechte gibt \
     es nur in einer geladenen Sitzung.";
/// The same for a foreign, an ended and an unknown id.
const TEXT_NO_SUCH: &str =
    "Hier gibt es kein geltendes Recht und keine offene Bitte mit dieser Kennung.";

/// Longest shown name. Names can come from a model.
const MAX_NAME_CHARS: usize = 128;

/// The temporary rights and open requests of a loaded session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RightGrants {
    /// Rights that hold now.
    pub rights: Vec<RightGrant>,
    /// Requests nobody has decided yet.
    pub requests: Vec<OpenRightRequest>,
}

/// A temporary right to start workers. A limit that is `None` lasts until the
/// run ends; that is never the same as 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RightGrant {
    /// Id to take the right back with.
    pub id: String,
    /// Session id of the orchestrator that holds the right.
    pub receiver: String,
    /// Its role.
    pub receiver_role: String,
    /// Tools it may pass on.
    pub tools: Vec<String>,
    /// Extra permissions for the sandbox of a worker.
    pub permissions: Vec<String>,
    /// Extra network hosts for the sandbox of a worker.
    pub hosts: Vec<String>,
    /// Workers that only this right allows.
    pub targets: Vec<String>,
    /// Workers the right holds for; empty: any the receiver may start.
    pub workers: Vec<String>,
    /// Starts left.
    pub uses_left: Option<u32>,
    /// Seconds left.
    pub seconds_left: Option<u64>,
    /// Only passed through on the way to its receiver.
    pub in_transit: bool,
}

/// An open request for a temporary right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenRightRequest {
    /// Id to refuse the request with.
    pub id: String,
    /// Session id of the orchestrator that lacks the right.
    pub session: String,
    /// Its role.
    pub role: String,
    /// Whether it asked itself; otherwise the lack was only noted.
    pub asked: bool,
    /// The worker it wanted to start.
    pub target: String,
    /// Tools it may not pass on.
    pub tools: Vec<String>,
    /// Permissions its sandbox does not hold.
    pub permissions: Vec<String>,
}

/// The session action of the words after `/agent`. `None` for every form that
/// belongs elsewhere (`/agent`, `/agent list`, `/agent stop <id>`). The text of
/// an error never repeats a word.
pub(crate) fn command_action(args: &[String]) -> Option<Result<SessionAction, String>> {
    let (verb, rest) = args.split_first()?;
    match (verb.as_str(), rest) {
        ("grants", []) => Some(Ok(SessionAction::ShowRights)),
        ("revoke", [id, note @ ..]) => Some(Ok(SessionAction::RevokeRight {
            id: id.clone(),
            note: (!note.is_empty()).then(|| note.join(" ")),
        })),
        ("grants" | "revoke", _) => Some(Err(USAGE.to_owned())),
        _ => None,
    }
}

impl HostConnection {
    /// Show the temporary rights and open requests (needs `observe`).
    pub(super) fn show_rights(&self, id: &SessionId) -> Result<CommandRunResult, HostError> {
        self.admitted_slot(id, Need::Observe)?;
        Ok(match self.host.driver.right_grants(id) {
            Ok(Some(view)) => {
                let view = view.cleaned();
                applied(view.text(), view.data())
            }
            Ok(None) => applied(
                TEXT_NOT_LOADED.to_owned(),
                json!({ "v": 1, "loaded": false, "rights": [], "requests": [] }),
            ),
            Err(error) => unsupported(error)?,
        })
    }

    /// Take a right back or refuse an open request (needs `control`).
    ///
    /// The slot stays unlocked: the workers that are cancelled here report
    /// through a sink that takes the slot lock.
    pub(super) fn revoke_right(
        &self,
        id: &SessionId,
        right: &str,
        note: Option<&str>,
    ) -> Result<CommandRunResult, HostError> {
        self.admitted_slot(id, Need::Control)?;
        Ok(match self.host.driver.revoke_right_grant(id, right, note) {
            Ok(Some(cancelled)) => applied(
                format!("Beendet. Abgebrochene Worker: {cancelled}."),
                json!({ "v": 1, "cancelled": cancelled }),
            ),
            Ok(None) => refused_run(refusal_codes::OP_FAILED, TEXT_NO_SUCH),
            Err(error) => unsupported(error)?,
        })
    }
}

fn applied(text: String, data: Value) -> CommandRunResult {
    CommandRunResult {
        ok: true,
        text,
        data: Some(data),
        effect: CommandEffect::Applied,
        reason_code: None,
        stepup: None,
    }
}

/// A driver without temporary rights refuses the command; every other error
/// stays an error.
fn unsupported(error: HostError) -> Result<CommandRunResult, HostError> {
    match error {
        HostError::NotImplemented(_) => {
            Ok(refused_run(refusal_codes::NOT_AVAILABLE, TEXT_UNSUPPORTED))
        }
        error => Err(error),
    }
}

/// `raw` on one line, bounded and without invisible characters. A name of which
/// nothing is left stays visible, so that no list looks empty.
fn clean(raw: &str) -> String {
    let visible: String = raw
        .chars()
        .filter(|&ch| {
            !matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
                    | '\u{E0000}'..='\u{E007F}'
            )
        })
        .collect();
    let name = sanitize_notice(&visible, MAX_NAME_CHARS);
    if name.is_empty() && !raw.is_empty() {
        "?".to_owned()
    } else {
        name
    }
}

fn clean_all(names: &[String]) -> Vec<String> {
    names.iter().map(|name| clean(name)).collect()
}

impl RightGrants {
    fn cleaned(&self) -> Self {
        Self {
            rights: self
                .rights
                .iter()
                .map(|right| RightGrant {
                    id: clean(&right.id),
                    receiver: clean(&right.receiver),
                    receiver_role: clean(&right.receiver_role),
                    tools: clean_all(&right.tools),
                    permissions: clean_all(&right.permissions),
                    hosts: clean_all(&right.hosts),
                    targets: clean_all(&right.targets),
                    workers: clean_all(&right.workers),
                    uses_left: right.uses_left,
                    seconds_left: right.seconds_left,
                    in_transit: right.in_transit,
                })
                .collect(),
            requests: self
                .requests
                .iter()
                .map(|request| OpenRightRequest {
                    id: clean(&request.id),
                    session: clean(&request.session),
                    role: clean(&request.role),
                    asked: request.asked,
                    target: clean(&request.target),
                    tools: clean_all(&request.tools),
                    permissions: clean_all(&request.permissions),
                })
                .collect(),
        }
    }

    fn data(&self) -> Value {
        let rights: Vec<Value> = self
            .rights
            .iter()
            .map(|right| {
                json!({
                    "id": right.id,
                    "receiver": right.receiver,
                    "receiver_role": right.receiver_role,
                    "tools": right.tools,
                    "permissions": right.permissions,
                    "hosts": right.hosts,
                    "targets": right.targets,
                    "workers": right.workers,
                    "uses_left": right.uses_left,
                    "seconds_left": right.seconds_left,
                    "in_transit": right.in_transit,
                })
            })
            .collect();
        let requests: Vec<Value> = self
            .requests
            .iter()
            .map(|request| {
                json!({
                    "id": request.id,
                    "session": request.session,
                    "role": request.role,
                    "asked": request.asked,
                    "target": request.target,
                    "tools": request.tools,
                    "permissions": request.permissions,
                })
            })
            .collect();
        json!({ "v": 1, "loaded": true, "rights": rights, "requests": requests })
    }

    /// The same lines as the local `/agent grants` (`format_grants` in
    /// `harw-ops/src/agent.rs`). A copy, because this crate cannot depend on
    /// `harw-ops`.
    fn text(&self) -> String {
        if self.rights.is_empty() && self.requests.is_empty() {
            return "Keine befristeten Rechte und keine offenen Bitten.".to_owned();
        }
        let mut lines = Vec::new();
        let push = |lines: &mut Vec<String>, label: &str, value: String| {
            if !value.is_empty() {
                lines.push(format!("  {label}: {value}"));
            }
        };
        if !self.rights.is_empty() {
            lines.push(format!("{} befristete(s) Recht(e):", self.rights.len()));
        }
        for right in &self.rights {
            let transit = if right.in_transit {
                ", nur durchgereicht"
            } else {
                ""
            };
            lines.push(format!(
                "- {} für {} ({}){transit}",
                right.id, right.receiver_role, right.receiver
            ));
            let workers = if right.workers.is_empty() {
                "jeder, den er starten darf".to_owned()
            } else {
                right.workers.join(", ")
            };
            push(&mut lines, "Worker", workers);
            push(&mut lines, "neu erlaubte Worker", right.targets.join(", "));
            push(&mut lines, "Werkzeuge", right.tools.join(", "));
            push(&mut lines, "Rechte", right.permissions.join(", "));
            push(&mut lines, "Hosts", right.hosts.join(", "));
            let starts = right.uses_left.map_or_else(
                || "beliebig viele, bis der Lauf endet".to_owned(),
                |uses| uses.to_string(),
            );
            push(&mut lines, "übrige Starts", starts);
            let time = right.seconds_left.map_or_else(
                || "bis der Lauf endet".to_owned(),
                |seconds| format!("{} min", seconds.div_ceil(60)),
            );
            push(&mut lines, "übrige Zeit", time);
        }
        if !self.requests.is_empty() {
            lines.push(format!("{} offene Bitte(n):", self.requests.len()));
        }
        for request in &self.requests {
            let asked = if request.asked {
                "erbeten"
            } else {
                "nur vermerkt"
            };
            lines.push(format!(
                "- {} von {} ({}), {asked}",
                request.id, request.role, request.session
            ));
            push(&mut lines, "Ziel", request.target.clone());
            push(&mut lines, "Werkzeuge", request.tools.join(", "));
            push(&mut lines, "Rechte", request.permissions.join(", "));
        }
        lines.push("Beenden oder ablehnen: /agent revoke <id> [Begründung]".to_owned());
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use harw_protocol::SessionPort as _;
    use harw_protocol::session_wire::{CreateParams, HelloParams, SESSION_WIRE_MINOR};
    use harw_types::{PermissionTier, TenantId};

    use super::*;
    use crate::approvals::MemoryApprovals;
    use crate::driver::{
        CancelSignal, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver, TurnInput,
        TurnOutcome,
    };
    use crate::host::{HostConfig, SessionHost};
    use crate::identity::test_identity::scoped;
    use crate::replay::MemoryTranscripts;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    type Revoked = (SessionId, String, Option<String>);

    /// The methods every driver has to bring along; nothing here runs a turn.
    macro_rules! quiet_methods {
        () => {
            fn prepare_execution(
                &self,
                _: &SessionId,
                _: ExecutionAdmission,
            ) -> DriverFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn run_turn(
                &self,
                _: TurnInput,
                _: CancelSignal,
                _: Arc<dyn EventSink>,
            ) -> DriverFuture<'_, TurnOutcome> {
                Box::pin(async { Ok(TurnOutcome::Completed) })
            }

            fn resume_after_approval(
                &self,
                _: &SessionId,
                _: CancelSignal,
                _: Arc<dyn EventSink>,
            ) -> DriverFuture<'_, TurnOutcome> {
                Box::pin(async { Ok(TurnOutcome::Completed) })
            }

            fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn model_name(&self, _: &SessionId) -> Option<String> {
                None
            }
        };
    }

    /// A driver that has only the defaults of the trait.
    struct Older;

    impl TurnDriver for Older {
        quiet_methods!();
    }

    /// Answers with a scripted view and knows the right `right-1`.
    #[derive(Default)]
    struct Scripted {
        view: Option<RightGrants>,
        revoked: Mutex<Vec<Revoked>>,
    }

    impl TurnDriver for Scripted {
        quiet_methods!();

        fn right_grants(&self, _: &SessionId) -> Result<Option<RightGrants>, HostError> {
            Ok(self.view.clone())
        }

        fn revoke_right_grant(
            &self,
            session: &SessionId,
            right: &str,
            note: Option<&str>,
        ) -> Result<Option<usize>, HostError> {
            self.revoked
                .lock()
                .map_err(|_| HostError::Driver("poisoned".into()))?
                .push((session.clone(), right.to_owned(), note.map(str::to_owned)));
            Ok((right == "right-1").then_some(2))
        }
    }

    struct Fixture {
        _state: tempfile::TempDir,
        host: SessionHost,
        owner: HostConnection,
        session: SessionId,
        tenant: TenantId,
    }

    impl Fixture {
        async fn new(driver: Arc<dyn TurnDriver>) -> TestResult<Self> {
            let state = tempfile::tempdir()?;
            let host = SessionHost::open(
                HostConfig::new(state.path().to_path_buf()),
                driver,
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
            )?;
            let tenant = TenantId::try_from_str("tenant-a")?;
            let owner = connect(&host, PermissionTier::Maintainer, &tenant).await?;
            let session = owner.create(CreateParams::default()).await?.session_id;
            Ok(Self {
                _state: state,
                host,
                owner,
                session,
                tenant,
            })
        }

        async fn observer(&self) -> TestResult<HostConnection> {
            connect(&self.host, PermissionTier::Observer, &self.tenant).await
        }
    }

    async fn connect(
        host: &SessionHost,
        tier: PermissionTier,
        tenant: &TenantId,
    ) -> TestResult<HostConnection> {
        let connection = host.connect(scoped(1, tier, tenant))?;
        connection
            .hello(HelloParams {
                client_label: "rights test".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: Vec::new(),
                requested_caps: None,
            })
            .await?;
        Ok(connection)
    }

    fn right(role: &str) -> RightGrant {
        RightGrant {
            id: "right-1".into(),
            receiver: "child-1".into(),
            receiver_role: role.into(),
            tools: vec!["fs.write".into()],
            permissions: vec!["WriteWorkspace".into()],
            hosts: Vec::new(),
            targets: Vec::new(),
            workers: Vec::new(),
            uses_left: Some(3),
            seconds_left: Some(61),
            in_transit: false,
        }
    }

    fn scripted(rights: Vec<RightGrant>) -> Arc<Scripted> {
        Arc::new(Scripted {
            view: Some(RightGrants {
                rights,
                requests: vec![OpenRightRequest {
                    id: "request-2".into(),
                    session: "child-2".into(),
                    role: "lead".into(),
                    asked: true,
                    target: "coder".into(),
                    tools: Vec::new(),
                    permissions: vec!["ExecuteProcess".into()],
                }],
            }),
            revoked: Mutex::default(),
        })
    }

    fn revoked(driver: &Scripted) -> TestResult<Vec<Revoked>> {
        Ok(driver.revoked.lock().map_err(|_| "poisoned")?.clone())
    }

    fn data(result: &CommandRunResult) -> TestResult<&Value> {
        Ok(result.data.as_ref().ok_or("no data")?)
    }

    #[tokio::test]
    async fn an_observer_sees_the_rights_but_cannot_take_them_back() -> TestResult {
        let driver = scripted(vec![right("lead")]);
        let fx = Fixture::new(Arc::clone(&driver) as Arc<dyn TurnDriver>).await?;
        let observer = fx.observer().await?;

        let shown = observer.show_rights(&fx.session)?;
        assert!(shown.ok && shown.effect == CommandEffect::Applied);
        assert_eq!(
            shown.text.lines().collect::<Vec<_>>(),
            [
                "1 befristete(s) Recht(e):",
                "- right-1 für lead (child-1)",
                "  Worker: jeder, den er starten darf",
                "  Werkzeuge: fs.write",
                "  Rechte: WriteWorkspace",
                "  übrige Starts: 3",
                "  übrige Zeit: 2 min",
                "1 offene Bitte(n):",
                "- request-2 von lead (child-2), erbeten",
                "  Ziel: coder",
                "  Rechte: ExecuteProcess",
                "Beenden oder ablehnen: /agent revoke <id> [Begründung]",
            ]
        );
        let data = data(&shown)?;
        assert_eq!(data["v"], 1);
        assert_eq!(data["loaded"], true);
        assert_eq!(data["rights"][0]["uses_left"], 3);
        assert_eq!(data["requests"][0]["id"], "request-2");

        assert!(matches!(
            observer.revoke_right(&fx.session, "right-1", None),
            Err(HostError::Denied(_))
        ));
        assert!(revoked(&driver)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn control_takes_a_right_back_once_even_while_the_session_waits() -> TestResult {
        let driver = scripted(vec![right("lead")]);
        let fx = Fixture::new(Arc::clone(&driver) as Arc<dyn TurnDriver>).await?;
        fx.owner.host.slot(&fx.session)?.lock()?.parked = true;

        let ended = fx
            .owner
            .revoke_right(&fx.session, "right-1", Some("zu breit"))?;
        assert!(ended.ok && ended.effect == CommandEffect::Applied);
        assert_eq!(ended.text, "Beendet. Abgebrochene Worker: 2.");
        assert_eq!(data(&ended)?["cancelled"], 2);
        assert_eq!(
            revoked(&driver)?,
            [(
                fx.session.clone(),
                "right-1".to_owned(),
                Some("zu breit".to_owned())
            )]
        );

        let unknown = fx.owner.revoke_right(&fx.session, "right-77", None)?;
        assert!(!unknown.ok);
        assert_eq!(
            unknown.reason_code.as_deref(),
            Some(refusal_codes::OP_FAILED)
        );
        assert!(!unknown.text.contains("right-77"));
        Ok(())
    }

    #[tokio::test]
    async fn another_tenant_finds_no_session() -> TestResult {
        let driver = scripted(vec![right("lead")]);
        let fx = Fixture::new(Arc::clone(&driver) as Arc<dyn TurnDriver>).await?;
        let other = TenantId::try_from_str("tenant-b")?;
        let stranger = connect(&fx.host, PermissionTier::Maintainer, &other).await?;
        assert_eq!(stranger.show_rights(&fx.session), Err(HostError::NotFound));
        assert_eq!(
            stranger.revoke_right(&fx.session, "right-1", None),
            Err(HostError::NotFound)
        );
        assert!(revoked(&driver)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn not_loaded_is_not_the_same_as_none() -> TestResult {
        let fx = Fixture::new(Arc::new(Scripted::default())).await?;
        let away = fx.owner.show_rights(&fx.session)?;
        assert!(away.ok);
        assert_eq!(away.text, TEXT_NOT_LOADED);
        assert_eq!(data(&away)?["loaded"], false);

        let empty = Scripted {
            view: Some(RightGrants::default()),
            revoked: Mutex::default(),
        };
        let fx = Fixture::new(Arc::new(empty)).await?;
        let none = fx.owner.show_rights(&fx.session)?;
        assert_eq!(
            none.text,
            "Keine befristeten Rechte und keine offenen Bitten."
        );
        assert_eq!(data(&none)?["loaded"], true);
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_limit_lasts_until_the_run_ends_and_is_never_zero() -> TestResult {
        let mut open = right("lead");
        open.uses_left = None;
        open.seconds_left = None;
        let mut spent = right("lead");
        spent.uses_left = Some(0);
        spent.seconds_left = Some(0);
        let fx = Fixture::new(scripted(vec![open, spent])).await?;
        let shown = fx.owner.show_rights(&fx.session)?;
        assert!(shown.text.contains("übrige Zeit: bis der Lauf endet"));
        assert!(
            shown
                .text
                .contains("übrige Starts: beliebig viele, bis der Lauf endet")
        );
        let rights = &data(&shown)?["rights"];
        assert!(rights[0]["uses_left"].is_null() && rights[0]["seconds_left"].is_null());
        assert_eq!(rights[1]["uses_left"], 0);
        assert_eq!(rights[1]["seconds_left"], 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_name_cannot_make_a_line_of_its_own() -> TestResult {
        let mut forged = right("lead\n- right-9 für boss\u{1b}[2K\u{202e}x\u{200b}y");
        forged.workers = vec!["\u{2066}\u{2069}".into()];
        let fx = Fixture::new(scripted(vec![forged])).await?;
        let shown = fx.owner.show_rights(&fx.session)?;
        let mut lines = shown.text.lines();
        assert!(!lines.any(|line| line.starts_with("- right-9")));
        // A hidden worker name does not turn into "any worker".
        assert!(shown.text.contains("  Worker: ?"));
        let role = data(&shown)?["rights"][0]["receiver_role"]
            .as_str()
            .ok_or("no role")?;
        assert_eq!(role, "lead - right-9 für boss [2Kxy");
        assert_eq!(clean(&"é".repeat(500)).chars().count(), MAX_NAME_CHARS + 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_driver_without_temporary_rights_refuses_both() -> TestResult {
        let fx = Fixture::new(Arc::new(Older)).await?;
        for result in [
            fx.owner.show_rights(&fx.session)?,
            fx.owner.revoke_right(&fx.session, "right-1", None)?,
        ] {
            assert!(!result.ok && result.effect == CommandEffect::Refused);
            assert_eq!(
                result.reason_code.as_deref(),
                Some(refusal_codes::NOT_AVAILABLE)
            );
        }
        Ok(())
    }

    #[test]
    fn only_the_two_forms_become_actions() {
        let action = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            command_action(&args)
        };
        assert_eq!(action("grants"), Some(Ok(SessionAction::ShowRights)));
        assert_eq!(
            action("revoke right-1"),
            Some(Ok(SessionAction::RevokeRight {
                id: "right-1".into(),
                note: None,
            }))
        );
        assert_eq!(
            action("revoke right-1 zu  breit"),
            Some(Ok(SessionAction::RevokeRight {
                id: "right-1".into(),
                note: Some("zu breit".into()),
            }))
        );
        for line in ["grants private-word", "revoke"] {
            let Some(Err(text)) = action(line) else {
                panic!("accepted: {line}");
            };
            assert_eq!(text, USAGE);
        }
        for line in [
            "",
            "list",
            "stop child-1",
            "budget",
            "defs",
            "use x",
            "grant right-1",
            "Grants",
        ] {
            assert_eq!(action(line), None, "{line}");
        }
    }
}
