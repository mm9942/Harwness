//! Die Freigabekette eines montierten Laufs (`ApprovalChain`).
//!
//! # Verantwortlichkeit
//! Dieses Modul besitzt genau eine Sache: **welche** [`ApprovalHandler`] ein
//! Einstieg in **welcher Reihenfolge** registriert und was ein Kind davon
//! erbt. Es entscheidet keinen einzelnen Aufruf — das tun die Handler selbst,
//! aggregiert von `harw_core::turn_loop::check_approval` (`Deny` > `AskUser` >
//! `Allow`, Welle W1-05).
//!
//! # Schlüsseltypen
//! - [`ApprovalChain`] — die Kette samt ihrer [`ApprovalModeCell`].
//!
//! # Warum es diesen Typ gibt
//! Vor dieser Welle baute ausschließlich `harw-cli` eine
//! [`ConfigApprovalPolicy`], und zwar **nur** innerhalb des
//! `PlanningStartup` — also nur, wenn `[tools.plan].enabled = true` war
//! (Befunde G-010/F-154). Wer `[policy].require_approval_for` setzte, aber
//! das Plan-Werkzeug nicht einschaltete, bekam seine Pflichtliste schlicht
//! nicht: eine Konfiguration, die mehr Rückfragen anordnet, blieb wirkungslos.
//! [`ApprovalChain::for_root`] koppelt die Politik deshalb ausschließlich an
//! die Liste selbst.
//!
//! Der zweite Befund (F-018) betrifft die Kinder: eine Kind-Sitzung montierte
//! ihre Registry aus den Voreinstellungen und sah die Config-Politik des
//! Wurzelprozesses nie. Ein Fan-out konnte damit tun, was dem Elternteil
//! ausdrücklich unter Vorbehalt stand. [`ApprovalChain::for_child`] gibt die
//! Config-Politik deshalb unverändert weiter; den Freigabemodus übernimmt das
//! Kind live von der Elternkette — seit der Nutzerentscheidung 2026-09-24
//! **ungedeckelt**, also auch [`ApprovalMode::FullAccess`]: „Full Access"
//! heißt „keine Bestätigung", und ein Kind, das weiter fragte, holte genau
//! die Dialoge über das Kind-Relais zurück, die die Nutzerin abgeschaltet
//! hat.
//!
//! Seit PL-100 Phase 4 (Bedrohung B22, Entscheidung O1) hängt jede Kette —
//! Wurzel wie Kind — zuletzt eine [`DodTaintPolicy`] über ihrer eigenen
//! Modus-Zelle an: nach einer DoD-Abfrage im Turn fragen Eingriffswerkzeuge
//! nach, außer unter [`ApprovalMode::FullAccess`]. Der modusblinde Rückfall
//! des Turn-Loops (`DodTaintPolicy::fallback_applies`) greift damit in
//! keiner montierten Kette.
//!
//! # Nebenläufigkeit
//! [`ApprovalChain`] hält nur `Arc`-Zeiger und eine [`ApprovalModeCell`];
//! Klonen kopiert keine Innereien. Alle Handler sind `Send + Sync`.
//!
//! # Fehler
//! Das Modul erzeugt keine Fehler: eine Kette lässt sich aus jeder
//! Konfiguration bilden, auch aus der leeren.

use std::sync::Arc;

use harw_config::ResolvedConfig;
use harw_core::ConfigApprovalPolicy;
use harw_core::policy::DodTaintPolicy;
use harw_extension_api::allow_rules::{AllowRuleSet, RuleDecision};
use harw_extension_api::approval_mode::{ApprovalMode, ApprovalModeCell};
use harw_extension_api::contributors::ApprovalHandlerKind;
use harw_extension_api::{
    ApprovalDecision, ApprovalHandler, ExtFuture, ExtensionRegistry, ExtensionRegistryBuilder,
    ToolCall,
};
use harw_registry_defaults::DefaultApprovalPolicy;

use crate::auto_classifier::AutoModeHandle;
use crate::spec::AskResolution;

/// Stabiler Kurzname der Konfigurationspolitik in [`ApprovalChain::snapshot`].
///
/// `ConfigApprovalPolicy` überschreibt `ApprovalHandler::label` selbst nicht
/// (sie meldete `"unnamed"`/[`ApprovalHandlerKind::Other`]). Die Kette weiß
/// aber, welchen Handler sie an welche Stelle gesetzt hat, und benennt ihn
/// deshalb hier — ohne fremden Code zu ändern.
pub const CONFIG_POLICY_LABEL: &str = "config-policy";

/// Stabiler Kurzname der eingebauten Standardpolitik.
pub const DEFAULT_POLICY_LABEL: &str = "default-policy";

/// Löst `AskUser` deterministisch auf, wo niemand antworten kann.
///
/// # Warum es diesen Handler gibt
/// [`crate::spec::EntryProfile::ask`] deklarierte bis W2c nur, *wie* eine
/// Rückfrage ohne anwesende Person enden soll — durchgesetzt hat es niemand
/// (Befund Z2c-02). Ein Einstieg mit [`AskResolution::Fail`] montierte
/// dieselbe Kette wie die TUI: ein `AskUser` blieb einfach stehen, und wer
/// dem Lauf einen Responder mitgab, bekam eine Rückfragefläche, die die
/// Vertragstabelle ihm verweigert.
///
/// # Entscheidung
/// Der Handler beantwortet **nur** die Aufrufe mit [`ApprovalDecision::Deny`],
/// bei denen die übrige Kette dieses Laufs `AskUser` liefern würde; alle
/// anderen lässt er mit [`ApprovalDecision::Allow`] unberührt. Das ist
/// notwendig: `check_approval` aggregiert `Deny` > `AskUser` > `Allow` über
/// **alle** Handler (`harw-core/src/turn_loop.rs:490-509`), ein pauschales
/// `Deny` würde also jeden einzelnen Werkzeugaufruf ablehnen, nicht nur die
/// rückfragepflichtigen.
///
/// Die Vorhersage ist keine zweite Politik, sondern dieselbe Rechnung aus
/// denselben Quellen:
/// - [`ConfigApprovalPolicy::requires_approval`] (`harw-core/src/policy.rs:34`)
///   auf **derselben** `Arc`-Instanz, die auch in der Kette steht;
/// - [`DefaultApprovalPolicy::requires_explicit_approval`]
///   (`harw-registry-defaults/src/lib.rs:208`) unter dem Modus **derselben**
///   [`ApprovalModeCell`] (`harw-registry-defaults/src/lib.rs:213-234`).
///
/// Beide sind `pub` und reine Prädikate; es wird kein fremder `review`
/// aufgerufen, also auch keine zweite `ItemId` vergeben — die Invariante
/// „ein Handler wird je Aufruf höchstens einmal befragt" bleibt unberührt.
///
/// # Abgrenzung zu W4a
/// Der Unterschied zwischen [`AskResolution::RejectTurn`],
/// [`AskResolution::BlockJob`] und [`AskResolution::Fail`] ist eine Aussage
/// über den **Turn-Loop** (Turn abbrechen, Job anhalten, Lauf beenden) und
/// gehört dorthin (Welle W4a). Hier unterscheidet sie nur die Begründung und
/// das Label; die Wirkung auf den einzelnen Aufruf ist in allen drei Fällen
/// dieselbe und fail-closed: nicht ausführen.
pub struct AskResolutionPolicy {
    /// Die Auflösung des Einstiegs; bestimmt Label und Begründung.
    resolution: AskResolution,
    /// Dieselbe Zelle, aus der die [`DefaultApprovalPolicy`] dieses Laufs liest.
    mode: ApprovalModeCell,
    /// Dieselbe Config-Politik, die in der Kette steht; `None` bei leerer Liste.
    config: Option<Arc<ConfigApprovalPolicy>>,
    /// Dieselbe [`AllowRuleSet`], die auch die [`DefaultApprovalPolicy`] dieser
    /// Kette befragt (Contract §2/§4) — ohne sie würde die Vorhersage eine
    /// Allow-Regel als Rückfrage missdeuten und eine Deny-Regel übersehen.
    rules: AllowRuleSet,
}

impl std::fmt::Debug for AskResolutionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskResolutionPolicy")
            .field("resolution", &self.resolution)
            .field("mode", &self.mode.get())
            .field("config", &self.config.is_some())
            .finish()
    }
}

impl AskResolutionPolicy {
    /// Baut die Politik für einen Einstieg — oder keine.
    ///
    /// # Rückgabe
    /// `None` für [`AskResolution::Interactive`]: dort gibt es eine anwesende
    /// Person, und genau deren Responder beantwortet die Rückfrage.
    #[must_use]
    fn new(
        resolution: AskResolution,
        mode: ApprovalModeCell,
        config: Option<Arc<ConfigApprovalPolicy>>,
        rules: AllowRuleSet,
    ) -> Option<Self> {
        match resolution {
            AskResolution::Interactive => None,
            AskResolution::RejectTurn | AskResolution::BlockJob | AskResolution::Fail => {
                Some(Self {
                    resolution,
                    mode,
                    config,
                    rules,
                })
            }
        }
    }

    /// Die Auflösung, die dieser Handler durchsetzt.
    #[must_use]
    pub const fn resolution(&self) -> AskResolution {
        self.resolution
    }

