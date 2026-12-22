//! `approval.pending` / `approval.resolve` — die Bestätigungsfläche (Knoten
//! UI-06-Folgeknoten, A-APPR) über `harw-web` erreichbar machen.
//!
//! # Verantwortungsbereich
//! `harw_web::security` (siehe dortige Moduldoku) definiert die gesamte
//! Logik, die offene [`harw_session_store::approval::ApprovalRecord`]s
//! auflistet oder eine davon auflöst —
//! [`harw_web::security::list_pending_approvals`] und
//! [`harw_web::security::resolve_approval`]. Diese Datei macht sie über
//! `Surface::Web` erreichbar, ohne die Logik zu duplizieren, und formt das
//! Ergebnis als [`OpOutput`] (siehe „Antwortform").
//!
//! # Antwortform
//! `OpOutput::text` trägt dasselbe JSON wie `data`, weil der Web-Client nur
//! den Text erhält. Jede offene Anfrage ist der unveränderte Datensatz und,
//! falls gespeichert, zusätzlich der volle Fragetext als `summary`. Ein
//! fehlendes `summary` heißt „zu dieser Anfrage ist kein Fragetext
//! gespeichert", `summary: null` heißt „gespeichert, aber nicht lesbar". Aus
//! der Nutzlast geht nur dieser Text hinaus, nie Argumente oder Diffs. Die
//! Nutzlast wird erst nach Mandantenfilter und Kappung gelesen.
//!
//! # Warum `approval.resolve` selbst keine Bestätigung verlangt
//! `approval.resolve` **ändert** einen Zustand (ein `ApprovalRecord` wird
//! einmalig verbraucht) und trägt trotzdem `web(..., approval = "none")`.
//! Eine Operation, die eine menschliche Bestätigung *entgegennimmt*, kann
//! nicht selbst eine Bestätigung verlangen. Sie autorisiert dabei **nichts**:
//! [`harw_session_store::approval::ApprovalStore::resolve`] entscheidet über
//! Einmaligkeit, Actor-Bindung und TTL. Diese Datei ruft an keiner Stelle
//! `harw-dod-escalate` oder `harw-dod-warden` auf (Invariante S1).
//!
//! # Woher der `ApprovalActor` kommt (F-172, F-121)
//! Ausschließlich aus dem vertrauenswürdigen [`Principal`] des Aufrufers
//! (`Principal::actor_id`), den die Eingangsgrenze als Service in die
//! `ServiceMap` legt — für Web `harw-cli/src/web.rs::web_op_context`
//! (`services.insert(web_principal(peer.uid, tier))`). `OpContext` hat kein
//! eigenes `principal()`-Feld; der Service ist der einzige Zugriffsweg.
//! Für Web-Principals verlangt [`harw_web::security::ApprovalCaller::actor`]
//! zusätzlich die `SO_PEERCRED`-Peer-Credentials und die serverseitige
//! Genehmiger-Tabelle (`Arc<dyn ApprovalActorResolver>`), die denselben Actor
//! bestätigen müssen. Fehlt der Principal oder hat er keinen Actor, wird
//! fail-closed abgelehnt. [`ApprovalResolveArgs`] hat **kein** Actor- und
//! **kein** Zeitfeld.
//!
//! # Serveruhr (F-122)
//! `resolved_at` und die TTL stammen aus der Serveruhr: ein registrierter
//! `Arc<dyn Clock>`-Service (Tests: feste Uhr), sonst
//! [`harw_types::SystemClock`]. Ein vom Client mitgeschicktes `resolved_at`
//! wird nicht gelesen.
//!
//! # Warum `approval.pending` alle offenen Anfragen listet
//! `Surface::Web` trägt für `GET` weder Pfadparameter noch Rumpf.
//! `approval.pending` listet deshalb alle offenen, nicht abgelaufenen Anfragen
//! über [`harw_session_store::approval::ApprovalStore::pending_all`] (höchstens
//! [`PENDING_LIMIT`]) — kein eigener Verzeichnis-Scan in dieser Datei.
//!
//! # Mandanten-Sichtbarkeit
//! Jeder [`ApprovalRecord`] trägt optional den Mandanten der auslösenden
//! Sitzung (`ApprovalRecord::tenant`). Beide Operationen wenden die Regel
//! aus [`OpContext::tenant_admits`] an:
//! - Aufrufer ohne Mandanten-Scope sehen und entscheiden alles (bisheriges
//!   Verhalten, unverändert).
//! - Aufrufer mit Scope sehen in `approval.pending` nur Anfragen des eigenen
//!   Mandanten; Anfragen ohne Mandant (Altdatensätze) sind für sie
//!   unsichtbar (fail-closed). Gefiltert wird **vor** der Kappung auf
//!   [`PENDING_LIMIT`], damit fremde Anfragen eigene nicht verdrängen.
//! - `approval.resolve` auf eine fremde Anfrage liefert **denselben** Fehler
//!   wie eine unbekannte Anfrage (`ApprovalNotFound` → byte-gleiches
//!   [`OpError::InvalidArguments`]) — auch dann, wenn die fremde Anfrage
//!   bereits aufgelöst oder abgelaufen ist. Der Mandant eines Datensatzes ist
//!   nach `issue` unveränderlich (`create_new`, nie überschrieben); die
//!   Vorabprüfung vor `resolve` kann ihn daher nicht veralten lassen.
//!
//! # Selbstgenehmigung — offen
//! `ApprovalRecord::actor` ist der gebundene Beantworter, nicht der
//! Anfragende; ohne persistierten Anfragenden ist „Anfragender ≠ Beantworter"
//! nicht prüfbar (C-APPR-Folgearbeit, Ledger `W4a/A-APPR.md`). Wirksam ist
//! heute nur: Modell-/Kind-/Operations-Principals haben keinen Actor und
//! werden abgelehnt.
//!
//! # Nebenläufigkeit
//! Beide Op-Structs sind zustandslose Unit-Structs (`#[operation]`-generiert).
//! `ApprovalStore::resolve` serialisiert konkurrierende Auflösungen derselben
//! Sitzung über einen Datei-Lock; diese Datei hält selbst keinen Zustand.
//!
//! # Fehlertypen
//! Beide Operationen übersetzen [`SecurityError`] nach [`OpError`] (siehe
//! [`map_security_error`]); fehlende Services melden sie als
//! [`OpError::NotAvailable`].

use std::sync::Arc;

use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};
use harw_session_store::approval::{ApprovalRecord, ApprovalResolutionRecord, ApprovalStore};
use harw_session_store::error::SessionStoreError;
use harw_types::{Clock, ItemId, Principal, ReviewDecision, SessionId, SystemClock};
use harw_web::peer::PeerCredentials;
use harw_web::security::{
    ApprovalActorResolver, ApprovalCaller, SecurityError, list_pending_approvals, resolve_approval,
};

