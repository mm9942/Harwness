//! `agents.graph` — Agenten und Jobs eines laufenden Chats für die Webseite.
//!
//! # Verantwortungsbereich
//! Diese Datei liest über den [`SessionHostLink`] die Chats des laufenden
//! Sitzungs-Hosts und, wenn einer genannt ist, dessen Graph. Der Host
//! entscheidet, was sichtbar ist; der Job-Speicher wird hier nie direkt
//! gelesen, weil das seine Prüfungen umginge.
//!
//! # Nur lesend
//! Die Operation trägt genau eine Fläche und die Stufe `observer`, weil auch
//! der Host dafür nur das Leserecht verlangt. Sie gibt kein Recht zum Stoppen
//! und kein Feld, das eines andeutet.
//!
//! # Warum `POST`
//! Der Aufruf ändert nichts, braucht aber die Kennung des Chats. Der
//! Web-Server reicht Operationen keine Query-Parameter durch, und der
//! Web-Client sendet nur bei `POST` einen Rumpf.
//!
//! # Antwortform
//! `{"host", "chats", "chats_truncated", "session", "graph"}`, als `data` und
//! als Text. `host` ist `running`, `no_host` oder `unsupported`. Ohne Host ist
//! `chats` `null`, nicht leer. `graph` ist das unveränderte JSON von
//! [`harw_protocol::agent_tree::AgentGraph`]: `jobs: null` heißt dort „nicht
//! bekannt" und nie „keine Jobs".
//!
//! # Fehlertypen
//! [`OpError::InvalidArguments`] für falsche Argumente und für einen Chat, den
//! der Host nicht kennt oder diesem Mandanten nicht zeigt (derselbe Text).
//! Alles andere ist [`OpError::NotAvailable`]. Ein fehlender Host ist kein
//! Fehler, sondern ein Zustand.

use std::sync::Arc;

use harw_macros::operation;
use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput};
use harw_protocol::agent_tree::MAX_GRAPH_REVISION_BYTES;
use harw_types::{IngressSurface, Principal, SessionId};
use harw_web::peer::PeerCredentials;
use harw_web::security::{HostAgents, HostChat, HostGraph, HostLinkError, SessionHostLink};
use serde_json::{Value, json};

/// Argumente von `agents.graph`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsGraphArgs {
    /// Der Chat, dessen Agenten und Jobs gelesen werden. Ohne ihn kommt nur
    /// die Liste der Chats.
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Revision, die der Aufrufer schon zeigt; nur mit `session`.
    #[serde(default)]
    pub after: Option<String>,
}

impl FromRawArgs for AgentsGraphArgs {
    /// Command-Tokens sind für diese Web-only-Fläche nicht vorgesehen.
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(OpError::InvalidArguments(
            "agents.graph erwartet JSON-Argumente, keine Befehlstokens".to_owned(),
        ))
    }
}

impl AgentsGraphArgs {
    fn validate(&self) -> Result<(), OpError> {
        let invalid = |text: &str| Err(OpError::InvalidArguments(text.to_owned()));
        match (&self.session, &self.after) {
            (Some(session), _) if session.as_str().trim().is_empty() => {
                invalid("Die Kennung des Chats ist leer.")
            }
            (None, Some(_)) => invalid("Eine Revision braucht einen Chat."),
            (_, Some(after)) if after.len() > MAX_GRAPH_REVISION_BYTES => {
                invalid("Die Revision ist zu lang.")
            }
            _ => Ok(()),
        }
    }
}

