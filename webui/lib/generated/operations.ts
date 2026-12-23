// ACHTUNG: automatisch erzeugte Datei — nicht von Hand bearbeiten.
//
// Erzeugt von `cargo xtask webui types` aus den `Surface::Web`-Deklarationen
// im Rust-Quelltext (siehe xtask/src/webui.rs für die Extraktionsregeln).
// Bei Abweichung schlägt `cargo xtask webui types --check` fehl — das ist
// das CI-Gate für diese Datei.
//
// Neu erzeugen: `cargo xtask webui types`

export type PermissionTier = "Observer" | "Operator" | "Maintainer" | "Owner";
export type ApprovalPolicy =
  | "None"
  | "Always"
  | "RequireForScope"
  | "RequireForEffect"
  | "RequireForRiskClass";
export type HttpMethod = "GET" | "POST";

export interface WebRouteDescriptor {
  readonly operation: string;
  readonly path: string;
  readonly method: HttpMethod;
  readonly permission: PermissionTier;
  readonly approval: ApprovalPolicy;
}

export const WEB_ROUTES: readonly WebRouteDescriptor[] = [
  // Zeigt Agenten und Jobs eines laufenden Chats. Nur lesend.
  { operation: "agents.graph", path: "/api/agents/graph", method: "POST", permission: "Observer", approval: "None" },
  // Analysiert den Workspace bottom-up über read-only Analyst-Kindagenten.
  { operation: "analyze", path: "/api/analyze", method: "POST", permission: "Operator", approval: "None" },
  // Listet alle offenen Genehmigungsanfragen. Autorisiert nichts.
  { operation: "approval.pending", path: "/api/approval-pending", method: "GET", permission: "Observer", approval: "None" },
  // Löst eine offene Genehmigungsanfrage anhand einer menschlichen Entscheidung auf. Autorisiert selbst nichts.
  { operation: "approval.resolve", path: "/api/approval-resolve", method: "POST", permission: "Operator", approval: "None" },
  // Verbindet eine bestätigte Browsersitzung mit dem persönlichen UIA-Gerät.
  { operation: "assistant.client", path: "/api/assistant", method: "POST", permission: "Operator", approval: "None" },
  // Inspiziert einen dauerhaft gespeicherten Job.
  { operation: "attach", path: "/api/attach", method: "GET", permission: "Operator", approval: "None" },
  // Zeigt den aktuellen git-Diff des Workspaces.
  { operation: "diff", path: "/api/diff", method: "GET", permission: "Observer", approval: "None" },
  // Beantwortet eine gebundene Frage durch einen read-only Explorer-Kindagenten.
  { operation: "explore", path: "/api/explore", method: "GET", permission: "Operator", approval: "None" },
  // Listet die konfigurierten Kanäle (z. B. Telegram) mit Art, Aktiv-Status, Transport und Mandantenbindung — nie Tokens. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.channels.list", path: "/api/gateway/channels", method: "GET", permission: "Maintainer", approval: "None" },
  // Erklärt, wie ein Operator einen Kanal (Telegram) anbindet und koppelt, und zeigt den aktuellen Konfigurationsstand — nie Tokens. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.channels.connect_info", path: "/api/gateway/channels/connect-info", method: "GET", permission: "Maintainer", approval: "None" },
  // Listet die Verbindungen des Gateways (Prinzipal, Mandant, Caps, angehängte Sitzungen). Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.connections.list", path: "/api/gateway/connections", method: "GET", permission: "Maintainer", approval: "None" },
  // Widerruft eine Gateway-Verbindung (beendet auch ihre laufenden Werkzeugaufrufe). Fragt jedes Mal nach. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.connections.revoke", path: "/api/gateway/connections/revoke", method: "POST", permission: "Owner", approval: "Always" },
  // Versetzt das Gateway in Draining: neue Turns und Werkzeugaufrufe werden abgelehnt, laufende enden regulär. Fragt jedes Mal nach. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.drain", path: "/api/gateway/drain", method: "POST", permission: "Owner", approval: "Always" },
  // Diagnose der Gateway-Kommunikation in einem Aufruf: läuft der Gateway-Daemon (PID), welche Sockets unter dem harw-Home existieren (Socket, veraltete normale Datei, fehlt) und ob sie Verbindungen annehmen, Größe der Logdateien und eine kurze Problemliste. Use this instead of ps/ls/tail through the shell. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.health", path: "/api/gateway/health", method: "GET", permission: "Maintainer", approval: "None" },
  // Listet die Listener des Gateways (Art, Adresse, aktiv). Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.listeners.list", path: "/api/gateway/listeners", method: "GET", permission: "Maintainer", approval: "None" },
  // Schaltet einen konfigurierten Gateway-Listener ein oder aus. Fragt jedes Mal nach. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.listeners.set", path: "/api/gateway/listeners/set", method: "POST", permission: "Owner", approval: "Always" },
  // Zeigt das Ende der harw-Logdateien (Standard 50, max. 500 Einträge je Datei), optional nach Level und Text gefiltert; wiederholte Zeilen werden mit Anzahl zusammengefasst (×312 …), Geheimnisse geschwärzt. Use this instead of ps/ls/tail through the shell. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.logs", path: "/api/gateway/logs", method: "GET", permission: "Maintainer", approval: "None" },
  // Listet die vom Gateway gehosteten Sitzungen (Zustand, Titel, Mandant, angehängte Clients, Modell). Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.sessions.list", path: "/api/gateway/sessions", method: "GET", permission: "Maintainer", approval: "None" },
  // Zeigt den Zustand des Gateways (Sitzungs-Host): Epoche, Draining, Verbindungen, Sitzungen, laufende Turns, Listener, Werkzeuge, Sandbox. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.status", path: "/api/gateway/status", method: "GET", permission: "Maintainer", approval: "None" },
  // Listet die Werkzeuge, die das Gateway ausführt, und die Werkzeug-Freigaben der verbundenen Agenten. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.tools.list", path: "/api/gateway/tools", method: "GET", permission: "Maintainer", approval: "None" },
  // Ersetzt die Werkzeug-Freigabe eines Agenten innerhalb seiner Obergrenze. Fragt jedes Mal nach. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.tools.grant", path: "/api/gateway/tools/grant", method: "POST", permission: "Owner", approval: "Always" },
  // Entzieht einem Agenten (und seinen Delegierten) Werkzeuge. Fragt jedes Mal nach. Use this instead of running `harw gateway …`/`harw channel …` through `shell.exec`; the `harw` binary is not available inside the sandbox.
  { operation: "gateway.tools.narrow", path: "/api/gateway/tools/narrow", method: "POST", permission: "Owner", approval: "Always" },
  // Ziel verwalten: setzen, schärfen, Kriterien und Invarianten ergänzen, gegen den Plan bewerten.
  { operation: "goal", path: "/api/goal", method: "POST", permission: "Operator", approval: "Always" },
  // Listet alle verfügbaren /-Befehle mit Zusammenfassung.
  { operation: "help", path: "/api/help", method: "GET", permission: "Observer", approval: "None" },
  // Zeigt Metadaten eines AuthHub-Schlüssels (Zustand, Profil) — nie Schlüsselmaterial.
  { operation: "infra.auth.keys.describe", path: "/api/infra/auth/keys/describe", method: "GET", permission: "Observer", approval: "None" },
  // Rotiert einen AuthHub-Schlüssel (neue Version). Irreversibel, nur für Owner.
  { operation: "infra.auth.keys.rotate", path: "/api/infra/auth/keys/rotate", method: "POST", permission: "Owner", approval: "Always" },
  // Zeigt Gesundheit und Version der konfigurierten Infrastruktur-Daemons.
  { operation: "infra.health", path: "/api/infra/health", method: "GET", permission: "Observer", approval: "None" },
  // Zeigt, welche Infrastruktur-Daemons konfiguriert und erreichbar sind.
  { operation: "infra.status", path: "/api/infra/status", method: "GET", permission: "Observer", approval: "None" },
  // Listet Intent-Cycle-Aufträge des gebundenen Workspaces (Zustand, Objective, Sequenz, offene Beobachtungen).
  { operation: "intent_cycle.list", path: "/api/intent-cycle/list", method: "GET", permission: "Observer", approval: "None" },
  // Startet einen dauerhaften, nur lesenden Intent-Zyklus mit deterministischer Abnahmeprüfung.
  { operation: "intent_cycle.start", path: "/api/intent-cycle/start", method: "POST", permission: "Operator", approval: "Always" },
  // Zeigt Zustand, Fortschritt, abgedeckte Kriterien und Endzustand eines Intent-Zyklus.
  { operation: "intent_cycle.status", path: "/api/intent-cycle/status", method: "GET", permission: "Observer", approval: "None" },
  // Bricht einen Intent-Zyklus über den dauerhaften Job-Abbruch ab.
  { operation: "intent_cycle.stop", path: "/api/intent-cycle/stop", method: "POST", permission: "Operator", approval: "Always" },
  // Zeigt Freigabemodus, Allow-/Deny-Regeln und Arbeitsverzeichnisse; erlaubt, sie zu ändern.
  { operation: "permissions", path: "/api/permissions", method: "POST", permission: "Operator", approval: "Always" },
  // Plan verwalten: anlegen, Knoten pflegen, Wellen und Bereitschaft lesen, abgleichen.
  { operation: "plan", path: "/api/plan", method: "POST", permission: "Operator", approval: "Always" },
  // Zeigt Projekte und ihr Gedächtnis und ändert sie nach einer Bestätigung.
  { operation: "project.client", path: "/api/projects", method: "POST", permission: "Owner", approval: "None" },
  // Listet alle laufenden Jobs und Kindprozesse.
  { operation: "ps", path: "/api/ps", method: "GET", permission: "Observer", approval: "None" },
  // Recherchiert eine allgemeine Frage (Technik, Markt, Dokumente) über einen read-only Kindagenten.
  { operation: "research", path: "/api/research", method: "GET", permission: "Operator", approval: "None" },
  // Recherchiert Dependency-Fakten (Versionen, MSRV, Features) über einen read-only Kindagenten; --generic bzw. ecosystem=<x> für andere Ökosysteme.
  { operation: "research_deps", path: "/api/research-deps", method: "GET", permission: "Operator", approval: "None" },
  // Recherchiert eine gebundene Frage im Web über einen read-only Kindagenten.
  { operation: "research_web", path: "/api/research-web", method: "GET", permission: "Operator", approval: "None" },
  // Listet Zustandswechsel der DoD-Sensoren. Nur lesend.
  { operation: "security.events.list", path: "/api/security/events", method: "GET", permission: "Operator", approval: "None" },
  // Listet die neuesten DoD-Befunde. Nur lesend.
  { operation: "security.findings.list", path: "/api/security/findings", method: "GET", permission: "Operator", approval: "None" },
  // Listet den aufgezeichneten Verlauf von Einfrieren und Freigabe. Nur lesend.
  { operation: "security.freeze.list", path: "/api/security/freeze", method: "GET", permission: "Operator", approval: "None" },
  // Listet die Zählerstände der DoD-Sensoren. Nur lesend.
  { operation: "security.samples.list", path: "/api/security/samples", method: "GET", permission: "Operator", approval: "None" },
  // Listet die neuesten Modell-Urteile zu DoD-Befunden. Nur lesend.
  { operation: "security.verdicts.list", path: "/api/security/verdicts", method: "GET", permission: "Operator", approval: "None" },
  // Zeigt aktuellen Session- und Turn-Status.
  { operation: "status", path: "/api/status", method: "GET", permission: "Observer", approval: "None" },
  // Bricht einen laufenden Job kontrolliert ab.
  { operation: "stop", path: "/api/stop", method: "POST", permission: "Operator", approval: "Always" },
  // Zeigt dauerhafte Job-Zusammenfassung; Approval- und Diff-Daten lokal nicht verfügbar.
  { operation: "work", path: "/api/work", method: "GET", permission: "Observer", approval: "None" },
  // Startet einen dauerhaften WorkDriver-Lauf für das aktive Ziel oder einen eigenständigen Plan.
  { operation: "work_driver.enqueue", path: "/api/work-driver/enqueue", method: "POST", permission: "Operator", approval: "Always" },
  // Zeigt Runde, Worker, Verifikation, Verbrauch und letztes Bewerter-Urteil eines WorkDriver-Laufs.
  { operation: "work_driver.status", path: "/api/work-driver/status", method: "GET", permission: "Observer", approval: "None" },
  // Bricht einen WorkDriver-Lauf über den dauerhaften Job-Abbruch ab.
  { operation: "work_driver.stop", path: "/api/work-driver/stop", method: "POST", permission: "Operator", approval: "Always" },
] as const;
