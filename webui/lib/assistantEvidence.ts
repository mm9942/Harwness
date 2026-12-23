// Read-only views. The browser never receives an answer scope or raw ticket.
import { isToken } from "./assistant";

export const checks = {
  local_configuration_valid: "Lokale Konfiguration gültig",
  auth_file_private: "Anmeldedatei privat",
  local_storage_ready: "Lokaler Speicher bereit",
  configured_model_available: "Modell lokal konfiguriert und verfügbar",
  configured_uia_installed: "UIA installiert",
};

// The further rows of a recurring setup check.
export const healthChecks = {
  gateway_service: "Gateway-Dienst",
  local_listener: "Lokaler Anschluss",
  update: "Aktualisierung",
  access_expiry: "Ablauf von Zugriffen",
  onion_identity: "Private Adresse",
  configuration: "Konfiguration",
  setup_steps: "Einrichtungsschritte",
};

export const healthStates = {
  pass: "In Ordnung",
  warn: "Warnung",
  fail: "Fehler",
  unknown: "Unbekannt",
  absent: "Nicht vorhanden",
};

export const healthReasons = {
  running: "Läuft",
  stopped: "Angehalten",
  not_installed: "Nicht installiert",
  foreign_service: "Der Dienst gehört nicht zu dieser Installation",
  listening: "Der Anschluss ist offen",
  not_listening: "Der Anschluss ist nicht offen",
  not_configured: "Nicht eingerichtet",
  up_to_date: "Aktuell",
  update_available: "Eine neuere Version ist verfügbar",
  update_dismissed: "Eine neuere Version wurde zurückgestellt",
  not_checked: "Noch nicht geprüft",
  stale: "Die letzte Prüfung ist veraltet",
  other_channel: "Die letzte Prüfung gilt für einen anderen Kanal",
  check_failed: "Die Prüfung ist fehlgeschlagen",
  no_expiry: "Kein Ablauf",
  not_soon: "Kein Zugriff endet in den nächsten 30 Tagen",
  expires_soon: "Ein Zugriff endet bald",
  ready: "Eingerichtet",
  managed: "Wird verwaltet",
  incomplete: "Unvollständig",
  unchanged: "Entspricht dem freigegebenen Stand",
  drifted: "Weicht vom freigegebenen Stand ab",
  no_plan: "Kein Einrichtungsplan",
  settled: "Die Belege melden kein Problem",
  step_running: "Ein Schritt läuft",
  step_failed: "Ein Schritt ist fehlgeschlagen",
  step_uncertain: "Das Ergebnis eines Schritts ist unbekannt",
  unreadable: "Nicht lesbar",
};

export const healthExpiries = {
  days30: "innerhalb von 30 Tagen",
  days7: "innerhalb von 7 Tagen",
  day1: "innerhalb eines Tages",
};

export const effects = {
  replaces_selection: "Bisherige Auswahl ersetzen",
  personal_context_on_next_start: "Persönlichen Kontext beim nächsten Start laden",
};

// The kinds besides the selection of an assistant.
export const proposalTitles = {
  select_model: "Dieses Modell ab dem nächsten Start als Profilstandard verwenden?",
  check_provider: "Diesen Anbieter einmal nach seiner Modellliste fragen?",
  check_gateway: "Das Gateway auf dem Rechner prüfen?",
  repair_step: "Vorgeschlagene Reparatur",
};

// The only steps which are offered as a repair.
const repairs = ["protect_home", "gateway_service", "tools_mcp", "web_access"] as const;

export const proposalEffects = {
  replaces_selection: effects.replaces_selection,
  remote_processor: "Externer Anbieter",
  sends_credential: "Hinterlegte Zugangsdaten senden",
};

export const setupPlans = {
  not_started: "Es wurde noch kein Einrichtungsplan begonnen.",
  active: "In Arbeit",
  complete: "Abgeschlossen",
  cancelled: "Abgebrochen",
  stale: "Gehört zu einem früheren Stand dieser Installation, zum Beispiel vor einem Update",
  unknown: "Der Einrichtungsplan konnte nicht gelesen werden.",
};