/// Höchstzahl der von `approval.pending` gelieferten Anfragen.
pub const PENDING_LIMIT: usize = 200;

/// Obergrenze des ungekappten Scans vor dem Mandantenfilter.
///
/// `ApprovalStore::pending_all` liest ohnehin jede offene Anfrage, bevor es
/// kappt; `usize::MAX` ändert den Aufwand nicht, verschiebt die Kappung aber
/// hinter den Filter.
const UNCAPPED_SCAN: usize = usize::MAX;

/// Übersetzt [`SecurityError`] nach [`OpError`].
///
/// # Description
/// Jede Identitätsablehnung (kein Actor, kein authentifizierter Web-Peer,
/// unbekannter Genehmiger, abweichende Identität, Actor-Mismatch im
/// Speicher) ist [`OpError::NotAvailable`]. „Falsch benannt, wiederholt oder
/// abgelaufen" (`ApprovalNotFound`, `ApprovalAlreadyResolved`,
/// `ApprovalExpired`) ist [`OpError::InvalidArguments`]. Alles andere ist
/// ein Laufzeitfehler des Speichers.
///
/// # Arguments
/// - `error` (`SecurityError`): der zu übersetzende Fehler.
///
/// # Returns
/// Der äquivalente [`OpError`].
fn map_security_error(error: SecurityError) -> OpError {
    match error {
        SecurityError::NoApproverActor { kind, surface } => OpError::NotAvailable(format!(
            "Aufrufer ({kind:?} über {surface:?}) darf keine Genehmigungsanfrage auflösen"
        )),
        SecurityError::UnauthenticatedWebPeer => OpError::NotAvailable(
            "keine authentifizierten Peer-Credentials oder keine Genehmiger-Tabelle im \
             Kontext — Web-Aufrufer kann nicht als Genehmiger bestätigt werden"
                .to_owned(),
        ),
        SecurityError::UnknownApprover { uid } => OpError::NotAvailable(format!(
            "Peer mit uid {uid} ist keinem Genehmiger zugeordnet"
        )),
        SecurityError::ApproverIdentityMismatch { uid } => OpError::NotAvailable(format!(
            "Peer mit uid {uid} entspricht nicht dem Genehmiger des Aufrufers"
        )),
        SecurityError::Store(SessionStoreError::ApprovalNotFound { session, request }) => {
            OpError::InvalidArguments(format!(
                "keine offene Genehmigungsanfrage '{request}' in Sitzung '{session}'"
            ))
        }
        SecurityError::Store(SessionStoreError::ApprovalAlreadyResolved { request }) => {
            OpError::InvalidArguments(format!(
                "Genehmigungsanfrage '{request}' wurde bereits aufgelöst"
            ))
        }
        SecurityError::Store(SessionStoreError::ApprovalExpired {
            request,
            expires_at,
            ..
        }) => OpError::InvalidArguments(format!(
            "Genehmigungsanfrage '{request}' ist seit {expires_at} abgelaufen"
        )),
        SecurityError::Store(SessionStoreError::ApprovalActorMismatch { request }) => {
            OpError::NotAvailable(format!("abweichender Genehmiger für Anfrage '{request}'"))
        }
        SecurityError::Store(other) => {
            OpError::Execution(format!("Genehmigungsspeicher-Fehler: {other}"))
        }
    }
}

/// Löst den registrierten [`ApprovalStore`] aus dem [`OpContext`] auf.
///
/// # Errors
/// [`OpError::NotAvailable`], wenn kein `Arc<ApprovalStore>` registriert ist.
fn approval_store(ctx: &OpContext) -> Result<Arc<ApprovalStore>, OpError> {
    ctx.service::<Arc<ApprovalStore>>()
        .map(Arc::clone)
        .ok_or_else(|| OpError::NotAvailable("kein Genehmigungsspeicher im Kontext".to_owned()))
}

/// Liefert die Serveruhr: registrierter `Arc<dyn Clock>`-Service oder
/// [`SystemClock`].
///
/// # Description
/// Beide Quellen sind serverseitig; ein Rückfall auf die Systemuhr ist daher
/// keine Abschwächung. Der Service existiert, damit Tests eine feste Uhr
/// injizieren können.
///
/// # Returns
/// Eine geteilte Uhr.
fn server_clock(ctx: &OpContext) -> Arc<dyn Clock> {
    match ctx.service::<Arc<dyn Clock>>() {
        Some(clock) => Arc::clone(clock),
        None => Arc::new(SystemClock),
    }
}

/// Baut die strukturierte Nutzlast einer Auflösung.
///
/// # Description
/// Felder `id` (Anfrage), `session`, `decision`, `resolved_at` (Serveruhr),
/// `actor` — jeweils in ihrer serde-Wire-Form (`snake_case`, RFC 3339).
///
/// # Errors
/// [`OpError::Execution`], wenn ein Feld nicht serialisierbar ist.
fn resolution_data(resolution: &ApprovalResolutionRecord) -> Result<serde_json::Value, OpError> {
    let encode = |error: serde_json::Error| {
        OpError::Execution(format!("Auflösung nicht serialisierbar: {error}"))
    };
    Ok(serde_json::json!({
        "id": resolution.request.as_str(),
        "session": resolution.session.as_str(),
        "decision": serde_json::to_value(resolution.decision).map_err(encode)?,
        "resolved_at": serde_json::to_value(resolution.resolved_at).map_err(encode)?,
        "actor": serde_json::to_value(&resolution.actor).map_err(encode)?,
    }))
}

/// Eine offene Anfrage, wie die Seite sie zeigt: der unveränderte Datensatz
/// und, falls gespeichert, der volle Fragetext als `summary`.
///
/// # Description
/// Ohne gespeicherte Nutzlast fehlt das Feld; `null` heißt, dass eine
/// Nutzlast da ist, ihr Text aber nicht lesbar ist. Argumente und andere
/// Teile der Nutzlast werden nie ausgegeben. Eine defekte Nutzlast bricht
/// die Liste nicht ab.
///
/// # Errors
/// [`OpError::Execution`], wenn der Datensatz nicht serialisierbar ist.
fn pending_data(
    store: &ApprovalStore,
    record: &ApprovalRecord,
) -> Result<serde_json::Value, OpError> {
    let mut item = serde_json::to_value(record)
        .map_err(|error| OpError::Execution(format!("Anfragen nicht serialisierbar: {error}")))?;
    let question = match store.payload(&record.session, &record.request) {
        Ok(None) => return Ok(item),
        Ok(Some(payload)) => payload
            .get("summary")
            .filter(|summary| summary.is_string())
            .filter(|_| {
                payload.get("id").and_then(serde_json::Value::as_str)
                    == Some(record.request.as_str())
            })
            .cloned()
            .unwrap_or_default(),
        Err(_) => {
            tracing::warn!(
                request = %record.request,
                "approval payload unreadable; question not shown"
            );
            serde_json::Value::Null
        }
    };
    if let Some(fields) = item.as_object_mut() {
        fields.insert("summary".to_owned(), question);
    }
    Ok(item)
}