/// Der Sitzungs-Host für diesen Aufrufer.
///
/// # Errors
/// [`OpError::NotAvailable`] ohne Dienst, ohne authentifizierten Web-Peer oder
/// für eine UID, die die Verbindung nicht bedient.
fn session_host(ctx: &OpContext) -> Result<&Arc<dyn SessionHostLink>, OpError> {
    let link = ctx.service::<Arc<dyn SessionHostLink>>().ok_or_else(|| {
        OpError::NotAvailable("Dieser Server erreicht keinen Sitzungs-Host.".to_owned())
    })?;
    let web = ctx
        .service::<Principal>()
        .is_some_and(|principal| principal.surface() == IngressSurface::Web);
    let served = ctx
        .service::<PeerCredentials>()
        .is_some_and(|peer| link.serves(peer.uid));
    if web && served {
        Ok(link)
    } else {
        Err(OpError::NotAvailable(
            "Agenten laufender Chats sind für diesen Zugang nicht verfügbar.".to_owned(),
        ))
    }
}

fn chat_data(chat: &HostChat) -> Value {
    json!({
        "id": chat.id.as_str(),
        "title": chat.title,
        "state": chat.state,
        "updated_at": chat.updated_at.to_string(),
    })
}

/// Baut die Antwort; `None` heißt, dass kein Host läuft.
fn page(session: Option<&SessionId>, agents: Option<HostAgents>) -> Value {
    let session = session.map(SessionId::as_str);
    let Some(agents) = agents else {
        return json!({
            "host": "no_host",
            "chats": null,
            "chats_truncated": false,
            "session": session,
            "graph": null,
        });
    };
    let (host, graph) = match agents.graph {
        Some(HostGraph::Unsupported) => ("unsupported", None),
        Some(HostGraph::Graph(graph)) => ("running", Some(graph)),
        None => ("running", None),
    };
    json!({
        "host": host,
        "chats": agents.chats.iter().map(chat_data).collect::<Vec<_>>(),
        "chats_truncated": agents.chats_truncated,
        "session": session,
        "graph": graph,
    })
}

/// Liest die Chats des Sitzungs-Hosts und den Graph eines davon.
///
/// # Arguments
/// - `ctx` (`&OpContext`): muss `Arc<dyn SessionHostLink>`, einen
///   Web-`Principal` und `PeerCredentials` anbieten.
/// - `args` ([`AgentsGraphArgs`]): Chat und bekannte Revision.
///
/// # Returns
/// Die Seite aus der Moduldoku.
///
/// # Errors
/// Siehe Moduldoku, Abschnitt „Fehlertypen".
#[operation(
    name = "agents.graph",
    summary = "Zeigt Agenten und Jobs eines laufenden Chats. Nur lesend.",
    domain = "execution",
    permission = "observer",
    web(path = "/api/agents/graph", method = "post", approval = "none")
)]
async fn agents_graph(ctx: &OpContext, args: AgentsGraphArgs) -> Result<OpOutput, OpError> {
    args.validate()?;
    let link = session_host(ctx)?;
    let AgentsGraphArgs { session, after } = args;
    let agents = match link
        .agents(ctx.tenant().cloned(), session.clone(), after)
        .await
    {
        Ok(agents) => Some(agents),
        Err(HostLinkError::NoHost) => None,
        Err(error @ HostLinkError::NotFound) => {
            return Err(OpError::InvalidArguments(error.to_string()));
        }
        Err(error) => return Err(OpError::NotAvailable(error.to_string())),
    };
    let data = page(session.as_ref(), agents);
    Ok(OpOutput {
        text: data.to_string(),
        data: Some(data),
    })
}