    /// Der stabile Kurzname einer Auflösung: `ask:<auflösung>`.
    ///
    /// # Rückgabe
    /// `"ask:interactive"`, `"ask:reject-turn"`, `"ask:block-job"` oder
    /// `"ask:fail"`. Der Wert steht in
    /// [`crate::spec::RightsSnapshot::approval_chain`] und ist damit Teil der
    /// Diagnosefläche — er darf sich nicht mehr ändern.
    #[must_use]
    pub const fn label_for(resolution: AskResolution) -> &'static str {
        match resolution {
            AskResolution::Interactive => "ask:interactive",
            AskResolution::RejectTurn => "ask:reject-turn",
            AskResolution::BlockJob => "ask:block-job",
            AskResolution::Fail => "ask:fail",
        }
    }

    /// Ob die übrige Kette dieses Laufs für `call` `AskUser` liefern würde.
    ///
    /// # Beschreibung
    /// Rechnet seit Contract §2/§4 dieselbe Reihenfolge nach, die
    /// [`DefaultApprovalPolicy::review`] tatsächlich anwendet: eine passende
    /// `Deny`-Regel würde dort **immer** `AskUser` liefern (fail-closed), eine
    /// passende `Allow`-Regel **immer** `Allow` — beides unabhängig vom Modus.
    /// Ohne diesen Abgleich würde die Vorhersage eine Allow-Regel als
    /// Rückfrage missdeuten (und einen an sich freigegebenen Aufruf hier
    /// fälschlich ablehnen) oder eine Deny-Regel übersehen.
    fn would_ask(&self, call: &ToolCall) -> bool {
        // Wie in `DefaultApprovalPolicy::review`: `FullAccess` fragt nie
        // (eine Deny-Regel lehnt dort die Standardpolitik selbst hart ab).
        if self.mode.get() == ApprovalMode::FullAccess {
            return false;
        }
        // Wie in `DefaultApprovalPolicy::review`: Remote-OCR unter
        // `[tools.doc].remote_ocr = "ask"` fragt unter `ask`/`auto`
        // unabhängig von Regeln.
        if harw_registry_defaults::call_needs_remote_ocr_approval(call) {
            return true;
        }
        // Wie in `DefaultApprovalPolicy::review`: ein Symlink nach außerhalb
        // des Workspace fragt unter `ask`/`auto` unabhängig von Regeln.
        if harw_registry_defaults::call_needs_symlink_approval(call) {
            return true;
        }
        if self
            .config
            .as_ref()
            .is_some_and(|policy| policy.requires_approval(call))
        {
            return true;
        }
        match self.rules.evaluate(call.name.as_str(), &call.arguments) {
            Some(RuleDecision::Deny) => return true,
            Some(RuleDecision::Allow) => return false,
            None => {}
        }
        // Runde 5, Teil F: dieselbe Ausnahme wie in
        // `DefaultApprovalPolicy::review` — `plan.exit`/`plan.enter`/`ask_user`
        // fragen nie zusätzlich. Ohne TUI antworten sie selbst fail-closed
        // („keine Rückfrage möglich …“) statt den Lauf hier abzulehnen.
        if harw_tool_plan::USER_DIALOG_TOOLS.contains(&call.name.as_str()) {
            return false;
        }
        match self.mode.get() {
            ApprovalMode::AlwaysAsk => true,
            ApprovalMode::Delegated => DefaultApprovalPolicy::requires_explicit_approval(call),
            ApprovalMode::FullAccess => false,
        }
    }

    /// Die Begründung, die im `Deny` landet und im Protokoll auftaucht.
    fn reason(&self, call: &ToolCall) -> String {
        let outcome = match self.resolution {
            // Nur zur Vollständigkeit: `new` baut für `Interactive` nichts.
            AskResolution::Interactive => "an interactive responder must answer it",
            AskResolution::RejectTurn => "this entry rejects the turn instead (W4a)",
            AskResolution::BlockJob => {
                "this entry blocks the job until a durable approval exists (W4a)"
            }
            AskResolution::Fail => "this entry fails the run instead (W4a)",
        };
        let reason = format!(
            "'{}' needs an approval, but no one can answer it here: {outcome}",
            call.name.as_str()
        );
        // Das Modell soll lokal weitermachen können, statt aufzugeben.
        if harw_registry_defaults::call_needs_remote_ocr_approval(call) {
            format!(
                "{reason}; {}",
                harw_registry_defaults::REMOTE_OCR_DENIAL_HINT
            )
        } else {
            reason
        }
    }
}

impl ApprovalHandler for AskResolutionPolicy {
    fn review<'a>(&'a self, call: &'a ToolCall) -> ExtFuture<'a, ApprovalDecision> {
        let denial = if self.would_ask(call) {
            Some(self.reason(call))
        } else {
            None
        };
        Box::pin(async move { denial.map_or(ApprovalDecision::Allow, ApprovalDecision::Deny) })
    }

    /// [`ApprovalHandlerKind::Other`]: keine der deklarierten Kategorien passt
    /// — dieser Handler ist weder Konfigurationspolitik noch die eingebaute
    /// Standardpolitik, und er fragt niemanden.
    fn kind(&self) -> ApprovalHandlerKind {
        ApprovalHandlerKind::Other
    }

    fn label(&self) -> &'static str {
        Self::label_for(self.resolution)
    }
}

/// Tool approval cannot stand in for the absent supervised Python job owner.
/// Reserve the entire proposed namespace until tools with typed effect routing
/// are installed. In particular, no mode, allow rule, classifier or child
/// mandate can turn a plan, installer or live inspection into a process.
struct RuntimeDefaultPolicy(Arc<DefaultApprovalPolicy>);

impl ApprovalHandler for RuntimeDefaultPolicy {
    fn review<'a>(&'a self, call: &'a ToolCall) -> ExtFuture<'a, ApprovalDecision> {
        let name = call.name.as_str();
        if harw_tools::discovery::execution_owner_missing(name) {
            return Box::pin(async {
                ApprovalDecision::Deny(
                    "Runtime unavailable: no registered execution and publication owner"
                        .to_owned(),
                )
            });
        }
        self.0.review(call)
    }

    fn kind(&self) -> ApprovalHandlerKind {
        self.0.kind()
    }

    fn label(&self) -> &'static str {
        self.0.label()
    }
}

/// Runde 5, Teil E: die Standardpolitik eines Kindes — mit Kind-Gate, wenn
/// die Elternkette den Auto-Modus trägt.
///
/// Runde 7, Teil A6: mit bekanntem Auftrag (`mandate`) bekommt das Kind
/// [`AutoModeHandle::child_gate_with`] — der Klassifizierer beurteilt seine
/// Aufrufe gegen den Auftrag statt nur gegen die Nutzernachrichten.
fn child_default_policy(
    mode: ApprovalModeCell,
    rules: AllowRuleSet,
    auto: Option<&AutoModeHandle>,
    mandate: Option<harw_extension_api::auto_mode::ChildMandate>,
) -> DefaultApprovalPolicy {
    let policy = DefaultApprovalPolicy::with_rules(mode, rules);
    match (auto, mandate) {
        (Some(handle), Some(mandate)) => policy.with_auto_gate(handle.child_gate_with(mandate)),
        (Some(handle), None) => policy.with_auto_gate(handle.child_gate()),
        (None, _) => policy,
    }
}

/// Die Freigabekette eines montierten Laufs, in Auswertungsreihenfolge.
///
/// # Beschreibung
/// Die Reihenfolge ist Config → Default → Ask-Auflösung → Responder →
/// DoD-Taint:
/// 1. **Config** ([`ConfigApprovalPolicy`]) aus `[policy].require_approval_for`
///    — vorhanden genau dann, wenn die Liste nicht leer ist.
/// 2. **Default** ([`DefaultApprovalPolicy`]) über der [`ApprovalModeCell`]
///    dieses Laufs — die fail-closed Grundlinie.
/// 3. **Ask-Auflösung** ([`AskResolutionPolicy`]) — vorhanden für jeden
///    Einstieg, dessen [`AskResolution`] **nicht** `Interactive` ist.
/// 4. **Responder** — der interaktive Handler des Einstiegs; nur
///    [`AskResolution::Interactive`] darf einen mitbringen
///    (`RuntimeAssembly::new_root_session` weist jeden anderen ab).
/// 5. **DoD-Taint** ([`DodTaintPolicy`], PL-100 Phase 4, Bedrohung B22,
///    Entscheidung O1) über **derselben** [`ApprovalModeCell`] — immer
///    vorhanden. Nach einem `dod.*`-Werkzeug im laufenden Turn fragt sie für
///    `process.kill`, `host.sudo_exec` und jedes verändernde `job.*` nach,
///    außer unter [`ApprovalMode::FullAccess`]. Ohne sie fiele der Turn-Loop
///    auf seinen modusblinden Rückfall zurück, der auch unter Full Access
///    fragt bzw. ablehnt (Verstoß gegen O1).
///
/// Punkt 3 und 4 schließen einander aus: entweder jemand kann antworten, oder
/// die Rückfrage wird deterministisch aufgelöst.
///
/// Der Platz des Responders gilt nur für einen Responder, der
/// [`Self::for_root`] übergeben wird. Die Produktivmontage übergibt dort
/// `None`; `RuntimeAssembly::new_root_session` hängt den Responder erst an
/// die fertige Registry an (und `RuntimeAssembly::rights_snapshot` an den
/// Snapshot). In Produktion lautet die Reihenfolge darum Config → Default →
/// Ask-Auflösung → DoD-Taint → Responder.
///
/// Die Reihenfolge ist Dokumentation, keine Priorität: `check_approval`
/// befragt seit W1-05 **jeden** Handler und aggregiert `Deny` > `AskUser` >
/// `Allow`. Ein angehängter Handler kann darum nur weiter einschränken, nie
/// lockern. Genau deshalb ist es unschädlich, die Config-Politik immer
/// vorneweg zu stellen.
#[derive(Clone)]
pub struct ApprovalChain {
    /// Politik aus `[policy].require_approval_for`; `None` bei leerer Liste.
    config: Option<Arc<ConfigApprovalPolicy>>,
    /// Die Werkzeugnamen hinter `config`, sortiert und dublettenfrei.
    ///
    /// [`ConfigApprovalPolicy`] bietet keinen Lesezugriff auf ihre Liste
    /// (nur `requires_approval(&ToolCall)`); für
    /// [`crate::spec::RightsSnapshot::config_policy_tools`] hält die Kette
    /// die Namen deshalb selbst.
    config_tools: Vec<String>,
    /// Die eingebaute Standardpolitik über [`Self::mode`].
    default: Arc<DefaultApprovalPolicy>,
    /// Die Ask-Auflösung des Einstiegs; `None` genau bei
    /// [`AskResolution::Interactive`].
    ask: Option<Arc<AskResolutionPolicy>>,
    /// Wer gefragt wird, wenn ein Handler [`harw_extension_api::ApprovalDecision::AskUser`]
    /// liefert; `None` in jedem Lauf, in dem niemand anwesend ist.
    responder: Option<Arc<dyn ApprovalHandler>>,
    /// Die DoD-Taint-Politik über [`Self::mode`] (Entscheidung O1); in jeder
    /// Kette genau einmal vorhanden, damit der modusblinde Rückfall des
    /// Turn-Loops nie der Produktivpfad ist.
    dod_taint: Arc<DodTaintPolicy>,
    /// Der Freigabemodus dieses Laufs. Geteilt mit [`Self::default`] und
    /// [`Self::dod_taint`], damit eine Umschaltung sofort wirkt.
    mode: ApprovalModeCell,
    /// Die geteilten Freigaberegeln dieses Laufs (Contract §2/§4). Geteilt
    /// mit [`Self::default`] (der [`DefaultApprovalPolicy`], die sie befragt)
    /// und mit [`Self::ask`] (dessen Vorhersage dieselbe Regelmenge braucht).
    rules: AllowRuleSet,
    /// Runde 5, Teil E: der geteilte Auto-Modus-Zustand (Vorfilter,
    /// Klassifizierer, Protokoll, Deckel). `None` = bisheriges Verhalten.
    auto: Option<AutoModeHandle>,
}