export const setupTopologies = {
  this_computer: "Dieser Rechner",
  this_computer_with_gateway: "Dieser Rechner mit Gateway",
  personal_assistant: "Persönlicher Assistent",
  personal_assistant_with_devices: "Persönlicher Assistent mit Geräten",
};

export const stepTitles = {
  protect_home: "Datenordner schützen",
  bootstrap: "Grundeinrichtung anlegen",
  select_model: "Modell wählen",
  select_uia: "Assistenten wählen",
  check_provider: "Modellanbieter testen",
  check_gateway: "Gateway testen",
  check_device: "Gerät testen",
  handoff: "Einrichtungsstand teilen",
  gateway_service: "Gateway als Dienst betreiben",
  onion_identity: "Private Adresse anlegen",
  enroll_device: "Gerät registrieren",
  device_membership: "Mitgliedschaft des Geräts bestätigen",
  provision_assistant: "Persönlichen Assistenten einrichten",
  memory_space: "Gedächtnisbereich einrichten",
  trust_project: "Projekt vertrauen",
  tools_mcp: "Werkzeugserver prüfen",
  web_access: "Browserzugang prüfen",
};

// Why the step exists and what its reviewed plan changes.
export const stepDetails = {
  protect_home: "Nur dein Konto darf die Daten von harw lesen. Schränkt die Rechte des Ordners ein.",
  bootstrap: "harw braucht sein Profil und seine Konfiguration. Legt die fehlenden Dateien an.",
  select_model: "Für Antworten ist ein Modell nötig. Ändert das Standardmodell des Profils ab dem nächsten Start.",
  select_uia: "Legt fest, welcher Assistent startet. Ändert den Standardassistenten des Profils ab dem nächsten Start.",
  check_provider: "Bestätigt, dass der Anbieter das Modell anbietet. Nutzt die Zugangsdaten und ändert nichts.",
  check_gateway: "Bestätigt, dass das Gateway auf dem Rechner antwortet. Ändert nichts.",
  check_device: "Bestätigt, dass ein registriertes Gerät berechtigt ist. Ändert nichts.",
  handoff: "Lässt registrierte Geräte diesen Stand lesen. Speichert eine Notiz im Notizbuch des Assistenten.",
  gateway_service: "Hält den Assistenten erreichbar. Installiert und startet einen Dienst nur für dein Konto.",
  onion_identity: "Geräte brauchen sie zum Verbinden. Legt die Identität des Gateways einmalig an und veröffentlicht nichts.",
  enroll_device: "Nur registrierte Geräte dürfen sich verbinden. Lässt ein wartendes Gerät mit den geringsten Rechten zu.",
  device_membership: "Das Gateway muss das Gerät als deines kennen. Stellt die Mitgliedschaft aus, aber keinen Zugriff auf einen Assistenten.",
  provision_assistant: "Gibt dir einen dauerhaften Assistenten. Legt seine Instanz an, aber keinen Zugriff für ein Gerät.",
  memory_space: "Der Assistent kann damit Wissen behalten. Legt einen privaten Bereich an und wählt ihn für ein Gerät aus.",
  trust_project: "Projekteinstellungen werden nur aus vertrauten Ordnern geladen. Vertraut genau dem geprüften Inhalt eines Ordners.",
  tools_mcp: "Zeigt, ob eingetragene Werkzeugserver nutzbar sind. Kann einen Server aktivieren, startet aber keinen.",
  web_access: "Bestätigt, dass die Verwaltungsseite eingerichtet ist und auf dem Rechner antwortet. Ändert nichts.",
};

export const stepStates = {
  draft: "Noch nicht offen",
  preflight: "Noch nicht geprüft",
  awaiting_input: "Braucht eine Auswahl",
  awaiting_approval: "Braucht eine Freigabe",
  ready: "Kann geplant werden",
  running: "Läuft",
  verifying: "Ergebnis noch nicht bestätigt",
  verified: "Bestätigt",
  blocked: "Blockiert",
  failed: "Fehlgeschlagen",
  uncertain: "Ergebnis unbekannt",
  skipped: "Übersprungen",
  unsupported: "Dort nicht verfügbar",
};