#[cfg(test)]
mod tests {
    use super::{AgentsGraphArgs, agents_graph};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput, context::ServiceMap};
    use harw_protocol::agent_tree::MAX_GRAPH_REVISION_BYTES;
    use harw_types::{
        IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId, TenantId, TurnId,
        WorkspaceId,
    };
    use harw_web::peer::PeerCredentials;
    use harw_web::security::{
        HostAgents, HostAnswer, HostAnswerOutcome, HostChat, HostFuture, HostGraph, HostLinkError,
        HostPending, SessionHostLink,
    };
    use jiff::Timestamp;
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    type Asked = (Option<TenantId>, Option<SessionId>, Option<String>);

    /// Sitzungs-Host mit einer festen Antwort.
    struct FakeLink {
        agents: Result<HostAgents, HostLinkError>,
        asked: Mutex<Vec<Asked>>,
    }

    impl FakeLink {
        fn new(agents: Result<HostAgents, HostLinkError>) -> Arc<Self> {
            Arc::new(Self {
                agents,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<Asked> {
            self.asked
                .lock()
                .map(|asked| asked.clone())
                .unwrap_or_default()
        }
    }

    impl SessionHostLink for FakeLink {
        fn serves(&self, uid: u32) -> bool {
            uid == 1000
        }

        fn pending_approvals(&self, _tenant: Option<TenantId>) -> HostFuture<'_, HostPending> {
            Box::pin(std::future::ready(Err(HostLinkError::Unavailable)))
        }

        fn answer_approval(
            &self,
            _tenant: Option<TenantId>,
            _answer: HostAnswer,
        ) -> HostFuture<'_, HostAnswerOutcome> {
            Box::pin(std::future::ready(Err(HostLinkError::Refused)))
        }

        fn agents(
            &self,
            tenant: Option<TenantId>,
            session: Option<SessionId>,
            after: Option<String>,
        ) -> HostFuture<'_, HostAgents> {
            if let Ok(mut asked) = self.asked.lock() {
                asked.push((tenant, session, after));
            }
            Box::pin(std::future::ready(self.agents.clone()))
        }
    }

    fn one_chat(graph: Option<HostGraph>) -> Result<HostAgents, HostLinkError> {
        Ok(HostAgents {
            chats: vec![HostChat {
                id: SessionId::from_str("chat-1"),
                title: None,
                state: "running".to_owned(),
                updated_at: Timestamp::UNIX_EPOCH,
            }],
            chats_truncated: false,
            graph,
        })
    }

    fn asking(session: Option<&str>, after: Option<&str>) -> AgentsGraphArgs {
        AgentsGraphArgs {
            session: session.map(SessionId::from_str),
            after: after.map(str::to_owned),
        }
    }

    /// Web-Kontext eines Beobachters mit `uid` und dem Mandanten `tenant-a`.
    async fn run(
        link: Option<&Arc<FakeLink>>,
        uid: u32,
        surface: IngressSurface,
        args: AgentsGraphArgs,
    ) -> TestResult<Result<OpOutput, OpError>> {
        let root = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir_all(root.path().join("ws")).map_err(ctx("create workspace"))?;
        let tenant = TenantId::from_str("tenant-a");
        let workspace = WorkspaceId::from_str("ws");
        let registry = WorkspaceRegistry::build(
            root.path(),
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("build workspace registry"))?;
        let binding = registry
            .resolve(&tenant, &workspace)
            .map_err(ctx("resolve workspace binding"))?;
        let sandbox = SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let mut services = ServiceMap::new();
        services.insert(Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("uid:{uid}"),
            surface,
            PermissionTier::Observer,
        ));
        services.insert(PeerCredentials::new(1, uid, uid));
        if let Some(link) = link {
            services.insert(Arc::clone(link) as Arc<dyn SessionHostLink>);
        }
        let op_ctx =
            OpContext::new(SessionId::new(), TurnId::new(), sandbox, services).with_tenant(tenant);
        Ok(agents_graph(&op_ctx, args).await)
    }

    async fn read(link: &Arc<FakeLink>, args: AgentsGraphArgs) -> TestResult<Value> {
        let output = run(Some(link), 1000, IngressSurface::Web, args)
            .await?
            .map_err(ctx("agents.graph succeeds"))?;
        let data = output.data.ok_or(TestError::Missing("data"))?;
        let text: Value = serde_json::from_str(&output.text).map_err(ctx("text is JSON"))?;
        assert_eq!(text, data);
        Ok(data)
    }

    #[tokio::test]
    async fn invalid_arguments_never_reach_the_host() -> TestResult {
        assert!(AgentsGraphArgs::from_raw_args(&[]).is_err());
        assert!(serde_json::from_value::<AgentsGraphArgs>(json!({"stop": true})).is_err());
        assert!(serde_json::from_value::<AgentsGraphArgs>(json!({"session": " "})).is_err());
        let link = FakeLink::new(one_chat(None));
        let long = "r".repeat(MAX_GRAPH_REVISION_BYTES + 1);
        for args in [
            asking(Some(" "), None),
            asking(None, Some("rev")),
            asking(Some("chat-1"), Some(&long)),
        ] {
            let result = run(Some(&link), 1000, IngressSurface::Web, args).await?;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{result:?}"
            );
        }
        assert!(link.asked().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn only_a_served_web_peer_reaches_the_host() -> TestResult {
        let link = FakeLink::new(one_chat(None));
        for (link, uid, surface) in [
            (None, 1000, IngressSurface::Web),
            (Some(&link), 9999, IngressSurface::Web),
            (Some(&link), 1000, IngressSurface::Mcp),
        ] {
            let result = run(link, uid, surface, asking(None, None)).await?;
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{result:?}"
            );
        }
        assert!(link.asked().is_empty());
        Ok(())
    }

    /// Ohne Host sind die Chats unbekannt, nicht leer.
    #[tokio::test]
    async fn a_missing_host_is_a_state_and_not_an_empty_list() -> TestResult {
        let link = FakeLink::new(Err(HostLinkError::NoHost));
        let data = read(&link, asking(None, None)).await?;
        let expected = json!({
            "host": "no_host",
            "chats": null,
            "chats_truncated": false,
            "session": null,
            "graph": null,
        });
        assert_eq!(data, expected);
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_the_graph_still_shows_its_chats() -> TestResult {
        let link = FakeLink::new(one_chat(Some(HostGraph::Unsupported)));
        let data = read(&link, asking(Some("chat-1"), None)).await?;
        assert_eq!(data["host"], json!("unsupported"));
        assert_eq!(data["graph"], Value::Null);
        assert_eq!(
            data["chats"],
            json!([{
                "id": "chat-1",
                "title": null,
                "state": "running",
                "updated_at": "1970-01-01T00:00:00Z",
            }])
        );
        Ok(())
    }

    /// Der Graph geht unverändert durch; unbekannte Jobs bleiben `null`.
    #[tokio::test]
    async fn the_graph_passes_through_unchanged() -> TestResult {
        let graph = json!({"revision": "r1", "jobs": null, "later_field": [1, 2]});
        let link = FakeLink::new(one_chat(Some(HostGraph::Graph(graph.clone()))));
        let data = read(&link, asking(Some("chat-1"), Some("r0"))).await?;
        assert_eq!(data["host"], json!("running"));
        assert_eq!(data["session"], json!("chat-1"));
        assert_eq!(data["graph"], graph);
        assert_eq!(
            link.asked(),
            vec![(
                Some(TenantId::from_str("tenant-a")),
                Some(SessionId::from_str("chat-1")),
                Some("r0".to_owned()),
            )]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_chat_differs_from_a_host_without_an_answer() -> TestResult {
        let args = || asking(Some("chat-2"), None);
        let unknown = FakeLink::new(Err(HostLinkError::NotFound));
        let result = run(Some(&unknown), 1000, IngressSurface::Web, args()).await?;
        assert!(matches!(result, Err(OpError::InvalidArguments(_))));
        for error in [HostLinkError::Unavailable, HostLinkError::Refused] {
            let link = FakeLink::new(Err(error));
            let result = run(Some(&link), 1000, IngressSurface::Web, args()).await?;
            assert!(matches!(result, Err(OpError::NotAvailable(_))));
        }
        Ok(())
    }
}
