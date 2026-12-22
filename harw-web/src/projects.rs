//! Projekte und ihr Gedächtnis für die Webseite: Anfragen und Zugangsprüfung.
//!
//! # Verantwortungsbereich
//! Diese Datei trägt die Anfragen von `project.client` und entscheidet, ob ein
//! Aufruf überhaupt an den Sitzungs-Host gehen darf. Sie liest und sendet
//! selbst nichts. Die Verbindung zum Host, Vorschau und Bestätigung liegen
//! hinter [`BrowserProjects`] an der Kompositionsstelle
//! (`harw-cli/src/web/projects.rs`).
//!
//! # Warum ein Nachweis aus den Headern
//! Die Operation trägt keine Genehmigungsregel, weil der Server jede andere
//! mit `403` beantwortet. Ein Browser darf eine einfache `POST`-Anfrage auch
//! von einer fremden Seite senden. Erst `sec-fetch-site: same-origin` zusammen
//! mit `application/json` belegt die eigene Seite. Ohne [`ProjectsHttp::bind`]
//! lehnt [`ProjectsHttp::invoke`] alles ab.
//!
//! # Mandanten
//! Die Projektliste des Hosts nennt keinen Mandanten. Ein Aufrufer mit Mandant
//! ließe sich deshalb nicht prüfen und wird abgelehnt.
//!
//! # Zahlen
//! Revision und Freigabe-Epoche gehen als Dezimaltext über die Leitung: ein
//! `u64` passt nicht sicher in eine Zahl von JavaScript.

use std::sync::{Arc, OnceLock};

use harw_operations::{OpContext, OpError, operation::OpFuture};
use harw_types::{IngressSurface, PermissionTier, Principal};
use hyper::{
    HeaderMap,
    header::{CONTENT_TYPE, ORIGIN},
};
use serde::Deserialize;

use crate::PeerCredentials;

/// Name der Operation in `harw-ops`.
pub const OPERATION: &str = "project.client";

/// Eine Anfrage der Webseite. Kein Feld nennt einen Pfad, eine Identität, einen
/// persönlichen Assistenten oder das Zeichen, mit dem der Host nachfragt.
///
/// Ohne `Debug`, weil Namen und Schlüssel von Projekten darin stehen.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectRequest {
    /// Ob der laufende Host das anbietet. Die Antwort nennt keinen Namen.
    Support {},
    List {},
    Open {
        project: String,
    },
    /// Ohne `isolated` entsteht ein Projekt mit normalem Gedächtnis.
    PreviewCreate {
        name: String,
        #[serde(default)]
        isolated: Option<IsolatedMemory>,
    },
    PreviewUpdate {
        project: String,
        revision: String,
        change: MemoryChange,
    },
    PreviewRelink {
        project: String,
        revision: String,
        decision: FolderDecision,
    },
    /// `name` ist genau das, was der Besitzer getippt hat.
    PreviewDelete {
        project: String,
        revision: String,
        name: String,
        #[serde(default)]
        delete_chats: bool,
    },
    /// Sendet genau die gezeigte Vorschau, höchstens einmal.
    Confirm {
        review: String,
    },
    Discard {
        review: String,
    },
}

/// Schalter eines neuen, getrennten Gedächtnisses. Fehlt einer, ist er aus.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedMemory {
    #[serde(default)]
    pub read_general: bool,
    #[serde(default)]
    pub read_projects: bool,
    #[serde(default)]
    pub released: bool,
}

/// Gewünschte Änderungen. Was fehlt, bleibt, wie es ist.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryChange {
    #[serde(default)]
    pub read_general: Option<bool>,
    #[serde(default)]
    pub include_unknown_origin: Option<bool>,
    #[serde(default)]
    pub read_projects: Option<bool>,
    #[serde(default)]
    pub released: Option<bool>,
    /// Ersetzt die ganze Auswahl.
    #[serde(default)]
    pub sources: Option<Vec<SourcePin>>,
}

/// Ein freigegebenes Projekt samt der Epoche, die der Besitzer gesehen hat.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePin {
    pub id: String,
    pub epoch: String,
}

/// Antwort des Besitzers zu einem gesperrten Ordner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderDecision {
    Moved,
    PartOf,
    Separate,
}