export const stepReasons = {
  dependency_open: "Ein anderer Schritt kommt zuerst.",
  dependency_skipped: "Ein benötigter Schritt wurde übersprungen.",
  dependency_unsupported: "Ein benötigter Schritt ist auf dem Rechner nicht verfügbar.",
  platform_unsupported: "Der Rechner kann diesen Schritt nicht ausführen.",
  input_required: "Der Operator muss das Ziel auswählen.",
  local_check_pending: "Die lokale Prüfung fehlt noch.",
  local_check_failed: "Die lokale Prüfung ist fehlgeschlagen.",
  already_satisfied: "Das war bereits eingerichtet.",
  receipt_only: "Nur der gespeicherte Beleg bestätigt das. Der aktuelle Zustand ist nicht vergleichbar.",
  drift: "Seit der letzten Prüfung geändert.",
  probe_negative: "Der letzte Test ist fehlgeschlagen.",
  effect_observed: "Die Änderung ist sichtbar, ihr Ergebnis aber noch nicht bestätigt.",
  outcome_unknown: "Das Ergebnis ist unbekannt. Prüfe es auf dem Rechner, bevor du es erneut versuchst.",
  receipt_unavailable: "Der Beleg ist nicht lesbar. Prüfe es auf dem Rechner, bevor du es erneut versuchst.",
};

export const stepActions = {
  nothing: "Nichts zu tun.",
  wait: "Noch nichts zu tun.",
  operator: "Plane und bestätige diesen Schritt auf dem Rechner.",
  reconcile: "Kläre das offene Ergebnis auf dem Rechner. Starte den Schritt nicht erneut.",
  repair: "Behebe die Ursache auf dem Rechner und prüfe dann erneut.",
};

export const stepTargets = {
  this_computer: "Rechner",
  gateway: "Gateway",
  device: "Gerät",
  assistant: "Assistent",
  memory: "Gedächtnis",
  project: "Projekt",
  web: "Browserzugang",
};

type StepId = keyof typeof stepTitles;
export type SetupStep = {
  id: StepId; required: boolean; state: keyof typeof stepStates; reason: keyof typeof stepReasons | null;
  observed_at: string | null; target: keyof typeof stepTargets; action: keyof typeof stepActions;
  // Text for the operator of that computer. The browser cannot run it.
  command: string | null; recheckable: boolean;
};
// The counts are null when nothing is planned or known, never zero.
export type SetupSteps = {
  observed_at: string; state: keyof typeof setupPlans; topology: keyof typeof setupTopologies | null;
  done: number | null; total: number | null; steps: SetupStep[];
  // Leads to a usable plan where there is none. Also only text.
  command: string | null;
  // How the operator lets the model see these results. An older gateway omits
  // it, and then no setup question is offered.
  question_approval?: string;
};

export type ExtendedHealth = {
  rows: {
    check: keyof typeof healthChecks; state: keyof typeof healthStates; reason: keyof typeof healthReasons;
    // Text for the operator of that computer, only for a warning or an error.
    command: string | null;
  }[];
  expires_within?: keyof typeof healthExpiries;
  latest_version?: string;
};

// Without `extended` nothing further was checked or sent.
type Health = Record<keyof typeof checks, boolean> & { observed_at: string; extended?: ExtendedHealth };
// A comparison for the local operator. The browser can neither approve nor apply it.
type Comparison = { review_key: string; expires_at: string; valid_ms: number };
export type SelectionProposal = Comparison & Record<keyof typeof effects, boolean> & {
  kind?: undefined; definition: string;
};
// The command is fixed text. Its values stay separate.
export type PreparedProposal = Comparison & { command: string } & (
  | { kind: "select_model"; provider: string; model: string; replaces_selection: boolean; remote_processor: boolean }
  | { kind: "check_provider"; provider: string; model: string; remote_processor: boolean; sends_credential: boolean }
  | { kind: "check_gateway" }
  | { kind: "repair_step"; repair: (typeof repairs)[number] }
);
// A newer host may offer a kind which this version cannot explain.
export type Proposal = SelectionProposal | PreparedProposal | { kind: "unsupported" };
export type Setup = { status: "unavailable" } | {
  status: "ready";
  // Without `steps` the host is older or does not share its plan here.
  handoff: {
    handed_off_at: string; health: Health | null; proposal?: Proposal | null; steps?: SetupSteps;
  } | null;
};