impl std::fmt::Debug for ApprovalChain {
    /// Zeigt die Gestalt der Kette, nicht die Innereien der Handler
    /// (`Arc<dyn ApprovalHandler>` ist nicht `Debug`, und `Debug` als
    /// Supertrait zu verlangen würde jeden Implementierer binden).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalChain")
            .field("config_tools", &self.config_tools)
            .field("ask", &self.ask.as_ref().map(|a| a.label()))
            .field("responder", &self.responder.as_ref().map(|r| r.label()))
            .field("mode", &self.mode.get())
            .finish()
    }
}

impl ApprovalChain {
    /// Baut die Kette eines **Wurzel**-Einstiegs.
    ///
    /// # Beschreibung
    /// Die [`ConfigApprovalPolicy`] entsteht **immer**, sobald
    /// `[policy].require_approval_for` nicht leer ist — unabhängig von
    /// `[tools.plan].enabled` und von jedem anderen Schalter (G-010/F-154).
    /// Eine leere Liste erzeugt keinen Handler: ein Handler, der jeden Aufruf
    /// durchwinkt, wäre nur Rauschen in der Kette und in jedem Snapshot.
    ///
    /// # Arguments
    /// - `config` (`&ResolvedConfig`): die gemergte Konfiguration; gelesen
    ///   wird ausschließlich `harness.policy.require_approval_for`.
    /// - `ask` ([`AskResolution`]): die Auflösung aus
    ///   [`crate::spec::EntryKind::profile`]. Alles außer
    ///   [`AskResolution::Interactive`] hängt eine [`AskResolutionPolicy`] an
    ///   — ohne sie bliebe die Deklaration wirkungslos (Z2c-02).
    /// - `mode` ([`ApprovalModeCell`]): die Modus-Zelle dieses Laufs.
    ///   Eigentum geht über; ein Klon beim Aufrufer bleibt der Schalter
    ///   (`/permissions set`), mit dem sich der Modus umstellen lässt.
    /// - `responder` (`Option<Arc<dyn ApprovalHandler>>`): der interaktive
    ///   Handler des Einstiegs, oder `None`.
    /// - `rules` ([`AllowRuleSet`]): die geteilten Freigaberegeln dieses
    ///   Laufs (Contract §2/§4, Plan Schritt 4), etwa aus globaler und
    ///   Projekt-Konfiguration gesät. Eigentum geht über; ein Klon beim
    ///   Aufrufer bleibt der Schalter, mit dem `/permissions` neue Regeln
    ///   anlegt.
    ///
    /// # Rückgabe
    /// Die Kette in der Reihenfolge Config → Default → Ask-Auflösung →
    /// Responder (nur ein hier übergebener) → DoD-Taint. Ein Responder, den
    /// erst `RuntimeAssembly::new_root_session` anhängt, landet hinter der
    /// DoD-Taint-Politik; das ist unschädlich, weil `check_approval` jeden
    /// Handler befragt und `Deny` > `AskUser` > `Allow` aggregiert. Die
    /// [`DodTaintPolicy`] liest dieselbe `mode`-Zelle: unter
    /// [`ApprovalMode::FullAccess`] fragt sie nie (Entscheidung O1).
    #[must_use]
    pub fn for_root(
        config: &ResolvedConfig,
        ask: AskResolution,
        mode: ApprovalModeCell,
        responder: Option<Arc<dyn ApprovalHandler>>,
        rules: AllowRuleSet,
    ) -> Self {
        let section = &config.harness.policy;
        let mut config_tools: Vec<String> = section.require_approval_for.clone();
        config_tools.sort();
        config_tools.dedup();

        let config_policy = if config_tools.is_empty() {
            None
        } else {
            // Die Pflichtliste liest dieselbe Zelle: unter `FullAccess`
            // fragt auch sie nicht (Nutzerentscheidung 2026-09-24).
            Some(Arc::new(
                ConfigApprovalPolicy::new(config_tools.clone()).with_mode(mode.clone()),
            ))
        };
        // Die Taint-Regel liest dieselbe Zelle wie die Standardpolitik:
        // `/permissions set full` schaltet auch sie ab (Entscheidung O1).
        let dod_taint = Arc::new(DodTaintPolicy::new().with_mode(mode.clone()));

        Self {
            ask: AskResolutionPolicy::new(ask, mode.clone(), config_policy.clone(), rules.clone())
                .map(Arc::new),
            config: config_policy,
            config_tools,
            default: Arc::new(DefaultApprovalPolicy::with_rules(
                mode.clone(),
                rules.clone(),
            )),
            responder,
            dod_taint,
            mode,
            rules,
            auto: None,
        }
    }

    /// Runde 5, Teil E: schaltet den ausgebauten Auto-Modus für diese Kette ein.
    ///
    /// # Beschreibung
    /// Baut die Standardpolitik dieser Kette mit dem Wurzel-Gate des
    /// `handle` neu ([`DefaultApprovalPolicy::with_auto_gate`]); Kinder aus
    /// [`Self::for_child`] bekommen das Kind-Gate (ohne Pausenrecht: `ask`
    /// wird dort zur Ablehnung mit Grund). Muss **vor** [`Self::install`]
    /// bzw. [`Self::install_over_default`] aufgerufen werden.
    ///
    /// Die [`AskResolutionPolicy`] nicht interaktiver Einstiege bleibt
    /// unverändert: sie sagt die Rückfrage ohne Klassifizierer voraus und
    /// lehnt ab — dort gibt der Klassifizierer also nie zusätzlich frei
    /// (fail-closed).
    ///
    /// # Arguments
    /// - `handle` ([`AutoModeHandle`]): der geteilte Zustand der Sitzung.
    ///
    /// # Rückgabe
    /// Die Kette mit Auto-Modus.
    #[must_use]
    pub fn with_auto_mode(mut self, handle: AutoModeHandle) -> Self {
        self.default = Arc::new(
            DefaultApprovalPolicy::with_rules(self.mode.clone(), self.rules.clone())
                .with_auto_gate(handle.root_gate()),
        );
        self.auto = Some(handle);
        self
    }

    /// Runde 5, Teil E: der geteilte Auto-Modus-Zustand, falls eingeschaltet.
    #[must_use]
    pub fn auto_mode(&self) -> Option<&AutoModeHandle> {
        self.auto.as_ref()
    }

    /// Leitet die Kette einer **Kind**-Sitzung oder eines Job-Workers ab.
    ///
    /// # Beschreibung
    /// Drei Unterschiede zur Elternkette, jeder davon einschränkend:
    /// - Die **Config-Politik wird unverändert weitergereicht** (derselbe
    ///   `Arc`). Vorher montierte ein Kind seine Registry aus den
    ///   Voreinstellungen und sah `[policy].require_approval_for` nie — der
    ///   Fan-out durfte, was dem Elternteil unter Vorbehalt stand (F-018).
    /// - Der Freigabemodus liegt in einer **Folgezelle**
    ///   ([`ApprovalModeCell::follower`]) ohne wirksame Obergrenze
    ///   (Obergrenze [`ApprovalMode::FullAccess`]): eine Umstellung der
    ///   Elternzelle erreicht laufende Kinder sofort, ein `set` im Kind
    ///   koppelt nur dieses Kind ab und erreicht weder die Wurzel noch
    ///   Geschwister. [`ApprovalMode::FullAccess`] wird seit der
    ///   Nutzerentscheidung 2026-09-24 **vererbt** (vorher auf `Delegated`
    ///   gedeckelt, G-009): unter „Full Access" darf auch kein Kind eine
    ///   Rückfrage über das Kind-Relais an die TUI schicken.
    ///   [`ApprovalMode::AlwaysAsk`] und [`ApprovalMode::Delegated`] bleiben
    ///   ebenso erhalten.
    /// - Es gibt **keinen Responder**. Ein Kind und ein Job-Worker fragen
    ///   niemanden; sie haben keine Oberfläche, an der eine Antwort ankäme.
    /// - Die **Freigaberegeln werden unverändert weitergereicht** (dieselbe
    ///   [`AllowRuleSet`], kein `detached()`) — nach derselben Begründung wie
    ///   die Config-Politik: eine Regel kann einem Kind nie **mehr** erlauben,
    ///   als seine eigene Werkzeugfläche (Registry-Profil, Sandbox-Rechte)
    ///   ohnehin zulässt (nur die *Rückfrage* für einen bereits erlaubten
    ///   Aufruf entfällt, keine neue Fähigkeit entsteht). Eine `Deny`-Regel wirkt im
    ///   Kind genauso einschränkend wie in der Wurzel.
    ///
    /// # Wie `AskUser` im Kind endet
    /// Die Kette entscheidet das nicht. Ein [`ApprovalDecision::AskUser`]
    /// ohne Responder wird von der
    /// [`crate::spec::AskResolution`] des **Einstiegs** aufgelöst, unter dem
    /// das Kind läuft: `RejectTurn` bricht den Turn ab, `BlockJob` hält den
    /// Job an, `Fail` lässt den Lauf mit einem Fehler enden. In keinem Fall
    /// wird eine offene Rückfrage stillschweigend zu `Allow`.
    ///
    /// [`ApprovalDecision::AskUser`]: harw_extension_api::ApprovalDecision::AskUser
    ///
    /// # Rückgabe
    /// Die Kind-Kette; die Elternkette bleibt unberührt.
    #[must_use]
    pub fn for_child(&self) -> Self {
        self.for_child_with_mandate(None)
    }

    /// Wie [`Self::for_child`], mit dem Auftrag des Kindes für den
    /// Auto-Modus (Runde 7, Teil A6).
    ///
    /// # Arguments
    /// - `mandate` (`Option<ChildMandate>`): Rolle, Auftrag und
    ///   Kontextauszug des Kindes; `None` verhält sich wie
    ///   [`Self::for_child`].
    ///
    /// # Rückgabe
    /// Die Kind-Kette; die Elternkette bleibt unberührt.
    #[must_use]
    pub fn for_child_with_mandate(
        &self,
        mandate: Option<harw_extension_api::auto_mode::ChildMandate>,
    ) -> Self {
        // Nutzerentscheidung 2026-09-24: das Kind folgt dem Modus der Wurzel
        // ungedeckelt — unter `FullAccess` fragt auch kein Kind.
        let child_mode = self.mode.follower(ApprovalMode::FullAccess);
        // Die Pflichtliste der Wurzel, aber über der Zelle des Kindes (damit
        // sie denselben Modus liest wie seine Standardpolitik).
        let child_config = self
            .config
            .as_ref()
            .map(|config| Arc::new(config.as_ref().clone().with_mode(child_mode.clone())));

        Self {
            // Die Ask-Auflösung ist die des Einstiegs und gilt für das Kind
            // unverändert; nur die Zelle ist die Folgezelle des Kindes, damit die
            // Vorhersage denselben Modus liest wie die Kind-Standardpolitik.
            ask: self
                .ask
                .as_ref()
                .and_then(|ask| {
                    AskResolutionPolicy::new(
                        ask.resolution(),
                        child_mode.clone(),
                        child_config.clone(),
                        self.rules.clone(),
                    )
                })
                .map(Arc::new),
            config: child_config,
            config_tools: self.config_tools.clone(),
            default: Arc::new(child_default_policy(
                child_mode.clone(),
                self.rules.clone(),
                self.auto.as_ref(),
                mandate,
            )),
            responder: None,
            // Eigene Taint-Politik über der Folgezelle des Kindes: sie folgt
            // dem Modus der Wurzel live (auch nach Full Access) wie die
            // Kind-Standardpolitik. Den Taint selbst teilt sie nicht: die
            // Politik liest ihn je Prüfung aus dem Turn des Kindes.
            dod_taint: Arc::new(DodTaintPolicy::new().with_mode(child_mode.clone())),
            mode: child_mode,
            rules: self.rules.clone(),
            auto: self.auto.clone(),
        }
    }