/// Führt geprüfte Anfragen gegen den Sitzungs-Host aus.
///
/// # Concurrency
/// `Send + Sync`; Aufrufe dürfen nebenläufig sein.
pub trait BrowserProjects: Send + Sync {
    /// Ob Aufrufer dieser UID bedient werden: nur die UID des Servers selbst,
    /// weil der Host ihn für jeden Aufrufer als diese Identität führt.
    fn serves(&self, uid: u32) -> bool;

    fn execute(&self, request: ProjectRequest) -> OpFuture<'_>;
}

/// Zugang genau einer HTTP-Anfrage.
pub struct ProjectsHttp {
    host: Arc<dyn BrowserProjects>,
    bound: OnceLock<()>,
}

impl ProjectsHttp {
    #[must_use]
    pub fn new(host: Arc<dyn BrowserProjects>) -> Self {
        Self {
            host,
            bound: OnceLock::new(),
        }
    }

    /// Prüft den Nachweis der eigenen Seite und merkt ihn sich.
    ///
    /// # Returns
    /// `true` nur, wenn jeder verlangte Header genau einmal und mit genau dem
    /// erwarteten Wert dasteht.
    pub(crate) fn bind(&self, headers: &HeaderMap) -> bool {
        let same_page = single(headers, "sec-fetch-site") == Some("same-origin")
            && single(headers, CONTENT_TYPE.as_str()) == Some("application/json")
            && single(headers, ORIGIN.as_str()).is_some_and(|origin| origin != "null");
        same_page && self.bound.set(()).is_ok()
    }

    /// Reicht die Anfrage weiter, wenn der Aufrufer der Besitzer ist.
    ///
    /// # Errors
    /// Immer derselbe [`OpError::NotAvailable`], damit die Antwort nicht
    /// verrät, welche Bedingung fehlte.
    pub fn invoke<'a>(&'a self, ctx: &'a OpContext, request: ProjectRequest) -> OpFuture<'a> {
        if self.admits(ctx) {
            self.host.execute(request)
        } else {
            Box::pin(async { Err(OpError::NotAvailable("projects unavailable".into())) })
        }
    }

    fn admits(&self, ctx: &OpContext) -> bool {
        let owner = ctx.service::<Principal>().is_some_and(|principal| {
            principal.surface() == IngressSurface::Web && principal.tier() == PermissionTier::Owner
        });
        let served = ctx
            .service::<PeerCredentials>()
            .is_some_and(|peer| self.host.serves(peer.uid));
        self.bound.get().is_some() && owner && served && ctx.tenant().is_none()
    }
}