export const advice = {
  monitor_only: "Weiter beobachten",
  review_coverage: "Überwachungsabdeckung prüfen",
  inspect_controls: "Schutzmaßnahmen prüfen",
  awaiting_owner: "Entscheidung des Eigentümers ausstehend",
};

export const actions = {
  freeze: "Prozesse anhalten",
  thaw: "Prozesse fortsetzen",
  isolate_network: "Netzwerk sperren",
  lift_isolation: "Netzwerk freigeben",
  kill_process_tree: "Prozesse beenden",
};

// The two operations without an own text name their action.
export const operations = {
  verify_evidence: "Belege prüfen",
  reconcile_receipt: "Originalbeleg klären",
  classification: "Mit freigegebener normaler Aktivität vergleichen",
  human_question: "Offene Frage prüfen",
  enforcement_proposal: "Schutzmaßnahme erwägen",
};

export const consequences = {
  no_target_change: "keine Änderung am Ziel",
  triage_routing_only: "nur der Weg der Prüfung ändert sich",
  pauses_processes: actions.freeze,
  resumes_processes: actions.thaw,
  blocks_network: actions.isolate_network,
  restores_network: actions.lift_isolation,
  ends_processes: actions.kill_process_tree,
};

export const reversibilities = {
  not_applicable: "nichts rückgängig zu machen",
  reversible: "umkehrbar",
  irreversible: "nicht umkehrbar",
};

export const approvals = {
  owner_review: "deine Prüfung",
  operator_answer: "eine Antwort auf die Originalfrage",
  signed_operator_action: "eine unterschriebene Operatoraktion",
};

export const progress = {
  open: "offen",
  underway: "läuft",
  completed: "abgeschlossen, nicht bestätigt",
  verified: "bestätigt",
  failed: "fehlgeschlagen",
  uncertain: "Ausgang unklar",
};

export const uncertainties = {
  source_gap: "Lücke in der Quelle",
  sensor_unbound: "Sensor nicht bestätigt",
  coverage_incomplete: "Abdeckung unvollständig",
  indirect_basis: "nicht direkt beobachtet",
  target_unknown: "Ziel unbekannt",
  receipt_unresolved: "Beleg ungeklärt",
};

export const sources = {
  finding_record: "Befund",
  sensor_coverage: "Sensorabdeckung",
  live_containment: "Aktueller Zustand des Ziels",
  defense_receipt: "Schutzbeleg",
  triage_verdict: "Prüfergebnis",
  operator_answer: "Operatorantwort",
  preserved_snapshot: "Gesicherter Beleg",
  isolated_analysis: "Isolierte Auswertung",
};

export const answers = {
  allow_current: "Erlaubt, Prüfung übersprungen",
  treat_as_low: "Als niedrig behandelt",
  treat_normally: "Normal geprüft",
};

export const preferences = {
  evidence_first: "Belege zuerst",
  summary_first: "Zusammenfassung zuerst",
  explain_impact: "Auswirkungen erklären",
  explain_uncertainty: "Unsicherheit erklären",
};

export const targetClasses = {
  job_cgroup: "ein einzelner Auftrag",
  service_group: "ein Dienst, eine App oder ein Container",
  shared_group: "eine Gruppe mit mehreren Diensten",
  unsupported: "eine nicht unterstützte Art",
};

export const protectedTargets = {
  defense_service: "Sicherheitsdienst",
  system_service: "Systemdienst",
  init: "Startprozess des Systems",
  user_manager: "Dienstverwaltung des Benutzers",
  user_session: "Benutzersitzung",
};

// All ten. One that the server left out is unknown.
export const limits = {
  freeze_requested: "Anhalten angefordert",
  kernel_frozen: "Prozesse angehalten",
  warden_marker: "Haltemarkierung des Sicherheitsdienstes",
  network_ingress: "Sperre für eingehende Verbindungen",
  network_egress: "Sperre für ausgehende Verbindungen",
  filesystem: "Begrenzung des Dateizugriffs",
  ipc: "Begrenzung des Kontakts zu anderen Programmen",
  devices: "Begrenzung des Gerätezugriffs",
  inherited_handles: "Begrenzung bereits geöffneter Dateien",
  prior_side_effects: "Eindämmung früherer Auswirkungen",
};