    /// Die geteilten Freigaberegeln dieser Kette.
    ///
    /// # Rückgabe
    /// Ein Klon der [`AllowRuleSet`]; da sie ihren Zustand über einen
    /// `Arc<RwLock<_>>` teilt, wirkt eine über diesen Klon hinzugefügte Regel
    /// sofort auf die bereits montierte [`DefaultApprovalPolicy`] dieser
    /// Kette — genau wie [`Self::mode`] für den Freigabemodus.
    #[must_use]
    pub fn rules(&self) -> &AllowRuleSet {
        &self.rules
    }

    /// Die Handler dieser Kette in Auswertungsreihenfolge.
    ///
    /// # Rückgabe
    /// Config (falls vorhanden), dann Default, dann Ask-Auflösung (falls
    /// vorhanden), dann Responder (falls [`Self::for_root`] einen bekam),
    /// zuletzt immer die DoD-Taint-Politik. Ein später von
    /// `RuntimeAssembly::new_root_session` angehängter Responder steht in der
    /// Registry hinter ihr. Es werden nur `Arc`-Zeiger geklont.
    #[must_use]
    pub fn handlers(&self) -> Vec<Arc<dyn ApprovalHandler>> {
        self.handlers_with_default(true)
    }

    /// [`Self::handlers`], wahlweise **ohne** die eigene Standardpolitik.
    ///
    /// # Arguments
    /// - `with_default` (`bool`): `false` lässt [`DefaultApprovalPolicy`] aus,
    ///   weil die Zielregistry sie bereits trägt (siehe [`Self::install`]).
    fn handlers_with_default(&self, with_default: bool) -> Vec<Arc<dyn ApprovalHandler>> {
        let mut handlers: Vec<Arc<dyn ApprovalHandler>> = Vec::with_capacity(5);
        if let Some(config) = &self.config {
            handlers.push(Arc::clone(config) as Arc<dyn ApprovalHandler>);
        }
        if with_default {
            handlers.push(Arc::new(RuntimeDefaultPolicy(Arc::clone(&self.default))));
        }
        if let Some(ask) = &self.ask {
            handlers.push(Arc::clone(ask) as Arc<dyn ApprovalHandler>);
        }
        if let Some(responder) = &self.responder {
            handlers.push(Arc::clone(responder));
        }
        // Immer zuletzt: die Taint-Regel kann nur weiter einschränken
        // (`AskUser` statt `Allow`), die Stelle ist daher Dokumentation.
        handlers.push(Arc::clone(&self.dod_taint) as Arc<dyn ApprovalHandler>);
        handlers
    }

    /// Registriert die Handler dieser Kette am `builder`.
    ///
    /// # Arguments
    /// - `builder` ([`ExtensionRegistryBuilder`]): der Bauer; Eigentum geht
    ///   über, weil `ExtensionRegistryBuilder::approval_handler` `self`
    ///   verbraucht.
    ///
    /// # Rückgabe
    /// Denselben Bauer, um die Handler aus [`Self::handlers`] in ebendieser
    /// Reihenfolge erweitert. Bereits vorhandene Handler bleiben unberührt
    /// und stehen weiterhin vorne.
    ///
    /// Für eine Registry aus `assemble_registry_for_project` ist
    /// [`Self::install_over_default`] die richtige Form: sie trägt die
    /// Standardpolitik schon.
    #[must_use]
    pub fn install(&self, builder: ExtensionRegistryBuilder) -> ExtensionRegistryBuilder {
        let mut builder = builder;
        for handler in self.handlers() {
            builder = builder.approval_handler(handler);
        }
        builder
    }

    /// Wie [`Self::install`], für eine Registry, die bereits ihre regellose
    /// Standardpolitik trägt.
    ///
    /// # Warum es diese zweite Form gibt
    /// `assemble_registry_for_project` registriert **genau einen**
    /// `ApprovalHandler`, eine regellose [`DefaultApprovalPolicy`] über der
    /// [`ApprovalModeCell`], die ihr der Aufrufer übergeben hat
    /// (`harw-registry-defaults/src/profile.rs:921-922`; der dortige Test hält
    /// `approval_handlers().len() == 1` fest, `:1196-1197`). Hängte die Kette
    /// ihre eigene daneben, stünden zwei davon in jeder Wurzel- und
    /// Kindregistry. Das ist zudem nicht wirkungsgleich: die mitgebrachte
    /// Politik kennt keine Regeln und kann daher eine konfigurierte
    /// `AllowRuleSet` noch zu `AskUser` eskalieren. Bei genau diesem bekannten
    /// Montagepunkt wird sie deshalb ersetzt.
    ///
    /// # Warum die Provenienz ein Parameter ist und keine Erkennung
    /// Ablesen lässt sich die Art **nicht**: weder [`DefaultApprovalPolicy`]
    /// noch [`ConfigApprovalPolicy`] überschreiben `ApprovalHandler::kind`,
    /// beide melden die Vorgabe [`ApprovalHandlerKind::Other`]
    /// (`harw-extension-api/src/contributors.rs:321-330`); ein
    /// `kind() == DefaultPolicy` gibt es dort schlicht nicht zu finden. Die
    /// Aussage „diese Registry kommt von `assemble_registry_for_project`"
    /// steht deshalb an der Aufrufstelle, wo sie sichtbar belegt ist
    /// (`assembly.rs`, `children.rs`).
    ///
    /// Geprüft wird sie trotzdem: trägt `assembled` **nicht** genau einen
    /// Handler, stammt sie nicht von dort, und diese Kette installiert ihre
    /// eigene Standardpolitik doch — die fail-closed Grundlinie darf nie
    /// fehlen.
    ///
    /// # Arguments
    /// - `assembled` ([`ExtensionRegistry`]): die montierte Registry;
    ///   Eigentum geht über, weil `into_builder` sie verbraucht.
    ///
    /// # Rückgabe
    /// Den Bauer der Registry, erweitert um die Handler aus
    /// [`Self::handlers`]. Die Reihenfolge ist
    /// Dokumentation, keine Priorität: `check_approval` befragt jeden Handler
    /// und aggregiert `Deny` > `AskUser` > `Allow`.
    #[must_use]
    pub fn install_over_default(&self, assembled: ExtensionRegistry) -> ExtensionRegistryBuilder {
        let carries_default = assembled.approval_handlers().len() == 1;
        if !carries_default {
            tracing::warn!(
                handlers = assembled.approval_handlers().len(),
                "runtime.approval_chain.unexpected_registry_shape"
            );
        }
        let mut builder = assembled.into_builder();
        if carries_default {
            builder = builder.clear_approval_handlers();
        }
        for handler in self.handlers_with_default(true) {
            builder = builder.approval_handler(handler);
        }
        builder
    }

    /// Die Kette als `(label, kind)`-Paare für
    /// [`crate::spec::RightsSnapshot::approval_chain`].
    ///
    /// # Beschreibung
    /// Für die beiden eingebauten Politiken vergibt die Kette die Namen
    /// selbst ([`CONFIG_POLICY_LABEL`], [`DEFAULT_POLICY_LABEL`]) — beide
    /// überschreiben `ApprovalHandler::label`/`kind` nicht und meldeten sonst
    /// `"unnamed"`/[`ApprovalHandlerKind::Other`]. Der Responder wird
    /// dagegen gefragt: nur er selbst weiß, ob er ein TUI-Prompt
    /// ([`ApprovalHandlerKind::Interactive`]), ein Kanal
    /// ([`ApprovalHandlerKind::Channel`]) oder etwas anderes ist. Auch die
    /// [`DodTaintPolicy`] benennt sich selbst
    /// (`harw_core::policy::DOD_TAINT_POLICY_LABEL`,
    /// [`ApprovalHandlerKind::Other`]); sie steht am Ende dieser Kette.
    /// `RuntimeAssembly::rights_snapshot` hängt einen erst bei
    /// `new_root_session` gesetzten Responder dahinter an.
    ///
    /// # Rückgabe
    /// Dieselbe Reihenfolge wie [`Self::handlers`]. Die Standardpolitik
    /// erscheint **genau einmal**, auch wenn [`Self::install`] ihre eigene
    /// weglässt: die Zielregistry trägt dann die von
    /// `assemble_registry_for_project`, und das ist dieselbe Politik über
    /// derselben Zelle.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(&'static str, ApprovalHandlerKind)> {
        let mut entries: Vec<(&'static str, ApprovalHandlerKind)> = Vec::with_capacity(5);
        if self.config.is_some() {
            entries.push((CONFIG_POLICY_LABEL, ApprovalHandlerKind::ConfigPolicy));
        }
        entries.push((DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy));
        if let Some(ask) = &self.ask {
            entries.push((ask.label(), ask.kind()));
        }
        if let Some(responder) = &self.responder {
            entries.push((responder.label(), responder.kind()));
        }
        entries.push((self.dod_taint.label(), self.dod_taint.kind()));
        entries
    }

    /// Die Ask-Auflösung, die diese Kette durchsetzt.
    ///
    /// # Rückgabe
    /// `Some(resolution)` für jeden Einstieg außer
    /// [`AskResolution::Interactive`], dessen Rückfragen ein Responder
    /// beantwortet.
    #[must_use]
    pub fn ask_resolution(&self) -> Option<AskResolution> {
        self.ask.as_ref().map(|ask| ask.resolution())
    }

    /// Die Modus-Zelle dieser Kette.
    ///
    /// # Rückgabe
    /// Eine Referenz; ein Klon davon ist der Schalter, mit dem sich der Modus
    /// dieses Laufs umstellen lässt. Kinder aus [`Self::for_child`] folgen
    /// der Umstellung live (auch nach [`ApprovalMode::FullAccess`]); ein
    /// `set` auf der Zelle eines Kindes erreicht die Elternkette nie.
    #[must_use]
    pub fn mode(&self) -> &ApprovalModeCell {
        &self.mode
    }