/// Der Wert eines Headers, der genau einmal dasteht.
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_operations::{OpOutput, context::ServiceMap};
    use harw_types::{PrincipalKind, SessionId, TenantId, TurnId, WorkspaceId};
    use hyper::header::HeaderValue;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{TestResult, ctx};

    const UID: u32 = 1000;

    /// Zählt, was den Host erreicht.
    #[derive(Default)]
    struct Counting(AtomicUsize);

    impl BrowserProjects for Counting {
        fn serves(&self, uid: u32) -> bool {
            uid == UID
        }

        fn execute(&self, _: ProjectRequest) -> OpFuture<'_> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(OpOutput::from("{}".to_owned())) })
        }
    }

    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("http://localhost:3000"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        headers
    }

    fn access() -> (Arc<Counting>, ProjectsHttp) {
        let host = Arc::new(Counting::default());
        let http = ProjectsHttp::new(Arc::clone(&host) as Arc<dyn BrowserProjects>);
        (host, http)
    }

    struct Caller {
        uid: u32,
        tier: PermissionTier,
        surface: IngressSurface,
        tenant: bool,
    }

    const OWNER: Caller = Caller {
        uid: UID,
        tier: PermissionTier::Owner,
        surface: IngressSurface::Web,
        tenant: false,
    };

    fn context(caller: &Caller) -> TestResult<(tempfile::TempDir, OpContext)> {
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
            format!("uid:{}", caller.uid),
            caller.surface,
            caller.tier,
        ));
        services.insert(PeerCredentials::new(1, caller.uid, caller.uid));
        let context = OpContext::new(SessionId::new(), TurnId::new(), sandbox, services);
        Ok((
            root,
            if caller.tenant {
                context.with_tenant(tenant)
            } else {
                context
            },
        ))
    }

    #[test]
    fn only_one_exact_same_origin_proof_binds() {
        assert!(access().1.bind(&headers()));
        for name in ["origin", "content-type", "sec-fetch-site"] {
            let mut missing = headers();
            missing.remove(name);
            assert!(!access().1.bind(&missing), "{name}");
            let mut twice = headers();
            if let Some(value) = twice.get(name).cloned() {
                twice.append(name, value);
            }
            assert!(!access().1.bind(&twice), "{name}");
        }
        for (name, value) in [
            ("origin", "null"),
            ("content-type", "text/plain"),
            ("content-type", "application/json; charset=utf-8"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-site", "none"),
        ] {
            let mut foreign = headers();
            foreign.insert(name, HeaderValue::from_static(value));
            assert!(!access().1.bind(&foreign), "{name}: {value}");
        }
    }

    #[tokio::test]
    async fn only_the_bound_owner_reaches_the_host() -> TestResult {
        let (host, http) = access();
        let (_root, owner) = context(&OWNER)?;
        assert!(matches!(
            http.invoke(&owner, ProjectRequest::List {}).await,
            Err(OpError::NotAvailable(text)) if text == "projects unavailable"
        ));

        assert!(http.bind(&headers()));
        for caller in [
            Caller {
                tier: PermissionTier::Operator,
                ..OWNER
            },
            Caller {
                tier: PermissionTier::Maintainer,
                ..OWNER
            },
            Caller {
                uid: UID + 1,
                ..OWNER
            },
            Caller {
                surface: IngressSurface::Cli,
                ..OWNER
            },
            Caller {
                tenant: true,
                ..OWNER
            },
        ] {
            let (_root, context) = context(&caller)?;
            assert!(matches!(
                http.invoke(&context, ProjectRequest::List {}).await,
                Err(OpError::NotAvailable(text)) if text == "projects unavailable"
            ));
        }
        assert_eq!(host.0.load(Ordering::SeqCst), 0);

        assert!(http.invoke(&owner, ProjectRequest::List {}).await.is_ok());
        assert_eq!(host.0.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn the_browser_cannot_add_fields_or_actions() {
        let read = |value: Value| serde_json::from_value::<ProjectRequest>(value);
        for known in [
            json!({"action":"support"}),
            json!({"action":"list"}),
            json!({"action":"open","project":"notes"}),
            json!({"action":"preview_create","name":"Notes"}),
            json!({"action":"preview_create","name":"Notes","isolated":{}}),
            json!({"action":"preview_update","project":"notes","revision":"3",
                   "change":{"released":false,"sources":[{"id":"a","epoch":"1"}]}}),
            json!({"action":"preview_relink","project":"notes","revision":"3","decision":"part_of"}),
            json!({"action":"preview_delete","project":"notes","revision":"3","name":"Notes"}),
            json!({"action":"confirm","review":"x"}),
            json!({"action":"discard","review":"x"}),
        ] {
            assert!(read(known.clone()).is_ok(), "{known}");
        }
        for refused in [
            json!({"action":"create","name":"Notes"}),
            json!({"action":"list","tenant":"other"}),
            json!({"action":"open","project":"notes","instance_id":"other"}),
            json!({"action":"preview_create","name":"Notes","path":"/srv"}),
            json!({"action":"preview_create","name":"Notes","isolated":{"include_unknown_origin":true}}),
            json!({"action":"preview_update","project":"notes","revision":3,"change":{}}),
            json!({"action":"preview_update","project":"notes","revision":"3","change":{"memory":"isolated"}}),
            json!({"action":"preview_update","project":"notes","revision":"3",
                   "change":{"sources":[{"id":"a","epoch":1}]}}),
            json!({"action":"preview_relink","project":"notes","revision":"3","decision":"convert"}),
            json!({"action":"confirm","review":"x","confirmation":"token"}),
        ] {
            assert!(read(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_missing_switch_is_off_and_a_missing_choice_is_normal() {
        let read = |value: Value| serde_json::from_value::<ProjectRequest>(value);
        assert!(matches!(
            read(json!({"action":"preview_create","name":"Notes"})),
            Ok(ProjectRequest::PreviewCreate { isolated: None, .. })
        ));
        assert!(matches!(
            read(json!({"action":"preview_create","name":"Notes","isolated":{}})),
            Ok(ProjectRequest::PreviewCreate {
                isolated: Some(IsolatedMemory {
                    read_general: false,
                    read_projects: false,
                    released: false,
                }),
                ..
            })
        ));
    }
}