export const limitStates = { applied: "Aktiv", not_applied: "Nicht aktiv", unknown: "Unbekannt" };

// Only a readback makes a step applied.
export const doneSteps = {
  freeze: "erledigt. Ein neuer Blick auf das Ziel zeigt angehaltene Prozesse.",
  isolate_network: "erledigt. Ein neuer Blick auf das Ziel zeigt das Netzwerk in beide Richtungen gesperrt.",
  thaw: "erledigt. Ein neuer Blick auf das Ziel bestätigt es.",
  lift_isolation: "erledigt. Ein neuer Blick auf das Ziel bestätigt es.",
  kill_process_tree: "erledigt. Ein neuer Blick auf das Ziel bestätigt es.",
};

export const openSteps = {
  awaiting_approval: "bereit, aber nicht freigegeben. Nur die eingetragene genehmigende Person kann ihn bestätigen, nicht diese Ansicht.",
  waiting: "nicht begonnen. Zuerst kommt der Schritt davor.",
  uncertain: "Ergebnis unbekannt. Eine frühere Aktion ist nicht geklärt.",
};

export const stepBlocks = {
  target_unknown: "das Ziel ist unbekannt",
  unsupported_target: "diese Art von Ziel wird nicht unterstützt",
  shared_target: "es würde auch andere Dienste treffen",
  protected_target: "es würde etwas treffen, das weiterlaufen muss",
  evidence_incomplete: "die Belege sind unvollständig",
  control_unknown: "der aktuelle Schutz ist unbekannt",
};

export const reviewOutcomes = {
  agrees: "stimmt der ersten Einschätzung zu",
  disagrees: "widerspricht der ersten Einschätzung",
  unresolved: "kann nicht sagen, ob die erste Einschätzung stimmt",
  not_compared: "nicht verglichen, es gab keine erste Einschätzung zu denselben Fakten",
};

export const reviewReadings = {
  harmful: "hält es für schädlich",
  not_harmful: "hält es für harmlos",
  unresolved: "kann nicht sagen, ob es schädlich ist",
};

type Uncertainty = keyof typeof uncertainties;
export type Operation =
  | { kind: Exclude<keyof typeof operations, "reconcile_receipt" | "enforcement_proposal"> }
  | { kind: "reconcile_receipt" | "enforcement_proposal"; action: keyof typeof actions };
export type Candidate =
  | { state: "not_granted" | "unreadable" | "none_stored" }
  | {
      state: "stored"; operation: Operation; consequence: keyof typeof consequences;
      reversibility: keyof typeof reversibilities; approval: keyof typeof approvals;
      uncertainty?: Uncertainty[]; created_unix: number; deadline_unix: number;
      progress: keyof typeof progress; stale: boolean;
    };
export type Reference = {
  reference: { source: keyof typeof sources; digest: string; observed_unix?: number | null; incomplete: boolean };
  // Only the stored recommendation relied on it.
  stale: boolean;
};
export type Prior =
  | { state: "not_granted" | "not_comparable" }
  | {
      state: "compared"; omitted?: number; preferences?: (keyof typeof preferences)[];
      decisions?: { answer: keyof typeof answers; decided_unix: number; pinned: boolean }[];
    };
export type PlanStep = {
  action: keyof typeof actions;
  status: { state: "applied" | keyof typeof openSteps } | { state: "blocked"; reason: keyof typeof stepBlocks };
};
// Null is unknown, never empty or zero.
export type Containment = {
  class: keyof typeof targetClasses | null; protected: (keyof typeof protectedTargets)[] | null;
  tasks: number | null; steps: PlanStep[]; deadline_unix: number;
  dimensions: {
    dimension: keyof typeof limits; state: keyof typeof limitStates; partial: boolean; observed_unix?: number | null;
  }[];
};
export type Review = {
  author: string; outcome: keyof typeof reviewOutcomes; reading: keyof typeof reviewReadings;
  conclusion_included: boolean; stale: boolean; created_unix: number;
};

// Context for reading only. The gateway omits an empty list.
export type Detail = {
  observed_unix: number; candidate: Candidate; coverage?: Uncertainty[]; prior: Prior;
  evidence: { supporting?: Reference[]; contradicting?: Reference[]; answers_withheld: boolean };
  // Missing on an older host and when nothing is stored.
  containment?: Containment; reviews?: Review[];
};