    /// Die Werkzeuge aus `[policy].require_approval_for`.
    ///
    /// # Rückgabe
    /// Sortiert und dublettenfrei; leer, wenn keine Config-Politik in der
    /// Kette steht.
    #[must_use]
    pub fn config_policy_tools(&self) -> Vec<String> {
        self.config_tools.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};
    use harw_config::ResolvedConfig;
    use harw_core::dod_taint::with_review_taint;
    use harw_core::policy::DOD_TAINT_POLICY_LABEL;
    use harw_extension_api::allow_rules::{ApprovalRule, RuleScope};
    use harw_extension_api::{ApprovalDecision, ExtFuture, ToolCall, ToolName};
    use std::task::{Context, Poll, Waker};

    /// Liest ein [`ExtFuture`] synchron aus.
    ///
    /// Dieses Crate zieht `tokio` nur mit dem Feature `rt` (kein `macros`),
    /// `#[tokio::test]` steht also nicht zur Verfügung. Die Zukunft eines
    /// `review` hat ohnehin keinen `.await`-Punkt und ist beim ersten `poll`
    /// fertig; `Waker::noop` genügt darum — und das Crate verbietet `unsafe`,
    /// ein handgebauter `RawWaker` wäre hier gar nicht erlaubt.
    fn block_on<T>(mut future: ExtFuture<'_, T>) -> TestResult<T> {
        let mut cx = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => Ok(value),
            Poll::Pending => Err(TestError::Unexpected(
                "review() wurde beim ersten poll nicht fertig".into(),
            )),
        }
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: Default::default(),
            name: ToolName::new(name),
            arguments: Default::default(),
        }
    }

    /// Ein Responder-Doppel: entscheidet nichts, meldet aber Art und Namen,
    /// damit [`ApprovalChain::snapshot`] geprüft werden kann.
    #[derive(Debug)]
    struct TestResponder;

    impl ApprovalHandler for TestResponder {
        fn review<'a>(&'a self, _call: &'a ToolCall) -> ExtFuture<'a, ApprovalDecision> {
            Box::pin(async { ApprovalDecision::Allow })
        }

        fn kind(&self) -> ApprovalHandlerKind {
            ApprovalHandlerKind::Interactive
        }

        fn label(&self) -> &'static str {
            "test-responder"
        }
    }

    /// Baut eine Konfiguration mit `require_approval_for = tools` und
    /// **ausgeschaltetem** `[tools.plan]` — die Lage aus G-010/F-154.
    fn config_with(tools: &[&str]) -> ResolvedConfig {
        let mut config = ResolvedConfig::default();
        config.harness.tools.plan.enabled = false;
        assert!(
            !config.harness.tools.plan.enabled,
            "der Test lebt von einer explizit deaktivierten Planungsfläche"
        );
        config.harness.policy.require_approval_for =
            tools.iter().map(|t| (*t).to_owned()).collect();
        config
    }

    fn root_chain(tools: &[&str], mode: ApprovalMode) -> ApprovalChain {
        ApprovalChain::for_root(
            &config_with(tools),
            AskResolution::Interactive,
            ApprovalModeCell::new(mode),
            None,
            AllowRuleSet::new(),
        )
    }

    #[test]
    fn missing_python_owner_denies_before_mode_rules_or_classifier() -> TestResult {
        for mode in [ApprovalMode::FullAccess, ApprovalMode::Delegated, ApprovalMode::AlwaysAsk] {
            let root = root_chain(&[], mode);
            root.rules().add(ApprovalRule {
                tool: "py3.exec".to_owned(),
                pattern: None,
                decision: RuleDecision::Allow,
                scope: RuleScope::Project,
            });
            for chain in [root.for_child(), root] {
                let assembled = ExtensionRegistryBuilder::default()
                    .approval_handler(Arc::new(DefaultApprovalPolicy::new(chain.mode().clone())))
                    .build();
                for registry in [
                    chain.install(ExtensionRegistryBuilder::default()).build(),
                    chain.install_over_default(assembled).build(),
                ] {
                    let policy = &registry.approval_handlers()[0];
                    for name in [
                        "py3", "py3.exec", "py3.exec.intrp", "py3.pip", "py3.venv",
                        "py3.source", "py3.plan.validate", "py3.result", "py3.unknown",
                        "frontend.render", "nodejs.exec", "node.exec",
                    ] {
                        assert!(matches!(
                            block_on(policy.review(&call(name)))?,
                            ApprovalDecision::Deny(_)
                        ));
                    }
                    if mode == ApprovalMode::FullAccess {
                        assert!(matches!(
                            block_on(policy.review(&call("py30.read")))?,
                            ApprovalDecision::Allow
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// G-010/F-154: Die Pflichtliste wirkt ohne jeden anderen Schalter.
    #[test]
    fn config_policy_is_built_without_the_plan_flag() {
        let chain = root_chain(&["fs.write"], ApprovalMode::Delegated);

        assert_eq!(chain.config_policy_tools(), vec!["fs.write".to_owned()]);
        assert_eq!(
            chain.snapshot(),
            vec![
                (CONFIG_POLICY_LABEL, ApprovalHandlerKind::ConfigPolicy),
                (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
            ]
        );
        assert_eq!(chain.handlers().len(), 3);
    }

    /// Die Config-Politik greift auch dann, wenn die Standardpolitik das
    /// Werkzeug längst durchwinken würde — sonst wäre die Liste zahnlos.
    /// Unter `FullAccess` fragt auch sie nicht (Nutzerentscheidung
    /// 2026-09-24), und zwar live über dieselbe Zelle.
    #[test]
    fn config_policy_restricts_a_tool_the_default_policy_would_allow() -> TestResult {
        let chain = root_chain(&["fs.read"], ApprovalMode::Delegated);
        let handlers = chain.handlers();

        assert!(matches!(
            block_on(handlers[0].review(&call("fs.read")))?,
            ApprovalDecision::AskUser(_)
        ));
        assert!(matches!(
            block_on(handlers[1].review(&call("fs.read")))?,
            ApprovalDecision::Allow
        ));

        chain.mode().set(ApprovalMode::FullAccess);
        assert!(matches!(
            block_on(handlers[0].review(&call("fs.read")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Eine leere Liste erzeugt keinen Handler — kein Rauschen im Snapshot.
    /// Es bleiben die Standardpolitik und die immer vorhandene
    /// DoD-Taint-Politik.
    #[test]
    fn an_empty_policy_list_adds_no_config_handler() {
        let chain = root_chain(&[], ApprovalMode::Delegated);

        assert!(chain.config_policy_tools().is_empty());
        assert_eq!(chain.handlers().len(), 2);
        assert_eq!(
            chain.snapshot(),
            vec![
                (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
            ]
        );
    }

    #[test]
    fn config_policy_tools_are_sorted_and_deduplicated() {
        let chain = root_chain(
            &["shell.exec", "fs.write", "shell.exec"],
            ApprovalMode::Delegated,
        );

        assert_eq!(
            chain.config_policy_tools(),
            vec!["fs.write".to_owned(), "shell.exec".to_owned()]
        );
    }

    #[test]
    fn snapshot_reports_the_responder_kind_it_declares() {
        let chain = ApprovalChain::for_root(
            &config_with(&["fs.write"]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            Some(Arc::new(TestResponder)),
            AllowRuleSet::new(),
        );

        assert_eq!(
            chain.snapshot(),
            vec![
                (CONFIG_POLICY_LABEL, ApprovalHandlerKind::ConfigPolicy),
                (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                ("test-responder", ApprovalHandlerKind::Interactive),
                (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
            ]
        );
        assert_eq!(chain.handlers().len(), 4);
    }

    /// Nutzerentscheidung 2026-09-24 (ersetzt G-009): `FullAccess` der
    /// Wurzel erreicht das Kind — weder seine Standardpolitik noch die
    /// geerbte Pflichtliste fragen dort, also schickt es auch nichts über das
    /// Kind-Relais an die TUI.
    #[test]
    fn a_child_inherits_full_access_and_never_asks() -> TestResult {
        let root = ApprovalChain::for_root(
            &config_with(&["fs.write"]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::FullAccess),
            Some(Arc::new(TestResponder)),
            AllowRuleSet::new(),
        );
        let child = root.for_child();

        assert_eq!(child.mode().get(), ApprovalMode::FullAccess);
        assert_eq!(root.mode().get(), ApprovalMode::FullAccess);

        // Config (geerbte Pflichtliste), Default und DoD-Taint des Kindes
        // erlauben.
        let handlers = child.handlers();
        assert_eq!(handlers.len(), 3, "ein Kind hat keinen Responder");
        for tool in ["fs.write", "shell.exec", "process.kill", "host.sudo_exec"] {
            for handler in &handlers {
                assert!(
                    matches!(
                        block_on(handler.review(&call(tool)))?,
                        ApprovalDecision::Allow
                    ),
                    "{tool} darf im Kind unter FullAccess nicht fragen"
                );
            }
        }

        // Zurück auf `auto`: das Kind folgt live und fragt wieder.
        root.mode().set(ApprovalMode::Delegated);
        assert!(matches!(
            block_on(handlers[0].review(&call("fs.write")))?,
            ApprovalDecision::AskUser(_)
        ));
        assert!(matches!(
            block_on(handlers[1].review(&call("shell.exec")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Der strengere Modus bleibt erhalten — eine Absenkung auf `Delegated`
    /// wäre eine Lockerung.
    #[test]
    fn a_child_keeps_the_stricter_always_ask_mode() -> TestResult {
        let child = root_chain(&[], ApprovalMode::AlwaysAsk).for_child();

        assert_eq!(child.mode().get(), ApprovalMode::AlwaysAsk);
        assert!(matches!(
            block_on(child.handlers()[0].review(&call("fs.read")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Eine Umstellung der Wurzel erreicht laufende Kinder (und Enkel) live
    /// — ungedeckelt, auch nach `FullAccess`.
    #[test]
    fn root_mode_changes_reach_children_including_full_access() {
        let root = root_chain(&[], ApprovalMode::Delegated);
        let child = root.for_child();
        assert!(child.mode().is_follower());

        root.mode().set(ApprovalMode::AlwaysAsk);
        assert_eq!(child.mode().get(), ApprovalMode::AlwaysAsk);

        root.mode().set(ApprovalMode::FullAccess);
        assert_eq!(child.mode().get(), ApprovalMode::FullAccess);
        assert_eq!(child.for_child().mode().get(), ApprovalMode::FullAccess);

        let grandchild = child.for_child();
        root.mode().set(ApprovalMode::AlwaysAsk);
        assert_eq!(grandchild.mode().get(), ApprovalMode::AlwaysAsk);
    }

    /// Runde 9, E6: `full → ask` erreicht ein bereits laufendes Kind — seine
    /// schon montierten Handler fragen danach wieder, ohne Neustart.
    #[test]
    fn a_running_child_asks_again_after_full_to_ask() -> TestResult {
        let root = root_chain(&["shell.exec"], ApprovalMode::FullAccess);
        let child = root.for_child();
        let handlers = child.handlers();
        for tool in ["fs.write", "shell.exec"] {
            for handler in &handlers {
                assert!(
                    matches!(
                        block_on(handler.review(&call(tool)))?,
                        ApprovalDecision::Allow
                    ),
                    "{tool} fragt unter FullAccess nicht"
                );
            }
        }

        root.mode().set(ApprovalMode::AlwaysAsk);
        for tool in ["fs.write", "shell.exec"] {
            let asks = handlers.iter().try_fold(false, |asks, handler| {
                block_on(handler.review(&call(tool)))
                    .map(|decision| asks || matches!(decision, ApprovalDecision::AskUser(_)))
            })?;
            assert!(asks, "{tool} fragt nach full → ask wieder");
        }
        Ok(())
    }

    /// Ein `set` im Kind läuft weder zur Wurzel noch zu Geschwistern über.
    #[test]
    fn a_child_set_reaches_neither_root_nor_siblings() {
        let root = root_chain(&[], ApprovalMode::Delegated);
        let child = root.for_child();
        let sibling = root.for_child();

        child.mode().set(ApprovalMode::AlwaysAsk);

        assert_eq!(child.mode().get(), ApprovalMode::AlwaysAsk);
        assert_eq!(sibling.mode().get(), ApprovalMode::Delegated);
        assert_eq!(root.mode().get(), ApprovalMode::Delegated);

        // Das abgekoppelte Kind folgt der Wurzel nicht mehr, das Geschwister
        // schon.
        root.mode().set(ApprovalMode::FullAccess);
        assert_eq!(child.mode().get(), ApprovalMode::AlwaysAsk);
        assert_eq!(sibling.mode().get(), ApprovalMode::FullAccess);
    }

    /// F-018: Die Config-Politik der Wurzel gilt auch im Kind.
    #[test]
    fn a_child_inherits_the_config_policy() -> TestResult {
        let root = root_chain(&["fs.write"], ApprovalMode::Delegated);
        let child = root.for_child();

        assert_eq!(child.config_policy_tools(), vec!["fs.write".to_owned()]);
        assert!(matches!(
            block_on(child.handlers()[0].review(&call("fs.write")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Kinder fragen niemanden — der Responder wird nicht weitergereicht.
    #[test]
    fn a_child_has_no_responder() {
        let root = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            Some(Arc::new(TestResponder)),
            AllowRuleSet::new(),
        );
        let child = root.for_child();

        assert_eq!(
            child.snapshot(),
            vec![
                (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
            ]
        );
        assert_eq!(child.handlers().len(), 2);
    }

    /// `install` registriert in genau der Reihenfolge aus [`ApprovalChain::handlers`].
    /// Prüfbar ist das über die Registry-API: die eingebauten Politiken melden
    /// keinen eigenen `label`, wohl aber unterscheidbares Verhalten.
    #[test]
    fn install_registers_the_handlers_in_order() -> TestResult {
        let chain = ApprovalChain::for_root(
            // `fs.read` ist in `AUTO_APPROVED_TOOLS`; nur die Config-Politik
            // stellt es unter Vorbehalt.
            &config_with(&["fs.read"]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            Some(Arc::new(TestResponder)),
            AllowRuleSet::new(),
        );

        let registry = chain.install(ExtensionRegistryBuilder::default()).build();
        let handlers = registry.approval_handlers();

        assert_eq!(handlers.len(), 4);
        assert!(
            matches!(
                block_on(handlers[0].review(&call("fs.read")))?,
                ApprovalDecision::AskUser(_)
            ),
            "Platz 0 gehört der Config-Politik"
        );
        assert!(
            matches!(
                block_on(handlers[1].review(&call("fs.read")))?,
                ApprovalDecision::Allow
            ),
            "Platz 1 gehört der Standardpolitik"
        );
        assert_eq!(
            handlers[2].kind(),
            ApprovalHandlerKind::Interactive,
            "Platz 2 gehört dem Responder"
        );
        assert_eq!(
            handlers.get(3).map(|handler| handler.label()),
            Some(DOD_TAINT_POLICY_LABEL),
            "Platz 3 gehört der DoD-Taint-Politik"
        );
        Ok(())
    }

    /// `install` hängt an, statt zu ersetzen.
    #[test]
    fn install_keeps_handlers_that_were_already_registered() {
        let builder = ExtensionRegistryBuilder::default()
            .approval_handler(Arc::new(TestResponder) as Arc<dyn ApprovalHandler>);
        let chain = root_chain(&[], ApprovalMode::Delegated);

        let registry = chain.install(builder).build();
        let handlers = registry.approval_handlers();

        assert_eq!(handlers.len(), 3);
        assert_eq!(handlers[0].kind(), ApprovalHandlerKind::Interactive);
        assert_eq!(
            handlers[1].label(),
            "unnamed",
            "die Standardpolitik benennt sich nicht selbst"
        );
        assert_eq!(
            handlers.get(2).map(|handler| handler.label()),
            Some(DOD_TAINT_POLICY_LABEL),
            "die DoD-Taint-Politik steht hinter allem Vorhandenen"
        );
    }

    /// Die Zelle der Wurzel bleibt der Schalter: `set` erreicht die bereits
    /// montierte Politik sofort.
    #[test]
    fn the_root_mode_cell_stays_the_switch_for_the_installed_policy() -> TestResult {
        let cell = ApprovalModeCell::new(ApprovalMode::Delegated);
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            cell.clone(),
            None,
            AllowRuleSet::new(),
        );
        let registry = chain.install(ExtensionRegistryBuilder::default()).build();
        let handler = Arc::clone(&registry.approval_handlers()[0]);

        assert!(matches!(
            block_on(handler.review(&call("shell.exec")))?,
            ApprovalDecision::AskUser(_)
        ));

        cell.set(ApprovalMode::FullAccess);
        assert!(
            matches!(
                block_on(handler.review(&call("shell.exec")))?,
                ApprovalDecision::Allow
            ),
            "die Umschaltung muss die montierte Registry erreichen"
        );
        Ok(())
    }

    /// Z2c-02: Für jede nicht-interaktive Auflösung hängt die Kette genau
    /// einen [`AskResolutionPolicy`] an — mit dem Label `ask:<auflösung>` und
    /// [`ApprovalHandlerKind::Other`].
    #[test]
    fn every_non_interactive_resolution_installs_its_own_handler() {
        let cases = [
            (AskResolution::RejectTurn, "ask:reject-turn"),
            (AskResolution::BlockJob, "ask:block-job"),
            (AskResolution::Fail, "ask:fail"),
        ];
        for (resolution, label) in cases {
            let chain = ApprovalChain::for_root(
                &config_with(&[]),
                resolution,
                ApprovalModeCell::new(ApprovalMode::Delegated),
                None,
                AllowRuleSet::new(),
            );
            assert_eq!(chain.ask_resolution(), Some(resolution));
            assert_eq!(
                chain.snapshot(),
                vec![
                    (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                    (label, ApprovalHandlerKind::Other),
                    (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
                ],
                "{resolution:?}"
            );
            assert_eq!(chain.handlers().len(), 3, "{resolution:?}");
        }
    }

    /// `Interactive` bekommt keinen — dort antwortet eine Person.
    #[test]
    fn the_interactive_resolution_installs_no_ask_handler() {
        let chain = root_chain(&[], ApprovalMode::Delegated);
        assert_eq!(chain.ask_resolution(), None);
        assert_eq!(
            chain.snapshot(),
            vec![
                (DEFAULT_POLICY_LABEL, ApprovalHandlerKind::DefaultPolicy),
                (DOD_TAINT_POLICY_LABEL, ApprovalHandlerKind::Other),
            ]
        );
    }

    /// Der Handler lehnt **genau** die Aufrufe ab, die sonst eine Rückfrage
    /// auslösten — ein pauschales `Deny` würde jeden Werkzeugaufruf treffen.
    #[test]
    fn the_ask_handler_denies_only_what_would_have_been_asked() -> TestResult {
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Fail,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            AllowRuleSet::new(),
        );
        let handlers = chain.handlers();
        let ask = &handlers[1];

        // `fs.read` steht in `AUTO_APPROVED_TOOLS`: die Standardpolitik sagt
        // `Allow`, also darf auch dieser Handler nicht ablehnen.
        assert!(matches!(
            block_on(ask.review(&call("fs.read")))?,
            ApprovalDecision::Allow
        ));
        // `shell.exec` steht nicht darin: die Standardpolitik fragte, und die
        // Frage kann hier niemand beantworten.
        let decision = block_on(ask.review(&call("shell.exec")))?;
        match decision {
            ApprovalDecision::Deny(reason) => {
                assert!(reason.contains("shell.exec"), "{reason}");
                assert!(reason.contains("fails the run"), "{reason}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Deny, war {other:?}"
                )));
            }
        }
        Ok(())
    }

    /// `FullAccess` fragt nichts — dann lehnt auch die Auflösung nichts ab.
    #[test]
    fn the_ask_handler_stays_silent_when_nothing_would_be_asked() -> TestResult {
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::BlockJob,
            ApprovalModeCell::new(ApprovalMode::FullAccess),
            None,
            AllowRuleSet::new(),
        );
        assert!(matches!(
            block_on(chain.handlers()[1].review(&call("shell.exec")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Die Pflichtliste der Konfiguration zieht denselben Handler nach sich —
    /// sonst bliebe ein `require_approval_for`-Werkzeug in einem Lauf ohne
    /// Antwortfläche unbemerkt erlaubt. Unter `FullAccess` fragt die Liste
    /// nicht, also lehnt auch die Auflösung nichts ab.
    #[test]
    fn the_ask_handler_also_resolves_the_config_policy_list() -> TestResult {
        let chain = ApprovalChain::for_root(
            &config_with(&["fs.read"]),
            AskResolution::RejectTurn,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            AllowRuleSet::new(),
        );
        // Reihenfolge: Config, Default, Ask.
        assert!(matches!(
            block_on(chain.handlers()[2].review(&call("fs.read")))?,
            ApprovalDecision::Deny(_)
        ));
        chain.mode().set(ApprovalMode::FullAccess);
        assert!(matches!(
            block_on(chain.handlers()[2].review(&call("fs.read")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Das Kind erbt die Auflösung und liest seine eigene Folgezelle: ein
    /// Kind, das sich lokal auf `auto` gesetzt hat, wird aufgelöst, während
    /// die Wurzel unter `FullAccess` nichts ablehnt.
    #[test]
    fn a_child_keeps_the_ask_resolution_over_its_own_cell() -> TestResult {
        let root = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Fail,
            ApprovalModeCell::new(ApprovalMode::FullAccess),
            None,
            AllowRuleSet::new(),
        );
        let child = root.for_child();

        assert_eq!(child.ask_resolution(), Some(AskResolution::Fail));
        // Wurzel und Kind stehen auf `FullAccess`: nichts wird aufgelöst.
        assert!(matches!(
            block_on(root.handlers()[1].review(&call("shell.exec")))?,
            ApprovalDecision::Allow
        ));
        assert!(matches!(
            block_on(child.handlers()[1].review(&call("shell.exec")))?,
            ApprovalDecision::Allow
        ));
        // Lokal abgekoppelt auf `auto`: derselbe Aufruf wird nur im Kind
        // aufgelöst.
        child.mode().set(ApprovalMode::Delegated);
        assert!(matches!(
            block_on(root.handlers()[1].review(&call("shell.exec")))?,
            ApprovalDecision::Allow
        ));
        assert!(matches!(
            block_on(child.handlers()[1].review(&call("shell.exec")))?,
            ApprovalDecision::Deny(_)
        ));
        Ok(())
    }

    /// Eine Registry aus den Defaults erhält die regelbewusste
    /// Standardpolitik der Kette statt ihrer regellosen mitgebrachten.
    #[test]
    fn install_over_default_does_not_add_a_second_default_policy() {
        let cell = ApprovalModeCell::new(ApprovalMode::Delegated);
        let chain = ApprovalChain::for_root(
            &config_with(&["fs.write"]),
            AskResolution::Fail,
            cell.clone(),
            None,
            AllowRuleSet::new(),
        );
        // Die Gestalt, die `assemble_registry_for_project` liefert: genau eine
        // `DefaultApprovalPolicy` über derselben Zelle.
        let assembled = ExtensionRegistryBuilder::default()
            .approval_handler(Arc::new(DefaultApprovalPolicy::new(cell)))
            .build();

        let registry = chain.install_over_default(assembled).build();

        // Standardpolitik (aus der Kette) + Config + Ask + DoD-Taint — keine
        // fünfte.
        assert_eq!(registry.approval_handlers().len(), 4);
        assert_eq!(registry.approval_handlers().len(), chain.snapshot().len());
    }

    #[test]
    fn install_over_default_replaces_the_default_with_the_rules_aware_policy() -> TestResult {
        let cell = ApprovalModeCell::new(ApprovalMode::Delegated);
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git status".to_owned()),
            decision: RuleDecision::Allow,
            scope: RuleScope::Project,
        });
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Fail,
            cell.clone(),
            None,
            rules,
        );
        let assembled = ExtensionRegistryBuilder::default()
            .approval_handler(Arc::new(DefaultApprovalPolicy::new(cell)))
            .build();

        let registry = chain.install_over_default(assembled).build();

        // Default und Ask-Auflösung müssen beide die gleiche Regelmenge sehen;
        // eine regellose Default-Policy würde hier stattdessen AskUser liefern.
        assert!(matches!(
            block_on(registry.approval_handlers()[0].review(&shell_call("git status --short")))?,
            ApprovalDecision::Allow
        ));
        assert!(matches!(
            block_on(registry.approval_handlers()[1].review(&shell_call("git status --short")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Eine Registry anderer Gestalt bekommt die Grundlinie trotzdem (samt
    /// DoD-Taint-Politik).
    #[test]
    fn install_over_default_still_adds_the_baseline_to_an_empty_registry() -> TestResult {
        let chain = root_chain(&[], ApprovalMode::Delegated);
        let registry = chain
            .install_over_default(ExtensionRegistryBuilder::default().build())
            .build();

        assert_eq!(registry.approval_handlers().len(), 2);
        assert!(matches!(
            block_on(registry.approval_handlers()[0].review(&call("shell.exec")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    // ── PL-100 Phase 4 (B22, O1): DoD-Taint-Politik in der Kette ─────────────

    /// Befragt `handler` so, wie `check_approval` es in einem Turn tut, in
    /// dem schon ein `dod.*`-Werkzeug (etwa `dod.findings`) lief.
    fn review_tainted(
        handler: &Arc<dyn ApprovalHandler>,
        call: &ToolCall,
    ) -> TestResult<ApprovalDecision> {
        block_on::<ApprovalDecision>(Box::pin(with_review_taint(true, handler.review(call))))
    }

    /// Die DoD-Taint-Politik einer Kette; es muss genau eine darin stehen.
    fn dod_taint_handler(chain: &ApprovalChain) -> TestResult<Arc<dyn ApprovalHandler>> {
        let policies: Vec<Arc<dyn ApprovalHandler>> = chain
            .handlers()
            .into_iter()
            .filter(|handler| handler.label() == DOD_TAINT_POLICY_LABEL)
            .collect();
        let [policy] = policies.as_slice() else {
            return Err(TestError::Unexpected(format!(
                "erwartet genau eine DoD-Taint-Politik, gefunden {}",
                policies.len()
            )));
        };
        Ok(Arc::clone(policy))
    }

    /// Ob irgendein Handler von `handlers` `call` in einem getainteten Turn
    /// zur Rückfrage macht.
    fn any_asks_tainted(
        handlers: &[Arc<dyn ApprovalHandler>],
        call: &ToolCall,
    ) -> TestResult<bool> {
        handlers.iter().try_fold(false, |asks, handler| {
            review_tainted(handler, call)
                .map(|decision| asks || matches!(decision, ApprovalDecision::AskUser(_)))
        })
    }

    /// Entscheidung O1 über die echte Kette: nach `dod.findings` im Turn
    /// fragt `job.stop` im Auto-Modus nach — auch gegen eine gelernte
    /// Allow-Regel —, unter Full Access fragt kein Handler der Kette. Die
    /// Umschaltung über die Zelle der Wurzel wirkt sofort, in beide
    /// Richtungen.
    #[test]
    fn full_access_after_a_dod_query_does_not_ask_for_job_stop_but_auto_does() -> TestResult {
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "job.stop".to_owned(),
            pattern: None,
            decision: RuleDecision::Allow,
            scope: RuleScope::Project,
        });
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            rules,
        );
        let policy = dod_taint_handler(&chain)?;
        let stop = call("job.stop");

        // Auto-Modus ohne DoD-Abfrage im Turn: die Taint-Regel schweigt.
        assert!(matches!(
            block_on(policy.review(&stop))?,
            ApprovalDecision::Allow
        ));
        // Auto-Modus nach `dod.findings`: die Taint-Regel fragt.
        assert!(matches!(
            review_tainted(&policy, &stop)?,
            ApprovalDecision::AskUser(_)
        ));
        assert!(any_asks_tainted(&chain.handlers(), &stop)?);

        // Full Access nach `dod.findings`: kein Handler der Kette fragt, auch
        // nicht für die Host-Eingriffe.
        chain.mode().set(ApprovalMode::FullAccess);
        for tool in ["job.stop", "process.kill", "host.sudo_exec"] {
            for handler in chain.handlers() {
                assert!(
                    matches!(
                        review_tainted(&handler, &call(tool))?,
                        ApprovalDecision::Allow
                    ),
                    "{tool} darf unter Full Access nach einer DoD-Abfrage nicht fragen \
                     ({})",
                    handler.label()
                );
            }
        }

        // Zurück auf `auto`: dieselbe montierte Politik fragt wieder.
        chain.mode().set(ApprovalMode::Delegated);
        assert!(matches!(
            review_tainted(&policy, &stop)?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Das Kind trägt eine eigene DoD-Taint-Politik über seiner Folgezelle:
    /// es folgt der Wurzel live nach Full Access und zurück; ein lokales
    /// `set` im Kind wirkt nur dort.
    #[test]
    fn a_child_dod_taint_policy_follows_the_root_mode_live() -> TestResult {
        let root = root_chain(&[], ApprovalMode::Delegated);
        let child = root.for_child();
        let grandchild = child.for_child_with_mandate(None);
        let stop = call("job.stop");

        for (label, chain) in [("Kind", &child), ("Enkel", &grandchild)] {
            let policy = dod_taint_handler(chain)?;
            assert!(
                matches!(
                    review_tainted(&policy, &stop)?,
                    ApprovalDecision::AskUser(_)
                ),
                "{label}: auto fragt nach einer DoD-Abfrage"
            );
            root.mode().set(ApprovalMode::FullAccess);
            assert!(
                matches!(review_tainted(&policy, &stop)?, ApprovalDecision::Allow),
                "{label}: Full Access der Wurzel erreicht die Taint-Regel"
            );
            root.mode().set(ApprovalMode::Delegated);
        }

        // Ein lokal auf Full Access gesetztes Kind fragt nicht mehr, die
        // Wurzel schon.
        child.mode().set(ApprovalMode::FullAccess);
        assert!(matches!(
            review_tainted(&dod_taint_handler(&child)?, &stop)?,
            ApprovalDecision::Allow
        ));
        assert!(matches!(
            review_tainted(&dod_taint_handler(&root)?, &stop)?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    // ── Contract §2/§4: Freigaberegeln in der Kette ──────────────────────────

    fn shell_call(command: &str) -> ToolCall {
        let mut call = call("shell.exec");
        call.arguments = serde_json::json!({ "command": command });
        call
    }

    /// Eine passende Erlauben-Regel überspringt die Rückfrage der
    /// Standardpolitik, ohne dass die Kette einen zweiten Handler bräuchte.
    #[test]
    fn review_allow_rule_bypasses_default_policys_ask() -> TestResult {
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git status".to_owned()),
            decision: RuleDecision::Allow,
            scope: RuleScope::Project,
        });
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            rules,
        );

        assert!(matches!(
            block_on(chain.handlers()[0].review(&shell_call("git status --short")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Contract §2: Deny gewinnt über eine passende Allow-Regel und über den
    /// Modus `full` — beides würde ohne die Deny-Regel automatisch freigeben.
    /// Unter `full` (fragt nie) lehnt die Regel hart ab statt zu fragen.
    #[test]
    fn review_deny_rule_beats_allow_rule_and_full_access_mode() -> TestResult {
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git push".to_owned()),
            decision: RuleDecision::Allow,
            scope: RuleScope::Global,
        });
        rules.add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git push".to_owned()),
            decision: RuleDecision::Deny,
            scope: RuleScope::Session,
        });
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::FullAccess),
            None,
            rules,
        );

        assert!(matches!(
            block_on(chain.handlers()[0].review(&shell_call("git push origin main")))?,
            ApprovalDecision::Deny(_)
        ));
        chain.mode().set(ApprovalMode::Delegated);
        assert!(matches!(
            block_on(chain.handlers()[0].review(&shell_call("git push origin main")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Ein Kind teilt exakt die Regelmenge der Wurzel (kein `detached()`):
    /// eine über die Wurzel hinzugefügte Regel wirkt sofort auch im Kind.
    #[test]
    fn a_child_shares_exactly_the_parents_rule_set() -> TestResult {
        let root = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            AllowRuleSet::new(),
        );
        let child = root.for_child();

        root.rules().add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git status".to_owned()),
            decision: RuleDecision::Allow,
            scope: RuleScope::Session,
        });

        assert!(
            matches!(
                block_on(child.handlers()[0].review(&shell_call("git status")))?,
                ApprovalDecision::Allow
            ),
            "das Kind muss dieselbe (geteilte) Regelmenge sehen wie die Wurzel"
        );
        assert_eq!(child.rules().snapshot(), root.rules().snapshot());
        Ok(())
    }

    /// Ein Kind bekommt eine Deny-Regel der Wurzel niemals „geschenkt" weg —
    /// sie wirkt dort genauso einschränkend wie in der Wurzel selbst, auch
    /// unter `FullAccess` (dort als harte Ablehnung, weil nie gefragt wird).
    #[test]
    fn a_child_never_loses_a_deny_rule_of_the_parent() -> TestResult {
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "fs.write".to_owned(),
            pattern: None,
            decision: RuleDecision::Deny,
            scope: RuleScope::Global,
        });
        let root = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            ApprovalModeCell::new(ApprovalMode::FullAccess),
            None,
            rules,
        );
        let child = root.for_child();

        assert!(matches!(
            block_on(child.handlers()[0].review(&call("fs.write")))?,
            ApprovalDecision::Deny(_)
        ));
        root.mode().set(ApprovalMode::Delegated);
        assert!(matches!(
            block_on(child.handlers()[0].review(&call("fs.write")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Die Ask-Vorhersage (`AskResolutionPolicy::would_ask`) muss dieselbe
    /// Regelmenge lesen wie die Standardpolitik — sonst würde ein nicht
    /// interaktiver Einstieg eine per Regel freigegebene Anfrage fälschlich
    /// ablehnen (kein Responder kann sie sonst je beantworten).
    #[test]
    fn ask_resolution_prediction_honors_an_allow_rule() -> TestResult {
        let rules = AllowRuleSet::new();
        rules.add(ApprovalRule {
            tool: "shell.exec".to_owned(),
            pattern: Some("git status".to_owned()),
            decision: RuleDecision::Allow,
            scope: RuleScope::Project,
        });
        let chain = ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Fail,
            ApprovalModeCell::new(ApprovalMode::Delegated),
            None,
            rules,
        );
        // Reihenfolge ohne Config-Politik: Default, Ask.
        assert!(matches!(
            block_on(chain.handlers()[1].review(&shell_call("git status --short")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    // ── Runde 5, Teil E: Auto-Modus in der Kette ─────────────────────────────

    use crate::auto_classifier::{
        AutoModeHandle, ClassifierBackend, ClassifierFuture, PrefilterContext,
    };

    /// Backend-Doppel mit fester Antwort.
    struct FixedBackend(&'static str);

    impl ClassifierBackend for FixedBackend {
        fn complete<'a>(&'a self, _system: &'a str, _user: &'a str) -> ClassifierFuture<'a> {
            let reply = self.0.to_owned();
            Box::pin(async move { Ok(reply) })
        }

        fn label(&self) -> String {
            "fixed".to_owned()
        }
    }

    fn auto_chain(reply: Option<&'static str>) -> ApprovalChain {
        let mode = ApprovalModeCell::new(ApprovalMode::Delegated);
        let handle = AutoModeHandle::new(
            mode.clone(),
            PrefilterContext::new(
                std::path::PathBuf::from("/work/project"),
                harw_sandbox::ExtraRootsCell::new(),
                harw_authority::NetworkScope::empty(),
                None,
            ),
        );
        if let Some(reply) = reply {
            handle.install_backend(Arc::new(FixedBackend(reply)));
        }
        ApprovalChain::for_root(
            &config_with(&[]),
            AskResolution::Interactive,
            mode,
            None,
            AllowRuleSet::new(),
        )
        .with_auto_mode(handle)
    }

    fn run_on_runtime<T>(future: ExtFuture<'_, T>) -> TestResult<T> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|error| TestError::Unexpected(format!("Laufzeit: {error}")))?;
        Ok(runtime.block_on(future))
    }

    #[test]
    fn with_auto_mode_lets_the_classifier_allow_in_the_root() -> TestResult {
        let chain = auto_chain(Some(r#"{"decision":"allow","category":"t","reason":"r"}"#));
        assert!(chain.auto_mode().is_some());
        assert!(matches!(
            run_on_runtime(chain.handlers()[0].review(&shell_call("cargo test")))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    #[test]
    fn with_auto_mode_asks_without_a_classifier_in_the_root() -> TestResult {
        let chain = auto_chain(None);
        assert!(matches!(
            run_on_runtime(chain.handlers()[0].review(&shell_call("cargo test")))?,
            ApprovalDecision::AskUser(_)
        ));
        Ok(())
    }

    /// Kind ohne Pausenrecht: `ask` wird zur Ablehnung mit Grund.
    #[test]
    fn a_child_denies_with_reason_instead_of_asking_in_auto_mode() -> TestResult {
        let child = auto_chain(None).for_child();
        assert!(child.auto_mode().is_some());
        match run_on_runtime(child.handlers()[0].review(&shell_call("cargo test")))? {
            ApprovalDecision::Deny(reason) => {
                assert!(reason.contains("nicht pausieren"), "{reason}");
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "erwartet Deny, war {other:?}"
            ))),
        }
    }

    /// Runde 6, Teil A1: an der Wurzel (TUI, darf fragen) wird ein `deny`
    /// des Klassifizierers zur Rückfrage; der Grund steht im Protokoll unter
    /// der Id des Aufrufs (der Freigabedialog zeigt ihn). Ein Kind ohne
    /// Freigabe-Kanal bekommt weiter ein hartes `Deny` mit Grund.
    #[test]
    fn a_classifier_deny_asks_in_the_root_and_denies_in_a_child_without_relay() -> TestResult {
        let reply = r#"{"decision":"deny","category":"exfiltration","reason":"verschiebt nach ~"}"#;
        let chain = auto_chain(Some(reply));
        let root_call = shell_call("cargo publish");
        assert!(matches!(
            run_on_runtime(chain.handlers()[0].review(&root_call))?,
            ApprovalDecision::AskUser(_)
        ));
        let logged = chain
            .auto_mode()
            .and_then(|auto| auto.log().verdict_for(root_call.id.as_str()))
            .ok_or(TestError::Missing("Protokolleintrag der Wurzel"))?;
        assert_eq!(logged.dialog_reason(), "exfiltration – verschiebt nach ~");
        assert!(logged.escalated);

        let child = chain.for_child();
        match run_on_runtime(child.handlers()[0].review(&shell_call("cargo publish")))? {
            ApprovalDecision::Deny(reason) => {
                assert!(reason.contains("verschiebt nach ~"), "{reason}");
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "erwartet Deny, war {other:?}"
            ))),
        }
    }

    /// Runde 7, Teil A6: Backend, das nur mit Kind-Auftrag im Prompt erlaubt.
    struct MandateBackend;

    impl ClassifierBackend for MandateBackend {
        fn complete<'a>(&'a self, _system: &'a str, user: &'a str) -> ClassifierFuture<'a> {
            let reply = if user.contains("Auftrag dieses Kind-Agenten") && user.contains("PDF") {
                r#"{"decision":"allow","category":"mandate","reason":"vom Auftrag verlangt"}"#
            } else {
                r#"{"decision":"deny","category":"zielabweichung","reason":"Zielabweichung"}"#
            };
            Box::pin(async move { Ok(reply.to_owned()) })
        }

        fn label(&self) -> String {
            "mandate".to_owned()
        }
    }

    #[test]
    fn a_child_chain_with_mandate_judges_against_the_childs_task() -> TestResult {
        let chain = auto_chain(None);
        let handle = chain
            .auto_mode()
            .ok_or(TestError::Missing("Auto-Modus der Kette"))?;
        handle.install_backend(Arc::new(MandateBackend));
        let build = shell_call("latexmk -pdf paper.tex");

        let without = chain.for_child();
        assert!(matches!(
            run_on_runtime(without.handlers()[0].review(&build))?,
            ApprovalDecision::Deny(_)
        ));
        let with =
            chain.for_child_with_mandate(Some(harw_extension_api::auto_mode::ChildMandate::new(
                "uia-latex-writer",
                "Baue das PDF aus paper.tex",
            )));
        assert!(matches!(
            run_on_runtime(with.handlers()[0].review(&build))?,
            ApprovalDecision::Allow
        ));
        Ok(())
    }

    /// Regression (Nutzerbefund 2026-09-24): unter „Freigabe: full" kam ein
    /// „Befehl ausführen?"-Dialog mit „Auto-Modus: privilege-escalation" —
    /// ein Kind war auf `auto` gedeckelt, der Vorfilter schlug bei `sudo` an
    /// und die Frage lief über das Kind-Relais in die TUI. Unter `FullAccess`
    /// dürfen weder Wurzel noch Kind (auch mit Relais) den Klassifizierer
    /// befragen oder fragen.
    #[test]
    fn full_access_never_consults_the_classifier_in_root_or_child() -> TestResult {
        let reply = r#"{"decision":"deny","category":"exfiltration","reason":"nein"}"#;
        let chain = auto_chain(Some(reply));
        let handle = chain
            .auto_mode()
            .ok_or(TestError::Missing("Auto-Modus der Kette"))?
            .clone();
        handle.set_child_relay_available(true);
        chain.mode().set(ApprovalMode::FullAccess);

        let child = chain.for_child();
        for (label, handlers) in [("Wurzel", chain.handlers()), ("Kind", child.handlers())] {
            for probe in [
                shell_call("sudo apt-get install -y ripgrep"),
                shell_call("cargo publish"),
                call("process.kill"),
                call("host.sudo_exec"),
            ] {
                for handler in &handlers {
                    assert!(
                        matches!(
                            run_on_runtime(handler.review(&probe))?,
                            ApprovalDecision::Allow
                        ),
                        "{label}: {} darf unter FullAccess nicht fragen",
                        probe.name.as_str()
                    );
                }
                assert!(
                    handle.log().verdict_for(probe.id.as_str()).is_none(),
                    "{label}: der Klassifizierer darf unter FullAccess nicht laufen"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn always_ask_tools_stay_ask_with_auto_mode() -> TestResult {
        let chain = auto_chain(Some(r#"{"decision":"allow"}"#));
        for tool in harw_registry_defaults::ALWAYS_ASK_TOOLS {
            assert!(
                matches!(
                    run_on_runtime(chain.handlers()[0].review(&call(tool)))?,
                    ApprovalDecision::AskUser(_)
                ),
                "{tool}"
            );
        }
        Ok(())
    }
}