/// Wache vor `approval.resolve` für mandantengebundene Aufrufer.
///
/// # Description
/// Ohne Mandanten-Scope ist das ein No-op (bisheriges Verhalten). Mit Scope
/// muss der ausstehende Datensatz lesbar sein und zum eigenen Mandanten
/// gehören; jeder andere Fall — fehlend, fremd, ohne Mandant, unlesbar —
/// liefert exakt den Fehler einer unbekannten Anfrage, damit ein fremder
/// Mandant weder Existenz noch Zustand (aufgelöst, abgelaufen, anderer
/// Genehmiger) einer Anfrage erfährt.
///
/// # Errors
/// Die [`map_security_error`]-Abbildung von
/// [`SessionStoreError::ApprovalNotFound`].
fn ensure_request_visible(
    ctx: &OpContext,
    store: &ApprovalStore,
    session: &SessionId,
    request: &ItemId,
) -> Result<(), OpError> {
    if ctx.tenant().is_none() {
        return Ok(());
    }
    let admitted = store
        .pending(session, request)
        .ok()
        .filter(|record| record.session == *session && record.request == *request)
        .is_some_and(|record| ctx.tenant_admits(record.tenant.as_ref()));
    if admitted {
        Ok(())
    } else {
        Err(map_security_error(SecurityError::Store(
            SessionStoreError::ApprovalNotFound {
                session: session.clone(),
                request: request.clone(),
            },
        )))
    }
}

/// Argument-Container für `approval.pending` — leer, weil die Fläche alle
/// offenen Anfragen listet (siehe Moduldoku).
#[derive(Default, serde::Deserialize, harw_macros::FromRawArgs)]
pub struct ApprovalPendingArgs {}

/// Listet alle offenen, nicht abgelaufenen Genehmigungsanfragen.
///
/// # Description
/// Reine Anzeige, keine Auflösung — ruft ausschließlich
/// [`list_pending_approvals`] (`ApprovalStore::pending_all`) mit
/// [`PENDING_LIMIT`] und der Serveruhr auf.
///
/// # Arguments
/// - `ctx` (`&OpContext`): muss `Arc<ApprovalStore>` als Service anbieten;
///   optional `Arc<dyn Clock>`.
/// - `_args` (`ApprovalPendingArgs`): leer.
///
/// # Returns
/// `OpOutput` mit `data = {"pending": [Anfrage…], "limit": PENDING_LIMIT}`
/// und demselben JSON als Text. Eine Anfrage ist ein `ApprovalRecord`, ggf.
/// mit `summary` (siehe [`pending_data`]).
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein Genehmigungsspeicher im Kontext.
/// - [`OpError::Execution`]: das Genehmigungsverzeichnis ist nicht lesbar.
///
/// # Examples
/// ```rust,no_run
/// // Aufruf erfolgt über Operation::run(); siehe Modultests.
/// ```
#[operation(
    name = "approval.pending",
    summary = "Listet alle offenen Genehmigungsanfragen. Autorisiert nichts.",
    domain = "execution",
    permission = "observer",
    web(path = "/api/approval-pending", method = "get", approval = "none")
)]
async fn approval_pending(
    ctx: &OpContext,
    _args: ApprovalPendingArgs,
) -> Result<OpOutput, OpError> {
    let store = approval_store(ctx)?;
    let clock = server_clock(ctx);
    let records: Vec<ApprovalRecord> = if ctx.tenant().is_none() {
        list_pending_approvals(&store, PENDING_LIMIT, clock.as_ref()).map_err(map_security_error)?
    } else {
        let mut visible: Vec<ApprovalRecord> =
            list_pending_approvals(&store, UNCAPPED_SCAN, clock.as_ref())
                .map_err(map_security_error)?
                .into_iter()
                .filter(|record| ctx.tenant_admits(record.tenant.as_ref()))
                .collect();
        visible.truncate(PENDING_LIMIT);
        visible
    };
    // Erst ab hier: nur die gefilterten, gekappten Anfragen.
    let pending = records
        .iter()
        .map(|record| pending_data(&store, record))
        .collect::<Result<Vec<_>, _>>()?;
    let data = serde_json::json!({
        "pending": pending,
        "limit": PENDING_LIMIT,
    });
    Ok(OpOutput {
        text: data.to_string(),
        data: Some(data),
    })
}

/// Argument-Container für `approval.resolve`.
///
/// # Beschreibung
/// Trägt **keinen** `actor`- und **keinen** Zeitparameter — der Actor kommt
/// aus dem Principal des Aufrufers, die Zeit aus der Serveruhr (siehe
/// Moduldoku). Unbekannte Felder (etwa ein altes `resolved_at`) werden von
/// serde ignoriert und nie gelesen.
#[derive(Debug, serde::Deserialize)]
pub struct ApprovalResolveArgs {
    /// Die betroffene Sitzung.
    pub session: SessionId,
    /// Die Kennung der aufzulösenden Genehmigungsanfrage.
    pub request: ItemId,
    /// Die menschliche Entscheidung.
    pub decision: ReviewDecision,
    /// Optionaler Freitextkommentar des Bedieners.
    #[serde(default)]
    pub comment: Option<String>,
}

impl Default for ApprovalResolveArgs {
    /// Sentinel-Default, das das `#[operation]`-Makro für den Fall
    /// `args.is_null()` benötigt. Leere IDs und `Rejected` fallen sofort als
    /// `ApprovalNotFound`/`UnsafeApprovalPath` auf, nie als stille Genehmigung.
    fn default() -> Self {
        Self {
            session: SessionId::from_str(String::new()),
            request: ItemId::from_str(String::new()),
            decision: ReviewDecision::Rejected,
            comment: None,
        }
    }
}

impl harw_operations::FromRawArgs for ApprovalResolveArgs {
    /// Command-Tokens sind für diese Web-only-Fläche nicht vorgesehen —
    /// jeder rohe Aufruf ist ungültig.
    fn from_raw_args(_tokens: &[String]) -> Result<Self, harw_operations::OpError> {
        Err(harw_operations::OpError::InvalidArguments(
            "approval.resolve erwartet JSON-Argumente, keine Befehlstokens".to_owned(),
        ))
    }
}