type Occurrence = {
  finding: string; digest: string; rule: string; sentinel: string;
  sequence: string; revision: string; expires: number;
};
// Without `detail` the host is older, null means that it confirmed none.
type Assignment = Occurrence & { advice: keyof typeof advice; review: string | null; detail?: Detail | null };
export type Incidents =
  | { status: "unavailable" | "changed" }
  | { status: "ready"; valid_ms: number; rows: Assignment[] }
  | (Occurrence & {
      status: "original"; valid_ms: number; sensor: string; severity: string;
      asked: number; assignment_expires: number;
    });

function timestamp(value: unknown): number {
  if (typeof value !== "string" || value.length > 64 || !Number.isFinite(Date.parse(value))) throw Error();
  return Date.parse(value);
}

function validComparison(value: Comparison, start: number) {
  const until = timestamp(value.expires_at);
  // The key carries the same expiry as the proposal.
  return Number.isInteger(value.valid_ms) && value.valid_ms >= 0 && value.valid_ms <= 30_000
    && typeof value.review_key === "string" && /^[1-9]\d{0,11}\.[a-f0-9]{64}$/.test(value.review_key)
    && until > start && Number.parseInt(value.review_key, 10) * 1_000 === until;
}

function identifier(value: unknown) {
  return typeof value === "string" && /^(?![/.])(?!.*(\.\.|\/\/))[\w.:/@+-]{1,200}$/.test(value);
}

function validPrepared(value: PreparedProposal) {
  if (typeof value.command !== "string" || !validCommand(value.command)) return false;
  switch (value.kind) {
    case "select_model":
      return identifier(value.provider) && identifier(value.model)
        && typeof value.replaces_selection === "boolean" && typeof value.remote_processor === "boolean";
    case "check_provider":
      return identifier(value.provider) && identifier(value.model)
        && typeof value.remote_processor === "boolean" && typeof value.sends_credential === "boolean";
    case "check_gateway":
    case "repair_step":
      return true;
  }
}

/** An unknown kind or repair is named as such and hides nothing else. Its
 * command and values are dropped. A known kind has to be complete. */
function readProposal(value: Proposal, start: number): Proposal {
  if (value.kind === undefined) {
    if (!label(value.definition) || !validComparison(value, start)
      || (Object.keys(effects) as (keyof typeof effects)[]).some(key => typeof value[key] !== "boolean")) throw Error();
    return value;
  }
  if (value.kind === "unsupported" || !known(proposalTitles, value.kind)
    || (value.kind === "repair_step" && !repairs.includes(value.repair))) return { kind: "unsupported" };
  if (!validComparison(value, start) || !validPrepared(value)) throw Error();
  return value;
}

function validCommand(value: unknown) {
  return value === null || (typeof value === "string" && label(value) && value.length <= 256);
}

function validStep(value: SetupStep, observed: number) {
  return known(stepTitles, value.id) && typeof value.required === "boolean"
    && known(stepStates, value.state) && (value.reason === null || known(stepReasons, value.reason))
    && (value.observed_at === null || timestamp(value.observed_at) <= observed)
    && known(stepTargets, value.target) && known(stepActions, value.action)
    && validCommand(value.command)
    && typeof value.recheckable === "boolean";
}

function validSteps(value: SetupSteps) {
  const observed = timestamp(value.observed_at);
  if (!known(setupPlans, value.state) || !Array.isArray(value.steps) || !validCommand(value.command)
    || (value.question_approval !== undefined
      && (typeof value.question_approval !== "string" || !validCommand(value.question_approval)))) return false;
  if (value.state === "unknown" || value.state === "not_started") {
    return value.steps.length === 0 && value.topology === null && value.done === null && value.total === null;
  }
  const required = value.steps.filter(step => step.required);
  return value.steps.length > 0 && value.steps.length <= 24 && known(setupTopologies, value.topology)
    && value.steps.every(step => validStep(step, observed))
    && new Set(value.steps.map(step => step.id)).size === value.steps.length
    && value.total === required.length
    && value.done === required.filter(step => step.state === "verified" && step.reason !== "drift").length;
}

/** The same rules as the host applies to the rows it sends. */
function validExtended(value: ExtendedHealth): boolean {
  if (value === null || !Array.isArray(value.rows) || value.rows.length < 1 || value.rows.length > 7) return false;
  const { rows, expires_within: within, latest_version: version } = value;
  return rows.every(row => known(healthChecks, row.check) && known(healthStates, row.state)
      && known(healthReasons, row.reason)
      && (row.state === "warn" || row.state === "fail"
        ? typeof row.command === "string" && validCommand(row.command)
        : row.command === null))
    && new Set(rows.map(row => row.check)).size === rows.length
    && (within !== undefined) === rows.some(row => row.check === "access_expiry" && row.state === "warn")
    && (within === undefined || known(healthExpiries, within))
    && (version !== undefined) === rows.some(row =>
      row.check === "update" && row.state === "warn" && row.reason === "update_available")
    && (version === undefined || (typeof version === "string" && /^[A-Za-z0-9.+-]{1,64}$/.test(version)));
}

// Starts a question that the host answers from its own setup checks.
const setupDirective = "/setup";
const maxMessageBytes = 4096;

/** Like the host, this reads only the first word and removes no blanks before it. */
function isSetupQuestion(text: string) {
  return text === setupDirective || (text.startsWith(setupDirective) && /\s/.test(text.charAt(setupDirective.length)));
}

/** The directive without a question after it. */
export function emptySetupQuestion(text: string): boolean {
  return isSetupQuestion(text) && text.trim() === setupDirective;
}

/** The draft as a setup question. Undefined if it is another command or gets
 * too long. The draft then stays as it is. */
export function setupQuestion(draft: string): string | undefined {
  const rest = draft.trimStart();
  const asked = isSetupQuestion(rest);
  if (rest.startsWith("/") && !asked) return undefined;
  const text = rest === setupDirective ? setupDirective + " " : asked ? rest : `${setupDirective} ${rest}`;
  return new TextEncoder().encode(text).length <= maxMessageBytes ? text : undefined;
}

export function readSetup(data: unknown): Setup {
  const view = data as Setup;
  if (view.status === "unavailable") return { status: "unavailable" };
  if (view.status !== "ready") throw Error();
  if (view.handoff !== null) {
    const start = timestamp(view.handoff.handed_off_at);
    const health = view.handoff.health;
    if (health !== null && (timestamp(health.observed_at) < start
      || (Object.keys(checks) as (keyof typeof checks)[]).some(key => typeof health[key] !== "boolean"))) throw Error();
    if (health?.extended !== undefined && !validExtended(health.extended)) throw Error();
    const steps = view.handoff.steps;
    if (steps !== undefined && !validSteps(steps)) throw Error();
    // An older gateway omits the field.
    const offered = view.handoff.proposal;
    if (offered != null) return { ...view, handoff: { ...view.handoff, proposal: readProposal(offered, start) } };
  }
  return view;
}

function id(value: unknown) {
  return typeof value === "string" && /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(value);
}

function counter(value: unknown) {
  return typeof value === "string" && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) <= 18446744073709551615n;
}

function second(value: unknown) {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 && value <= 253402300799;
}

function label(value: unknown) {
  return typeof value === "string" && value.trim().length > 0 && value.length <= 512;
}

function valid(row: Occurrence) {
  return id(row.finding) && id(row.sentinel) && isToken(row.digest)
    && counter(row.revision) && counter(row.sequence) && label(row.rule) && second(row.expires);
}

function known(map: object, value: unknown) {
  return typeof value === "string" && Object.hasOwn(map, value);
}

function list(value: unknown, limit: number, check: (item: never) => boolean) {
  return value === undefined || (Array.isArray(value) && value.length <= limit
    && (value as never[]).every(check));
}

function reasons(value: unknown) {
  return list(value, Object.keys(uncertainties).length, item => known(uncertainties, item))
    && (value === undefined || new Set(value as unknown[]).size === (value as unknown[]).length);
}

function validReference({ reference, stale }: Reference) {
  return known(sources, reference.source) && isToken(reference.digest)
    && typeof reference.incomplete === "boolean" && typeof stale === "boolean"
    && (reference.observed_unix == null || second(reference.observed_unix));
}