/// Löst eine offene Genehmigungsanfrage anhand einer menschlichen
/// Entscheidung auf.
///
/// # Description
/// Liest den [`Principal`] aus dem [`OpContext`] (Service), ergänzt für
/// Web-Aufrufer `PeerCredentials` und `Arc<dyn ApprovalActorResolver>`, und
/// ruft [`resolve_approval`] mit der Serveruhr auf. Der Actor entsteht nur in
/// [`ApprovalCaller::actor`]; ohne Actor wird abgelehnt.
///
/// # Arguments
/// - `ctx` (`&OpContext`): muss `Arc<ApprovalStore>` und `Principal`
///   anbieten; für Web-Principals zusätzlich `PeerCredentials` und
///   `Arc<dyn ApprovalActorResolver>`; optional `Arc<dyn Clock>`.
/// - `args` (`ApprovalResolveArgs`): Sitzung, Anfrage, Entscheidung,
///   optionaler Kommentar.
///
/// # Returns
/// `OpOutput` mit
/// `data = {"id", "session", "decision", "resolved_at", "actor"}` und
/// demselben JSON als Text.
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein Speicher/Principal im Kontext; Principal
///   ohne Actor; Web-Aufrufer ohne authentifizierten Peer, unbekannt oder mit
///   abweichender Identität; Actor passt nicht zur Anfrage.
/// - [`OpError::InvalidArguments`]: Anfrage unbekannt, bereits aufgelöst oder
///   abgelaufen.
/// - [`OpError::Execution`]: sonstiger Speicherfehler.
///
/// # Concurrency
/// Delegiert die Sperrung vollständig an `ApprovalStore::resolve`.
///
/// # Examples
/// ```rust,no_run
/// // Aufruf erfolgt über Operation::run(); siehe Modultests.
/// ```
#[operation(
    name = "approval.resolve",
    summary = "Löst eine offene Genehmigungsanfrage anhand einer menschlichen Entscheidung auf. Autorisiert selbst nichts.",
    domain = "execution",
    permission = "operator",
    web(path = "/api/approval-resolve", method = "post", approval = "none")
)]
async fn approval_resolve(ctx: &OpContext, args: ApprovalResolveArgs) -> Result<OpOutput, OpError> {
    let store = approval_store(ctx)?;
    ensure_request_visible(ctx, &store, &args.session, &args.request)?;
    let principal = ctx.service::<Principal>().ok_or_else(|| {
        OpError::NotAvailable(
            "kein Principal im Kontext — Aufrufer nicht identifizierbar, Freigabe abgelehnt"
                .to_owned(),
        )
    })?;
    let resolver = ctx.service::<Arc<dyn ApprovalActorResolver>>();
    let peer = ctx.service::<PeerCredentials>();
    let caller = match (peer, resolver) {
        (Some(peer), Some(resolver)) => {
            ApprovalCaller::new(principal).with_web_peer(peer, resolver.as_ref())
        }
        _ => ApprovalCaller::new(principal),
    };
    let clock = server_clock(ctx);

    let resolution = resolve_approval(
        &store,
        &caller,
        &args.session,
        &args.request,
        args.decision,
        args.comment,
        clock.as_ref(),
    )
    .map_err(map_security_error)?;

    let data = resolution_data(&resolution)?;
    Ok(OpOutput {
        text: data.to_string(),
        data: Some(data),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ApprovalPendingArgs, ApprovalResolveArgs, PENDING_LIMIT, approval_pending, approval_resolve,
    };
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_operations::{FromRawArgs, OpContext, OpError, context::ServiceMap};
    use harw_session_store::approval::{ApprovalRecord, ApprovalStore};
    use harw_types::{
        ApprovalActor, Clock, IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind,
        ReviewDecision, SessionId, TenantId, ToolCallId, TurnId, WorkspaceId,
    };
    use harw_web::peer::PeerCredentials;
    use harw_web::security::{ApprovalActorResolver, StaticUidApprovalActorMap};
    use jiff::{SignedDuration, Timestamp};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    const ISSUED_SECS: i64 = 1_700_000_000;
    const SECRET_ARGUMENT: &str = "argument-never-shown";

    // Feste Serveruhr, als `Arc<dyn Clock>`-Service injiziert.
    struct FixedClock(Timestamp);

    impl Clock for FixedClock {
        fn now(&self) -> Timestamp {
            self.0
        }
    }

    fn issued_at() -> Timestamp {
        Timestamp::constant(ISSUED_SECS, 0)
    }

    fn at_offset(offset: SignedDuration) -> TestResult<Timestamp> {
        // Testhilfe: 1.7e9 s plus Minuten liegt sicher im Wertebereich.
        issued_at()
            .checked_add(offset)
            .map_err(ctx("timestamp in range"))
    }

    fn unique_root(prefix: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()))
    }

    /// Dienste eines Test-`OpContext`; nur gesetzte Felder werden eingefügt.
    #[derive(Default)]
    struct Services {
        store: Option<Arc<ApprovalStore>>,
        principal: Option<Principal>,
        resolver: Option<Arc<dyn ApprovalActorResolver>>,
        peer: Option<PeerCredentials>,
        clock: Option<Timestamp>,
        tenant: Option<TenantId>,
    }

    fn test_context(services_in: Services) -> TestResult<(OpContext, PathBuf)> {
        let root = unique_root("harw-ops-approval-test");
        std::fs::create_dir_all(root.join("ws")).map_err(ctx("create test workspace"))?;
        let registry = WorkspaceRegistry::build(
            &root,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("test-tenant"),
                workspace: WorkspaceId::from_str("ws"),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("build workspace registry"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("test-tenant"),
                &WorkspaceId::from_str("ws"),
            )
            .map_err(ctx("resolve workspace binding"))?;
        let sandbox = SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let mut services = ServiceMap::new();
        if let Some(store) = services_in.store {
            services.insert(store);
        }
        if let Some(principal) = services_in.principal {
            services.insert(principal);
        }
        if let Some(resolver) = services_in.resolver {
            services.insert(resolver);
        }
        if let Some(peer) = services_in.peer {
            services.insert(peer);
        }
        if let Some(now) = services_in.clock {
            let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
            services.insert(clock);
        }
        let op_ctx = OpContext::new(SessionId::new(), TurnId::new(), sandbox, services);
        let op_ctx = match services_in.tenant {
            Some(tenant) => op_ctx.with_tenant(tenant),
            None => op_ctx,
        };
        Ok((op_ctx, root))
    }

    fn web_principal() -> Principal {
        Principal::trusted_ingress(
            PrincipalKind::Human,
            "uid:1000",
            IngressSurface::Web,
            PermissionTier::Owner,
        )
    }

    fn owner() -> ApprovalActor {
        ApprovalActor::Operator {
            id: "owner".to_owned(),
        }
    }

    fn issue_pending(
        store: &ApprovalStore,
        session: &str,
        request: &str,
        issued: Timestamp,
    ) -> TestResult {
        issue_pending_for(store, session, request, issued, None)
    }

    fn issue_pending_for(
        store: &ApprovalStore,
        session: &str,
        request: &str,
        issued: Timestamp,
        tenant: Option<&str>,
    ) -> TestResult {
        store
            .issue(&record_for(session, request, issued, tenant))
            .map_err(ctx("issue pending approval"))
    }

    fn record_for(
        session: &str,
        request: &str,
        issued: Timestamp,
        tenant: Option<&str>,
    ) -> ApprovalRecord {
        ApprovalRecord {
            request: ItemId::from_str(request),
            session: SessionId::from_str(session),
            call_id: ToolCallId::from_str("call-1"),
            actor: owner(),
            issued_at: issued,
            tenant: tenant.map(TenantId::from_str),
        }
    }

    /// Die Nutzlast eines Hosts: neben dem Fragetext auch Argumente.
    fn payload_for(request: &str, summary: &str) -> serde_json::Value {
        serde_json::json!({
            "id": request,
            "summary": summary,
            "kind": {
                "type": "dynamic_tool",
                "tool_name": "agent.grant",
                "arguments": {"note": SECRET_ARGUMENT},
            },
        })
    }

    /// Text und `data` einer Antwort sind dasselbe JSON.
    fn answer(output: harw_operations::OpOutput) -> TestResult<serde_json::Value> {
        let data = output
            .data
            .ok_or(TestError::Missing("structured payload"))?;
        let text: serde_json::Value =
            serde_json::from_str(&output.text).map_err(ctx("text is JSON"))?;
        assert_eq!(text, data);
        Ok(data)
    }

    /// Ruft `approval.pending` ohne Mandanten-Scope auf.
    async fn list_open(
        store: &Arc<ApprovalStore>,
        now: Timestamp,
    ) -> TestResult<Vec<serde_json::Value>> {
        let (op_ctx, ws_root) = test_context(Services {
            store: Some(Arc::clone(store)),
            clock: Some(now),
            ..Services::default()
        })?;
        let output = approval_pending(&op_ctx, ApprovalPendingArgs::default()).await;
        std::fs::remove_dir_all(ws_root).ok();
        let data = answer(output.map_err(ctx("list succeeds"))?)?;
        data["pending"]
            .as_array()
            .cloned()
            .ok_or(TestError::Missing("pending array"))
    }

    fn resolver_owner() -> Arc<dyn ApprovalActorResolver> {
        Arc::new(StaticUidApprovalActorMap::new(vec![(
            1000,
            "owner".to_owned(),
        )]))
    }

    fn approve_args(request: &str) -> ApprovalResolveArgs {
        ApprovalResolveArgs {
            session: SessionId::from_str("session-1"),
            request: ItemId::from_str(request),
            decision: ReviewDecision::Approved,
            comment: None,
        }
    }

    /// Voll verdrahteter Web-Kontext (Principal, Peer uid 1000, Resolver, Uhr).
    fn web_services(store: &Arc<ApprovalStore>, now: Timestamp) -> Services {
        Services {
            store: Some(Arc::clone(store)),
            principal: Some(web_principal()),
            resolver: Some(resolver_owner()),
            peer: Some(PeerCredentials::new(1, 1000, 1000)),
            clock: Some(now),
            tenant: None,
        }
    }

    fn cleanup(store_root: &Path, ws_root: PathBuf) {
        std::fs::remove_dir_all(store_root).ok();
        std::fs::remove_dir_all(ws_root).ok();
    }

    #[test]
    fn test_approval_pending_args_from_raw_args_ignores_tokens() {
        assert!(ApprovalPendingArgs::from_raw_args(&toks(&["ignored"])).is_ok());
    }

    #[test]
    fn test_approval_resolve_args_from_raw_args_is_rejected() -> TestResult {
        let result = ApprovalResolveArgs::from_raw_args(&toks(&[]));
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "from_raw_args must be rejected".to_owned(),
            ));
        };
        assert!(matches!(error, OpError::InvalidArguments(_)));
        Ok(())
    }

    /// Ein vom Client mitgeschicktes `resolved_at`/`actor` hat kein Zielfeld.
    #[test]
    fn test_approval_resolve_args_ignore_client_time_and_actor() -> TestResult {
        let json = serde_json::json!({
            "session": "session-1",
            "request": "approval-1",
            "decision": "approved",
            "resolved_at": "1970-01-01T00:00:00Z",
            "actor": {"kind": "operator", "id": "attacker"},
        });
        let args: ApprovalResolveArgs =
            serde_json::from_value(json).map_err(ctx("deserializes"))?;
        assert_eq!(args.session.as_str(), "session-1");
        assert_eq!(args.decision, ReviewDecision::Approved);
        assert!(!format!("{args:?}").contains("1970"));
        assert!(!format!("{args:?}").contains("attacker"));
        Ok(())
    }

    #[tokio::test]
    async fn test_approval_pending_without_store_returns_not_available() -> TestResult {
        let (ctx, root) = test_context(Services::default())?;
        let result = approval_pending(&ctx, ApprovalPendingArgs::default()).await;
        std::fs::remove_dir_all(root).ok();
        assert!(matches!(result, Err(OpError::NotAvailable(_))));
        Ok(())
    }

    #[tokio::test]
    async fn test_approval_pending_with_empty_store_reports_none_open() -> TestResult {
        let store_root = unique_root("harw-ops-approval-empty-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let (ctx, ws_root) = test_context(Services {
            store: Some(store),
            ..Services::default()
        })?;
        let output = approval_pending(&ctx, ApprovalPendingArgs::default())
            .await
            .map_err(crate::test_support::ctx("list succeeds on empty store"))?;
        cleanup(&store_root, ws_root);
        let data = answer(output)?;
        assert_eq!(data["pending"], serde_json::json!([]));
        assert_eq!(data["limit"], serde_json::json!(PENDING_LIMIT));
        Ok(())
    }

    /// `pending_all`-Ausgabe: sortiert nach `issued_at`, ohne abgelaufene und
    /// aufgelöste Anfragen, als `data.pending`.
    #[tokio::test]
    async fn test_approval_pending_lists_open_requests_from_pending_all() -> TestResult {
        let store_root = unique_root("harw-ops-approval-list-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let now = at_offset(SignedDuration::from_mins(40))?;
        issue_pending(&store, "session-1", "stale", issued_at())?;
        issue_pending(
            &store,
            "session-1",
            "later",
            at_offset(SignedDuration::from_mins(20))?,
        )?;
        issue_pending(
            &store,
            "session-2",
            "earlier",
            at_offset(SignedDuration::from_mins(15))?,
        )?;
        issue_pending(
            &store,
            "session-1",
            "done",
            at_offset(SignedDuration::from_mins(25))?,
        )?;

        let (resolve_ctx, ws_resolve) = test_context(web_services(&store, now))?;
        approval_resolve(&resolve_ctx, approve_args("done"))
            .await
            .map_err(crate::test_support::ctx("resolve 'done'"))?;

        let (ctx, ws_root) = test_context(Services {
            store: Some(Arc::clone(&store)),
            clock: Some(now),
            ..Services::default()
        })?;
        let output = approval_pending(&ctx, ApprovalPendingArgs::default())
            .await
            .map_err(crate::test_support::ctx("list succeeds"))?;
        std::fs::remove_dir_all(ws_resolve).ok();
        cleanup(&store_root, ws_root);

        assert!(!output.text.contains("stale"));
        let data = answer(output)?;
        let pending = data["pending"]
            .as_array()
            .ok_or(TestError::Missing("pending array"))?;
        assert_eq!(pending.len(), 2);
        let requests: Vec<&str> = pending
            .iter()
            .filter_map(|record| record["request"].as_str())
            .collect();
        assert_eq!(requests, vec!["earlier", "later"]);
        assert_eq!(pending[0]["session"], serde_json::json!("session-2"));
        assert_eq!(
            pending[0]["actor"],
            serde_json::json!({"kind": "operator", "id": "owner"})
        );
        Ok(())
    }

    /// Der gespeicherte Fragetext erscheint wörtlich, sonst nichts aus der
    /// Nutzlast; das Listen verändert den Speicher nicht.
    #[tokio::test]
    async fn test_approval_pending_shows_the_stored_question_in_full() -> TestResult {
        let store_root = unique_root("harw-ops-approval-question");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let question = format!(
            "tool 'agent.grant' requires approval; {}\n  zweite Zeile <b>\"x\"</b> ",
            "langer Grund ".repeat(60)
        );
        let record = record_for("session-1", "approval-1", issued_at(), None);
        let payload = payload_for("approval-1", &question);
        store
            .issue_with_payload(&record, &payload)
            .map_err(ctx("issue with payload"))?;

        let pending = list_open(&store, at_offset(SignedDuration::from_mins(1))?).await?;
        let record_after = store
            .pending(&record.session, &record.request)
            .map_err(ctx("record readable"))?;
        let payload_after = store
            .payload(&record.session, &record.request)
            .map_err(ctx("payload readable"))?;
        std::fs::remove_dir_all(&store_root).ok();

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["summary"].as_str(), Some(question.as_str()));
        assert!(pending[0].get("kind").is_none());
        assert!(pending[0].get("arguments").is_none());
        assert!(!pending[0].to_string().contains(SECRET_ARGUMENT));
        assert_eq!(record_after, record);
        assert_eq!(payload_after, Some(payload));
        Ok(())
    }

    /// Ohne Nutzlast fehlt `summary`; der Datensatz bleibt sichtbar.
    #[tokio::test]
    async fn test_approval_pending_without_payload_has_no_question_field() -> TestResult {
        let store_root = unique_root("harw-ops-approval-no-question");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;

        let pending = list_open(&store, at_offset(SignedDuration::from_mins(1))?).await?;
        std::fs::remove_dir_all(&store_root).ok();

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].get("summary"), None);
        assert_eq!(pending[0]["call_id"], serde_json::json!("call-1"));
        assert_eq!(pending[0]["session"], serde_json::json!("session-1"));
        Ok(())
    }

    /// Eine unbrauchbare Nutzlast ist `null`, nicht „kein Fragetext", und
    /// verdrängt weder ihre Zeile noch die Liste.
    #[tokio::test]
    async fn test_approval_pending_marks_an_unreadable_question_as_null() -> TestResult {
        let store_root = unique_root("harw-ops-approval-bad-question");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let mut numeric = payload_for("numeric", "x");
        numeric["summary"] = serde_json::json!(7);
        for (request, payload) in [
            ("foreign-id", payload_for("another", "fremder Text")),
            ("numeric", numeric),
            ("absent", serde_json::json!({"id": "absent"})),
            ("corrupt", payload_for("corrupt", "x")),
        ] {
            store
                .issue_with_payload(
                    &record_for("session-1", request, issued_at(), None),
                    &payload,
                )
                .map_err(ctx("issue with payload"))?;
        }
        std::fs::write(
            store_root
                .join("approvals")
                .join("session-1")
                .join("corrupt.payload.json"),
            "{",
        )
        .map_err(ctx("overwrite payload"))?;

        let pending = list_open(&store, at_offset(SignedDuration::from_mins(1))?).await?;
        std::fs::remove_dir_all(&store_root).ok();

        assert_eq!(pending.len(), 4);
        for item in &pending {
            assert_eq!(
                item.get("summary"),
                Some(&serde_json::Value::Null),
                "{item}"
            );
        }
        Ok(())
    }

    /// Weder Kennung noch Fragetext eines fremden Mandanten verlassen die
    /// Operation.
    #[tokio::test]
    async fn test_approval_pending_never_shows_a_foreign_question() -> TestResult {
        let store_root = unique_root("harw-ops-approval-foreign-question");
        let store = Arc::new(ApprovalStore::new(&store_root));
        for (session, request, tenant, question) in [
            ("session-a", "own", "tenant-a", "eigene Frage"),
            ("session-b", "foreign", "tenant-b", "geheime Frage"),
        ] {
            store
                .issue_with_payload(
                    &record_for(session, request, issued_at(), Some(tenant)),
                    &payload_for(request, question),
                )
                .map_err(ctx("issue with payload"))?;
        }
        let (scoped_ctx, ws_root) = test_context(Services {
            store: Some(Arc::clone(&store)),
            clock: Some(at_offset(SignedDuration::from_mins(1))?),
            tenant: Some(TenantId::from_str("tenant-a")),
            ..Services::default()
        })?;
        let output = approval_pending(&scoped_ctx, ApprovalPendingArgs::default()).await;
        cleanup(&store_root, ws_root);

        let data = answer(output.map_err(ctx("scoped list succeeds"))?)?;
        assert_eq!(
            data["pending"][0]["summary"],
            serde_json::json!("eigene Frage")
        );
        let shown = data.to_string();
        assert!(!shown.contains("foreign"));
        assert!(!shown.contains("geheime Frage"));
        Ok(())
    }

    /// Eine Hosted-Anfrage ist an den Genehmiger ihres Hosts gebunden; der
    /// Web-Genehmiger kann sie nicht beantworten und sie bleibt offen.
    #[tokio::test]
    async fn test_approval_resolve_refuses_a_hosted_request_of_another_approver() -> TestResult {
        let store_root = unique_root("harw-ops-approval-hosted");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let record = ApprovalRecord {
            actor: ApprovalActor::Operator {
                id: "uid:1000".to_owned(),
            },
            ..record_for("session-1", "approval-1", issued_at(), None)
        };
        store
            .issue_with_payload(&record, &payload_for("approval-1", "Frage"))
            .map_err(ctx("issue with payload"))?;
        store
            .mark_hosted_turn(&record.session, &record.request)
            .map_err(ctx("mark hosted turn"))?;
        let now = at_offset(SignedDuration::from_mins(1))?;
        let (web_ctx, ws_root) = test_context(web_services(&store, now))?;

        let result = approval_resolve(&web_ctx, approve_args("approval-1")).await;
        let resolution = store
            .resolution(&record.session, &record.request)
            .map_err(ctx("readable"))?;
        let pending = list_open(&store, now).await?;
        cleanup(&store_root, ws_root);

        assert!(matches!(result, Err(OpError::NotAvailable(_))));
        assert_eq!(resolution, None);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["request"], serde_json::json!("approval-1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_approval_resolve_without_approval_store_returns_not_available() -> TestResult {
        let (ctx, root) = test_context(Services::default())?;
        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        std::fs::remove_dir_all(root).ok();
        assert!(matches!(result, Err(OpError::NotAvailable(_))));
        Ok(())
    }

    /// Ohne Principal-Service gibt es keinen Actor — abgelehnt, Speicher
    /// unberührt, auch wenn Peer und Resolver vorhanden sind.
    #[tokio::test]
    async fn test_approval_resolve_without_principal_is_rejected() -> TestResult {
        let store_root = unique_root("harw-ops-approval-no-principal");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let mut services = web_services(&store, at_offset(SignedDuration::from_mins(1))?);
        services.principal = None;
        let (ctx, ws_root) = test_context(services)?;

        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        let resolution = store
            .resolution(
                &SessionId::from_str("session-1"),
                &ItemId::from_str("approval-1"),
            )
            .map_err(crate::test_support::ctx("readable"))?;
        cleanup(&store_root, ws_root);

        match result {
            Err(OpError::NotAvailable(message)) => assert!(message.contains("kein Principal")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable(kein Principal), got: {other:?}"
                )));
            }
        }
        assert_eq!(resolution, None);
        Ok(())
    }

    /// Ein Principal ohne `actor_id()` (Kind-Agent) wird abgelehnt.
    #[tokio::test]
    async fn test_approval_resolve_principal_without_actor_is_rejected() -> TestResult {
        let store_root = unique_root("harw-ops-approval-child-principal");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let mut services = web_services(&store, at_offset(SignedDuration::from_mins(1))?);
        services.principal = Some(web_principal().child_of("explorer"));
        let (ctx, ws_root) = test_context(services)?;

        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        let resolution = store
            .resolution(
                &SessionId::from_str("session-1"),
                &ItemId::from_str("approval-1"),
            )
            .map_err(crate::test_support::ctx("readable"))?;
        cleanup(&store_root, ws_root);

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("darf keine Genehmigungsanfrage auflösen"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable(no actor), got: {other:?}"
                )));
            }
        }
        assert_eq!(resolution, None);
        Ok(())
    }

    /// Web-Principal ohne `PeerCredentials` — kein authentifizierter Peer.
    #[tokio::test]
    async fn test_approval_resolve_web_principal_without_peer_credentials_is_rejected() -> TestResult
    {
        let store_root = unique_root("harw-ops-approval-no-peer-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let mut services = web_services(&store, at_offset(SignedDuration::from_mins(1))?);
        services.peer = None;
        let (ctx, ws_root) = test_context(services)?;

        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        cleanup(&store_root, ws_root);

        match result {
            Err(OpError::NotAvailable(message)) => assert!(message.contains("Peer-Credentials")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable mentioning Peer-Credentials, got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_approval_resolve_rejects_a_peer_unknown_to_the_resolver() -> TestResult {
        let store_root = unique_root("harw-ops-approval-unknown-peer-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let mut services = web_services(&store, at_offset(SignedDuration::from_mins(1))?);
        services.peer = Some(PeerCredentials::new(1, 9999, 9999));
        let (ctx, ws_root) = test_context(services)?;

        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        cleanup(&store_root, ws_root);

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("keinem Genehmiger zugeordnet"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable(unknown approver), got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    /// `resolved_at` stammt aus der injizierten Serveruhr; `data` trägt
    /// `id`, `session`, `decision`, `resolved_at`, `actor`.
    #[tokio::test]
    async fn test_approval_resolve_uses_server_clock_and_returns_json_data() -> TestResult {
        let store_root = unique_root("harw-ops-approval-resolve-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let now = at_offset(SignedDuration::from_mins(7))?;
        let (ctx, ws_root) = test_context(web_services(&store, now))?;

        let args = ApprovalResolveArgs {
            decision: ReviewDecision::ApprovedOnce,
            comment: Some("bounded exception".to_owned()),
            ..approve_args("approval-1")
        };
        let output = approval_resolve(&ctx, args)
            .await
            .map_err(crate::test_support::ctx(
                "resolution succeeds for the confirmed web approver",
            ))?;
        let durable = store
            .resolution(
                &SessionId::from_str("session-1"),
                &ItemId::from_str("approval-1"),
            )
            .map_err(crate::test_support::ctx("readable"))?
            .ok_or(TestError::Missing("durable resolution"))?;
        cleanup(&store_root, ws_root);

        assert!(output.text.contains("approval-1"));
        assert!(output.text.contains("approved_once"));
        assert!(output.text.contains("owner"));
        assert_eq!(durable.resolved_at, now);

        let data = answer(output)?;
        let expected = serde_json::json!({
            "id": "approval-1",
            "session": "session-1",
            "decision": "approved_once",
            "resolved_at": serde_json::to_value(now)
                .map_err(crate::test_support::ctx("timestamp serializes"))?,
            "actor": {"kind": "operator", "id": "owner"},
        });
        assert_eq!(data, expected);
        Ok(())
    }

    /// Abgelaufene Anfrage (Serveruhr ≥ `issued_at` + 30 min) → Fehler.
    #[tokio::test]
    async fn test_approval_resolve_expired_request_is_rejected() -> TestResult {
        let store_root = unique_root("harw-ops-approval-expired-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let (ctx, ws_root) = test_context(web_services(
            &store,
            at_offset(SignedDuration::from_mins(30))?,
        ))?;

        let result = approval_resolve(&ctx, approve_args("approval-1")).await;
        let resolution = store
            .resolution(
                &SessionId::from_str("session-1"),
                &ItemId::from_str("approval-1"),
            )
            .map_err(crate::test_support::ctx("readable"))?;
        cleanup(&store_root, ws_root);

        match result {
            Err(OpError::InvalidArguments(message)) => assert!(message.contains("abgelaufen")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected InvalidArguments(abgelaufen), got: {other:?}"
                )));
            }
        }
        assert_eq!(resolution, None);
        Ok(())
    }

    /// Eine zweite Bestätigung derselben Anfrage wird abgewiesen, nicht
    /// überschrieben.
    #[tokio::test]
    async fn test_approval_resolve_rejects_a_second_confirmation_of_the_same_request() -> TestResult
    {
        let store_root = unique_root("harw-ops-approval-twice-store");
        let store = Arc::new(ApprovalStore::new(&store_root));
        issue_pending(&store, "session-1", "approval-1", issued_at())?;
        let now = at_offset(SignedDuration::from_mins(1))?;

        let (ctx_first, ws_root_first) = test_context(web_services(&store, now))?;
        approval_resolve(&ctx_first, approve_args("approval-1"))
            .await
            .map_err(crate::test_support::ctx("first resolution succeeds"))?;

        let (ctx_second, ws_root_second) = test_context(web_services(&store, now))?;
        let result = approval_resolve(
            &ctx_second,
            ApprovalResolveArgs {
                decision: ReviewDecision::Rejected,
                ..approve_args("approval-1")
            },
        )
        .await;

        std::fs::remove_dir_all(ws_root_first).ok();
        cleanup(&store_root, ws_root_second);

        let Err(replay) = result else {
            return Err(TestError::Unexpected(
                "a second confirmation must be rejected".to_owned(),
            ));
        };
        match replay {
            OpError::InvalidArguments(message) => assert!(message.contains("bereits aufgelöst")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected InvalidArguments(bereits aufgelöst), got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    /// Ein Aufrufer mit Mandanten-Scope sieht nur Anfragen seines Mandanten;
    /// fremde und mandantenlose (Alt-)Anfragen fehlen. Ein Aufrufer ohne
    /// Scope sieht weiterhin alles.
    #[tokio::test]
    async fn test_approval_pending_scoped_caller_sees_only_own_tenant() -> TestResult {
        let store_root = unique_root("harw-ops-approval-tenant-list");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let now = at_offset(SignedDuration::from_mins(5))?;
        issue_pending_for(&store, "session-a", "own", issued_at(), Some("tenant-a"))?;
        issue_pending_for(
            &store,
            "session-b",
            "foreign",
            issued_at(),
            Some("tenant-b"),
        )?;
        issue_pending(&store, "session-c", "legacy", issued_at())?;

        let (scoped_ctx, ws_scoped) = test_context(Services {
            store: Some(Arc::clone(&store)),
            clock: Some(now),
            tenant: Some(TenantId::from_str("tenant-a")),
            ..Services::default()
        })?;
        let scoped = approval_pending(&scoped_ctx, ApprovalPendingArgs::default())
            .await
            .map_err(crate::test_support::ctx("scoped list succeeds"))?;
        let (open_ctx, ws_open) = test_context(Services {
            store: Some(Arc::clone(&store)),
            clock: Some(now),
            ..Services::default()
        })?;
        let unscoped = approval_pending(&open_ctx, ApprovalPendingArgs::default())
            .await
            .map_err(crate::test_support::ctx("unscoped list succeeds"))?;
        std::fs::remove_dir_all(ws_scoped).ok();
        cleanup(&store_root, ws_open);

        let requests = |output: &harw_operations::OpOutput| -> TestResult<Vec<String>> {
            let data = output
                .data
                .as_ref()
                .ok_or(TestError::Missing("structured payload"))?;
            let pending = data["pending"]
                .as_array()
                .ok_or(TestError::Missing("pending array"))?;
            let mut ids: Vec<String> = pending
                .iter()
                .filter_map(|record| record["request"].as_str().map(str::to_owned))
                .collect();
            ids.sort();
            Ok(ids)
        };
        assert_eq!(requests(&scoped)?, vec!["own".to_owned()]);
        assert!(!scoped.text.contains("foreign"));
        assert!(!scoped.text.contains("legacy"));
        let scoped_data = scoped
            .data
            .as_ref()
            .ok_or(TestError::Missing("structured payload"))?;
        assert_eq!(
            scoped_data["pending"][0]["tenant"],
            serde_json::json!("tenant-a")
        );
        assert_eq!(
            requests(&unscoped)?,
            vec!["foreign".to_owned(), "legacy".to_owned(), "own".to_owned()]
        );
        Ok(())
    }

    /// `approval.resolve` auf eine fremde Anfrage ist vom Fall „gibt es
    /// nicht" nicht unterscheidbar — auch wenn die fremde Anfrage bereits
    /// aufgelöst ist — und lässt den Speicher unberührt. Die eigene Anfrage
    /// ist weiterhin auflösbar.
    #[tokio::test]
    async fn test_approval_resolve_foreign_tenant_is_indistinguishable_from_missing() -> TestResult
    {
        let store_root = unique_root("harw-ops-approval-tenant-resolve");
        let store = Arc::new(ApprovalStore::new(&store_root));
        let now = at_offset(SignedDuration::from_mins(1))?;
        issue_pending_for(
            &store,
            "session-1",
            "foreign",
            issued_at(),
            Some("tenant-b"),
        )?;
        issue_pending_for(
            &store,
            "session-1",
            "foreign-done",
            issued_at(),
            Some("tenant-b"),
        )?;
        issue_pending_for(&store, "session-1", "own", issued_at(), Some("tenant-a"))?;

        // Die zweite fremde Anfrage ist bereits (von ihrem Mandanten) entschieden.
        let (b_ctx, ws_b) = test_context(Services {
            tenant: Some(TenantId::from_str("tenant-b")),
            ..web_services(&store, now)
        })?;
        approval_resolve(&b_ctx, approve_args("foreign-done"))
            .await
            .map_err(crate::test_support::ctx(
                "tenant-b resolves its own request",
            ))?;

        let scoped = |store: &Arc<ApprovalStore>| Services {
            tenant: Some(TenantId::from_str("tenant-a")),
            ..web_services(store, now)
        };
        let (ctx_missing, ws_missing) = test_context(scoped(&store))?;
        let missing = approval_resolve(&ctx_missing, approve_args("absent")).await;
        let (ctx_foreign, ws_foreign) = test_context(scoped(&store))?;
        let foreign = approval_resolve(&ctx_foreign, approve_args("foreign")).await;
        let (ctx_done, ws_done) = test_context(scoped(&store))?;
        let foreign_done = approval_resolve(&ctx_done, approve_args("foreign-done")).await;
        let (ctx_own, ws_own) = test_context(scoped(&store))?;
        let own = approval_resolve(&ctx_own, approve_args("own")).await;
        let foreign_after = store
            .resolution(
                &SessionId::from_str("session-1"),
                &ItemId::from_str("foreign"),
            )
            .map_err(crate::test_support::ctx("readable"))?;
        for ws in [ws_b, ws_missing, ws_foreign, ws_done] {
            std::fs::remove_dir_all(ws).ok();
        }
        cleanup(&store_root, ws_own);

        let message = |result: Result<harw_operations::OpOutput, OpError>,
                       label: &str|
         -> TestResult<String> {
            match result {
                Err(OpError::InvalidArguments(message)) => Ok(message),
                other => Err(TestError::Unexpected(format!(
                    "{label}: expected InvalidArguments(not found), got: {other:?}"
                ))),
            }
        };
        let missing = message(missing, "missing")?;
        assert!(missing.contains("keine offene Genehmigungsanfrage"));
        let rename = |text: String, from: &str| text.replace(from, "absent");
        assert_eq!(rename(message(foreign, "foreign")?, "foreign"), missing);
        assert_eq!(
            rename(message(foreign_done, "foreign-done")?, "foreign-done"),
            missing
        );
        assert_eq!(foreign_after, None);
        own.map_err(crate::test_support::ctx("own tenant request resolves"))?;
        Ok(())
    }
}