function validCandidate(value: Candidate) {
  if (value.state === "not_granted" || value.state === "unreadable" || value.state === "none_stored") return true;
  if (value.state !== "stored") return false;
  const { operation } = value;
  return known(operations, operation.kind)
    && ((operation.kind !== "reconcile_receipt" && operation.kind !== "enforcement_proposal")
      || known(actions, operation.action))
    && known(consequences, value.consequence) && known(reversibilities, value.reversibility)
    && known(approvals, value.approval) && known(progress, value.progress)
    && reasons(value.uncertainty) && typeof value.stale === "boolean"
    && second(value.created_unix) && second(value.deadline_unix) && value.deadline_unix > value.created_unix;
}

function validPrior(value: Prior) {
  if (value.state === "not_granted" || value.state === "not_comparable") return true;
  return value.state === "compared"
    && (value.omitted === undefined || (Number.isSafeInteger(value.omitted) && value.omitted >= 0))
    && list(value.preferences, 4, item => known(preferences, item))
    && list(value.decisions, 8, (item: { answer: unknown; decided_unix: unknown; pinned: unknown }) =>
      known(answers, item.answer) && second(item.decided_unix) && typeof item.pinned === "boolean");
}

function validContainment(value: Containment) {
  return (value.class === null || known(targetClasses, value.class))
    && (value.protected === null || (Array.isArray(value.protected)
      && value.protected.length <= Object.keys(protectedTargets).length
      && value.protected.every(item => known(protectedTargets, item))))
    && (value.tasks === null || (Number.isSafeInteger(value.tasks) && value.tasks >= 0))
    && Array.isArray(value.dimensions) && value.dimensions.length <= 10
    && new Set(value.dimensions.map(row => row.dimension)).size === value.dimensions.length
    && value.dimensions.every(row => known(limits, row.dimension) && known(limitStates, row.state)
      && typeof row.partial === "boolean" && (!row.partial || row.state === "not_applied")
      && (row.observed_unix == null || Number.isSafeInteger(row.observed_unix)))
    && Array.isArray(value.steps) && value.steps.length <= 4
    && value.steps.every(({ action, status }) => known(actions, action)
      && (status.state === "applied" || known(openSteps, status.state)
        || (status.state === "blocked" && known(stepBlocks, status.reason))))
    && second(value.deadline_unix);
}

function validReview(value: Review) {
  return label(value.author) && known(reviewOutcomes, value.outcome) && known(reviewReadings, value.reading)
    && typeof value.conclusion_included === "boolean" && typeof value.stale === "boolean"
    && second(value.created_unix);
}

function validDetail(value: Detail) {
  return second(value.observed_unix) && validCandidate(value.candidate) && validPrior(value.prior)
    && reasons(value.coverage) && typeof value.evidence.answers_withheld === "boolean"
    && list(value.evidence.supporting, 16, validReference)
    && list(value.evidence.contradicting, 16, validReference)
    && (value.containment === undefined || validContainment(value.containment))
    && list(value.reviews, 2, validReview);
}

export function readIncidents(data: unknown, original: boolean): Incidents {
  const view = data as Incidents;
  if (view.status === "unavailable" || view.status === "changed") return { status: view.status };
  if (!("valid_ms" in view) || !Number.isInteger(view.valid_ms) || view.valid_ms < 0 || view.valid_ms > 30_000) throw Error();
  if (view.status === "original") {
    if (!original || !valid(view) || !second(view.asked) || view.asked >= view.expires
      || !second(view.assignment_expires) || view.assignment_expires > view.expires
      || !label(view.severity) || !label(view.sensor)) throw Error();
  } else if (view.status === "ready") {
    if (original || !Array.isArray(view.rows) || view.rows.length > 16
      || new Set(view.rows.map(r => r.sentinel + "/" + r.sequence)).size !== view.rows.length
      || view.rows.some(row => !valid(row) || !Object.hasOwn(advice, row.advice)
        || (row.review !== null && (!isToken(row.review) || row.advice !== "awaiting_owner"))
        || (row.detail != null && !validDetail(row.detail)))) throw Error();
  } else throw Error();
  return view;
}
