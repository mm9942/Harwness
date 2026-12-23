import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Protection state of the server: which security findings the assistant
// accompanies and with which duties. New terms and new duties are two separate
// changes. The bridge previews each one against a fresh read. Work on a current
// finding is previewed the same way and started once. After a lost answer only
// its state is asked for. Names, models and destinations are foreign text and
// only ever rendered as text.

const duties = [
  "orient", "recommend", "analyze", "recover", "learn",
  "notify", "correlate", "diagnose", "chat_evidence", "custody",
] as const;
type Duty = (typeof duties)[number];
// An older assignment without stored limits cannot carry these.
const limited: readonly Duty[] = ["notify", "correlate", "diagnose", "chat_evidence", "custody"];
const severities = ["info", "low", "medium", "high", "critical"] as const;
type Severity = (typeof severities)[number];
const humans = ["answer_tickets", "enforce", "sign"] as const;
type Human = (typeof humans)[number];
// Work on one finding. None of it isolates, freezes or answers anything.
const works = [
  "assess", "recommend", "analyze", "finding_record", "defense_audit", "second_review",
] as const;
type Work = (typeof works)[number];
const workStates = ["queued", "running", "done", "not_started", "refused", "unknown"] as const;
type WorkState = (typeof workStates)[number];
// Duties that allow any of it.
const suited: readonly Duty[] = ["orient", "recommend", "analyze", "custody"];
const reviewTokens = [16_000, 32_000, 100_000] as const;
const reviewSecs = [300, 900, 3_600] as const;

type Scope = { rules: string[]; classes: string[]; sources: string[] };
type Quiet = { time_zone: string; from_minute: number; until_minute: number };
type Policy = {
  cadence_secs: number; max_runs: number; max_tokens: number; concurrency: number;
  contact: { quiet?: Quiet; min_interval_secs: number; severity_floor: Severity };
  retain_secs?: number;
};
type Processor = { route: string; model: string; destination: string };
// Null means until revoked. The bridge never sends a date for it.
type End = string | null;
type Terms = { scope: Scope; policy: Policy | null; processor: Processor | null; end: End };
type Assignment = Terms & {
  assignment: string | null; revision: string; grant: { duties: Duty[]; end: End } | null;
};
type Change =
  | (Terms & { kind: "assign"; assignment: string | null })
  | { kind: "grant"; assignment: string; duties: Duty[]; end: End }
  | { kind: "revoke" | "unassign"; assignment: string };
type View = {
  status: "view"; writable: boolean; valid_ms: number; assignments: Assignment[];
  choices: Scope & { processors: Processor[] }; human_only: Human[];
};
type Review = {
  status: "review"; review: string; device: boolean; change: Change; fingerprint: string; valid_ms: number;
};
type Task =
  | { kind: "assess" | "recommend" | "analyze" }
  | { kind: "collect"; evidence: "finding_record" | "defense_audit" }
  | { kind: "second_review"; reviewer: string; max_tokens: number; wall_secs: number };
type Finding = { finding: string; rule: string; work: Work[]; processor: Processor | null };
type Reviewer = { reviewer: string; name: string };
type Findings = {
  // Null reviewers could not be read, which is not the same as none.
  status: "findings"; writable: boolean; valid_ms: number; findings: Finding[]; reviewers: Reviewer[] | null;
};
type WorkReview = {
  status: "work_review"; review: string; finding: string; rule: string; work: Task;
  processor: Processor | null; reviewer: string | null; fingerprint: string; valid_ms: number;
};
type Defense =
  | View | Review | Findings | WorkReview
  | { status: "work"; state: WorkState }
  | { status: "work_lost" | "work_not_open" | "work_unsupported" | "findings_unavailable" }
  | { status: "applied"; replay: boolean; assignment: Assignment | null }
  | { status: "overlap"; display_name: string }
  | { status: "not_shared"; instance: string }
  | { status: "conflict" | "protected" | "changed" | "uncertain" | "unavailable" | "not_offered" };

type Wish =
  | {
    kind: "assign"; assignment: string | null; scope: Scope; policy: Policy;
    processor: number | null; lifetime_secs: number | null;
  }
  | { kind: "grant"; assignment: string; duties: Duty[]; lifetime_secs: number | null }
  | { kind: "revoke" | "unassign"; assignment: string };

const HOUR = 3_600;
const DAY = 86_400;
const SCOPE_ROWS = 16;
const MAX_U32 = 4_294_967_295;

const de = {
  title: "Serverschutz",
  intro: "Lege fest, welche Sicherheitsbefunde dieses Servers der Assistent begleitet.",
  open: "Zuweisungen ansehen",
  again: "Erneut öffnen",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  stale: "Dieser Stand ist nicht mehr ganz aktuell. Vor jeder Änderung wird neu gelesen.",
  none: "Keine Zuweisung. Dieser Assistent begleitet keine Sicherheitsbefunde.",
  assignment: "Zuweisung",
  older: "Ältere Zuweisung ohne gespeicherte Grenzen. Eine Änderung beginnt mit den Vorgabewerten.",
  olderDuties: "Einige Aufgaben brauchen gespeicherte Grenzen. Speichere zuerst neue Bedingungen, dann stehen sie zur Wahl.",
  rules: "Regeln",
  classes: "Befundarten",
  sources: "Quellen",
  sourcesAll: "Alle Quellen",
  sourcesHint: "Ohne Auswahl gelten alle Quellen.",
  noChoices: "Der Server bietet gerade keine Regeln oder Befundarten an.",
  limits: "Grenzen",
  cadence: "Abstand zwischen zwei Prüfungen in Minuten",
  runs: "Prüfungen insgesamt bis zu neuen Bedingungen",
  tokens: "Tokens insgesamt bis zu neuen Bedingungen",
  tokensNone: "0 (kein Modell)",
  parallel: "Gleichzeitige Prüfungen",
  notify: "Freiwillige Meldungen",
  interval: "Mindestabstand in Minuten",
  severity: "Ab dieser Schwere",
  quiet: "Ruhezeit",
  quietFrom: "Von",
  quietUntil: "Bis",
  quietNone: "Keine",
  mandatory: "Pflichtmeldungen kommen immer an. Diese Grenzen gelten nicht für sie.",
  retention: "Aufbewahrungsfrist",
  retentionHost: "Wie auf dem Server eingestellt",
  retentionDays: "Aufbewahrungsfrist in Tagen",
  processor: "Verarbeitung",
  local: "Lokal, ohne Modell. Die Daten bleiben auf diesem Server.",
  onlyLocal: "Der Server bietet nur die lokale Verarbeitung an.",
  tokensFirst: "Ein Modell ist erst mit einem Token-Budget wählbar.",
  destination: "Daten gehen an",
  end: "Ende",
  untilRevoked: "Bis zum Widerruf",
  withAssignment: "Zusammen mit der Zuweisung",
  days: "Tage",
  ownDays: "Eigene Anzahl Tage",
  duties: "Wirksame Aufgaben",
  observe: "Nur beobachten",
  noGrant: "Keine Aufgaben erteilt. Der Assistent hat an diesen Befunden keine Rechte.",
  learnRetention: "Das Lernen muss innerhalb der Aufbewahrungsfrist enden. Wähle die Aufbewahrungsfrist oder ein früheres Ende.",
  humanOnly: "Das kannst nur du. Kein Assistent erhält diese Rechte:",
  readOnly: "Nur Ansicht. Um Änderungen von diesem Gerät zu erlauben, führe das auf dem Server aus und bestätige die Vorschau:",
  notOffered: "Dieser Server bietet diesem Gerät die Funktion nicht an. Der Server braucht eine harw-Version mit Serverschutz und ein laufendes Gateway. Dieses Gerät muss ein Eigentümergerät mit Chatzugriff sein.",
  notShared: "Diese Funktion ist für dieses Gerät nicht freigegeben. Führe das auf dem Server aus, prüfe die Vorschau und wiederhole den Befehl mit dem angezeigten --confirm-Wert:",
  shareModes: "Mit „read“ statt „manage“ darf dieses Gerät nur ansehen. Mit „off“ endet der Zugriff.",
  deviceId: "<Geräte-ID>",
  instanceId: "<Instanz>",
  create: "Neue Zuweisung",
  changeTerms: "Bedingungen ändern",
  changeDuties: "Aufgaben ändern",
  revoke: "Alle Aufgaben entziehen",
  unassign: "Zuweisung beenden",
  incomplete: "Wähle mindestens eine Regel oder Befundart und höchstens 16 je Liste. Prüfe auch die Zahlen.",
  check: "Auf dem Server prüfen",
  back: "Zurück",
  endsDuties: "Das erteilt keine Rechte und beendet alle bisherigen Aufgaben. Aufgaben wählst du in einem zweiten Schritt.",
  replacesDuties: "Diese Aufgaben ersetzen alle bisherigen.",
  revokeEffect: "Die Zuweisung bleibt, aber der Assistent verliert alle Rechte an diesen Befunden.",
  unassignEffect: "Die Zuweisung und alle ihre Aufgaben enden.",
  review: "Vorschau",
  fingerprint: "Prüfsumme",
  confirm: "Bestätigen",
  expired: "Die Vorschau ist abgelaufen. Prüfe erneut.",
  applied: "Änderung gespeichert.",
  replay: "Diese Änderung war bereits gespeichert.",
  overlap: "Dieser Assistent begleitet bereits einen Teil der Befunde. Es wurde nichts geändert:",
  changed: "Der Stand auf dem Server hat sich geändert. Es wurde nichts gespeichert. Öffne die Ansicht erneut.",
  protected: "Der Server kann seine Schutzdaten nicht prüfen oder seine Regeln erlauben das nicht. Es wurde nichts geändert.",
  uncertain: "Die Änderung ist nicht bestätigt. Öffne den aktuellen Stand, bevor du erneut entscheidest.",
  unavailable: "Der Serverschutz ist gerade nicht erreichbar.",
  duty: {
    orient: ["Lage erklären", "Fasst zusammen, was passiert ist."],
    recommend: ["Nächste Schritte empfehlen", "Schlägt Maßnahmen vor und führt nichts aus."],
    analyze: ["Befunde auswerten", "Verwendet nur die erste Regel."],
    recover: ["Wiederherstellung vorbereiten", "Plant den Weg zurück zum Normalbetrieb."],
    learn: ["Aus Befunden lernen", "Verwendet nur die erste Regel."],
    notify: ["Freiwillige Meldungen senden", "Hält sich an Abstand, Schwere und Ruhezeit."],
    correlate:
      ["Vorfälle mit eigenen Chats, Aufträgen und Terminals verknüpfen", "Unsichere Verknüpfungen sind gekennzeichnet. Nachrichten, Befehle und Ausgaben sind nie enthalten."],
    diagnose:
      ["Von Ihnen erlaubte Prüfungen lesend ausführen", "Startet nichts, bevor Sie zusätzlich im Terminal die Quellen wählen."],
    chat_evidence: ["Belege im Chat besprechen", "Darf freigegebene Belege im Gespräch nennen. Ist das gewählte Modell auch das Chatmodell, erhält es Kennungen, Zeiten, Sensor, Dienst, Container und Port der Befunde."],
    custody: ["Beweisprotokoll führen", "Hält fest, wer welchen Beleg gesehen hat."],
  } satisfies Record<Duty, [string, string]> as Record<Duty, readonly [string, string]>,
  human: {
    answer_tickets: "Entscheidungsfragen beantworten",
    enforce: "Schutzmaßnahmen ausführen",
    sign: "Entscheidungen unterschreiben",
  } as Record<Human, string>,
  level: {
    info: "Hinweis", low: "Niedrig", medium: "Mittel", high: "Hoch", critical: "Kritisch",
  } as Record<Severity, string>,
  requestWork: "Arbeit zu einem Befund anfordern",
  findings: "Befunde erneut abrufen",
  noFindings: "Für diesen Assistenten ist gerade kein Befund sichtbar.",
  findingsUnavailable: "Die Befunde sind gerade unbekannt. Der Server hat sie nicht freigegeben oder bestätigt. Es wurde nichts gesendet.",
  findingsStale: "Diese Liste ist abgelaufen. Rufe die Befunde erneut ab.",
  noWork: "Keine wirksame Aufgabe erlaubt von hier aus Arbeit zu diesem Befund.",
  reviewer: "Assistent für die zweite Prüfung",
  chooseReviewer: "Bitte wählen",
  reviewersUnknown: "Deine anderen Assistenten sind gerade unbekannt. Rufe die Befunde erneut ab, um eine zweite Prüfung anzufordern.",
  noReviewers: "Für eine zweite Prüfung ist kein anderer Assistent von dir sichtbar.",
  reviewLimitTokens: "Höchstens so viele Tokens",
  reviewLimitTime: "Höchstens so viele Minuten",
  startWork: "Diese Arbeit anfordern",
  workLimits: "Dadurch wird nichts isoliert, angehalten oder beantwortet. Die Anforderung wartet höchstens 15 Minuten auf die Grenzen der Zuweisung.",
  workLost: "Die Antwort ging verloren. Die Anforderung wurde vielleicht gespeichert. Frage nur ihren Stand ab.",
  askState: "Stand abfragen",
  workNotOpen: "Keine offene Anforderung für diese Arbeit. Sie wurde nie gespeichert oder ist schon beendet. Sieh dir zuerst den Befund an.",
  workGone: "Der Stand dieser Anforderung lässt sich hier nicht mehr abfragen. Sieh dir zuerst den Befund an.",
  workUnsupported: "Arbeit anfordern ist auf diesem Server nicht verfügbar.",
  work: {
    assess:
      ["Einschätzung durch das gewählte Modell", "Das gewählte Modell schätzt diesen Befund einmal ein. Seine Antwort bleibt unbestätigt."],
    recommend:
      ["Empfehlung", "Der Assistent speichert eine Empfehlung zu diesem Befund. Er führt nichts aus."],
    analyze:
      ["Isolierte Auswertung (nur erste Regel)", "Ein getrennter Auftrag wertet diesen Befund ohne Zugriff auf das Ziel aus. Der Server nimmt das nur für die erste Regel der Zuweisung an."],
    finding_record:
      ["Befundeintrag sichern", "Der Server bewahrt eine versiegelte Kopie des Befundeintrags auf."],
    defense_audit:
      ["Protokoll der Schutzaktionen sichern", "Der Server bewahrt eine versiegelte Kopie des Protokolls der Schutzaktionen auf."],
    second_review:
      ["Zweite Prüfung durch einen anderen Assistenten", "Ein anderer Assistent von dir sieht sich diesen Befund ohne die erste Meinung an. Er verbraucht Tokens bis zur gezeigten Grenze."],
  } satisfies Record<Work, [string, string]> as Record<Work, readonly [string, string]>,
  workState: {
    queued: "Wartet auf die Grenzen der Zuweisung.",
    running: "Läuft. Es gibt noch kein Ergebnis.",
    done: "Beendet. Das Ergebnis steht beim Befund.",
    not_started: "Hat sicher nicht begonnen.",
    refused: "Abgelehnt. Die Zuweisung, ihre Aufgabe oder der Befund lässt es nicht mehr zu.",
    unknown: "Begonnen, aber der Ausgang ist unbekannt. Es wird nicht wiederholt.",
  } as Record<WorkState, string>,
};
type Texts = typeof de;

const en: Texts = {
  title: "Server protection",
  intro: "Choose which security findings of this server the assistant accompanies.",
  open: "Show assignments",
  again: "Open again",
  unreadable: "The answer could not be read.",
  stale: "This state is no longer quite current. It is read again before every change.",
  none: "No assignment. This assistant does not accompany any security findings.",
  assignment: "Assignment",
  older: "Older assignment without stored limits. A change starts from the default values.",
  olderDuties: "Some duties need stored limits. Save new terms first to offer them.",
  rules: "Rules",
  classes: "Kinds of findings",
  sources: "Sources",
  sourcesAll: "All sources",
  sourcesHint: "Without a choice all sources count.",
  noChoices: "The server offers no rules or kinds of findings right now.",
  limits: "Limits",
  cadence: "Time between two checks in minutes",
  runs: "Checks in total until new terms",
  tokens: "Tokens in total until new terms",
  tokensNone: "0 (no model)",
  parallel: "Checks at the same time",
  notify: "Optional messages",
  interval: "Shortest interval in minutes",
  severity: "From this severity",
  quiet: "Quiet hours",
  quietFrom: "From",
  quietUntil: "Until",
  quietNone: "None",
  mandatory: "Mandatory alerts always arrive. These limits do not apply to them.",
  retention: "Retention period",
  retentionHost: "As set on the server",
  retentionDays: "Retention period in days",
  processor: "Processing",
  local: "Local, without a model. The data stays on this server.",
  onlyLocal: "The server offers local processing only.",
  tokensFirst: "A model can be chosen only with a token budget.",
  destination: "Data goes to",
  end: "Ends",
  untilRevoked: "Until revoked",
  withAssignment: "Together with the assignment",
  days: "days",
  ownDays: "Own number of days",
  duties: "Effective duties",
  observe: "Observe only",
  noGrant: "No duties granted. The assistant has no rights on these findings.",
  learnRetention: "Learning must end within the retention period. Choose the retention period or an earlier end.",
  humanOnly: "Only you can do this. No assistant receives these rights:",
  readOnly: "View only. To allow changes from this device, run this on the server and confirm its preview:",
  notOffered: "This server does not offer this function to this device. The server needs a harw version with server protection and a running gateway. This device must be an owner device with chat access.",
  notShared: "This function is not enabled for this device. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
  shareModes: "With “read” instead of “manage” this device can only view. With “off” the access ends.",
  deviceId: "<device id>",
  instanceId: "<instance>",
  create: "New assignment",
  changeTerms: "Change terms",
  changeDuties: "Change duties",
  revoke: "Withdraw all duties",
  unassign: "End assignment",
  incomplete: "Choose at least one rule or kind of finding and at most 16 per list. Check the numbers as well.",
  check: "Check on the server",
  back: "Back",
  endsDuties: "This grants no rights and ends all earlier duties. You choose duties in a second step.",
  replacesDuties: "These duties replace all earlier ones.",
  revokeEffect: "The assignment stays, but the assistant loses all rights on these findings.",
  unassignEffect: "The assignment and all of its duties end.",
  review: "Preview",
  fingerprint: "Checksum",
  confirm: "Confirm",
  expired: "The preview has expired. Check again.",
  applied: "Change saved.",
  replay: "This change was already saved.",
  overlap: "This assistant already accompanies some of the findings. Nothing was changed:",
  changed: "The state on the server has changed. Nothing was saved. Open it again.",
  protected: "The server cannot verify its protection data, or its rules do not allow this. Nothing was changed.",
  uncertain: "The change is not confirmed. Open the current state before you decide again.",
  unavailable: "Server protection cannot be reached right now.",
  duty: {
    orient: ["Explain the situation", "Summarizes what happened."],
    recommend: ["Recommend next steps", "Suggests measures and carries out none."],
    analyze: ["Analyze findings", "Uses the first rule only."],
    recover: ["Prepare the recovery", "Plans the way back to normal operation."],
    learn: ["Learn from findings", "Uses the first rule only."],
    notify: ["Send optional messages", "Follows the interval, severity and quiet hours."],
    correlate:
      ["Link incidents to your chats, jobs and terminals", "Uncertain links are marked. No message, command or output is included."],
    diagnose:
      ["Run read-only checks you allowed", "Starts nothing until you also choose the sources in the terminal."],
    chat_evidence: ["Discuss evidence in the chat", "May mention released evidence in the conversation. If the chosen model is also the chat model, it receives ids, times, sensor, service, container and port of the findings."],
    custody: ["Keep the evidence record", "Records who has seen which evidence."],
  },
  human: {
    answer_tickets: "Answer decision requests", enforce: "Carry out protective measures", sign: "Sign decisions",
  },
  level: { info: "Information", low: "Low", medium: "Medium", high: "High", critical: "Critical" },
  requestWork: "Ask for work on a finding",
  findings: "Read the findings again",
  noFindings: "No current finding is visible for this assistant.",
  findingsUnavailable: "The findings are unknown right now. The server did not release or confirm them. Nothing was sent.",
  findingsStale: "This list has expired. Read the findings again.",
  noWork: "No effective duty allows work on this finding from here.",
  reviewer: "Assistant for the second review",
  chooseReviewer: "Please choose",
  reviewersUnknown: "Your other assistants are unknown right now. Read the findings again to ask for a second review.",
  noReviewers: "No other assistant of yours is visible for a second review.",
  reviewLimitTokens: "At most this many tokens",
  reviewLimitTime: "At most this many minutes",
  startWork: "Start this work",
  workLimits: "Nothing is isolated, paused or answered by this. The order waits at most 15 minutes for the limits of the assignment.",
  workLost: "The answer was lost. The order may have been stored. Ask only for its state.",
  askState: "Ask for the state",
  workNotOpen: "No open order for this work. It was either never stored or has already ended. Look at the finding first.",
  workGone: "The state of this order can no longer be asked for here. Look at the finding first.",
  workUnsupported: "Asking for work is not available on this server.",
  work: {
    assess:
      ["Assessment by the chosen model", "The chosen model assesses this finding once. Its answer stays unconfirmed."],
    recommend:
      ["Recommendation", "The assistant stores one recommendation for this finding. It carries out nothing."],
    analyze:
      ["Isolated analysis (first rule only)", "One separate job analyzes this finding without access to the target. The server accepts it only for the first rule of the assignment."],
    finding_record:
      ["Preserve the finding record", "The server keeps one sealed copy of the finding record."],
    defense_audit:
      ["Preserve the record of protective actions", "The server keeps one sealed copy of the record of protective actions."],
    second_review:
      ["Second review by another assistant", "Another assistant of yours looks at this finding without the first opinion. It uses tokens up to the shown limit."],
  },
  workState: {
    queued: "Waiting for the limits of the assignment.",
    running: "Running. There is no result yet.",
    done: "Ended. The result is part of the finding.",
    not_started: "It certainly did not begin.",
    refused: "Refused. The assignment, its duty or the finding does not allow it any more.",
    unknown: "Begun, but the end is unknown. It is not repeated.",
  },
};

const es: Texts = {
  title: "Protección del servidor",
  intro: "Elige qué hallazgos de seguridad de este servidor acompaña el asistente.",
  open: "Ver asignaciones",
  again: "Volver a abrir",
  unreadable: "No se pudo leer la respuesta.",
  stale: "Este estado ya no es del todo actual. Se vuelve a leer antes de cada cambio.",
  none: "Sin asignación. Este asistente no acompaña ningún hallazgo de seguridad.",
  assignment: "Asignación",
  older: "Asignación antigua sin límites guardados. Un cambio parte de los valores predeterminados.",
  olderDuties: "Algunas tareas necesitan límites guardados. Guarda primero nuevas condiciones para poder elegirlas.",
  rules: "Reglas",
  classes: "Tipos de hallazgos",
  sources: "Fuentes",
  sourcesAll: "Todas las fuentes",
  sourcesHint: "Sin selección se aplican todas las fuentes.",
  noChoices: "El servidor no ofrece ahora reglas ni tipos de hallazgos.",
  limits: "Límites",
  cadence: "Tiempo entre dos comprobaciones en minutos",
  runs: "Comprobaciones en total hasta nuevas condiciones",
  tokens: "Tokens en total hasta nuevas condiciones",
  tokensNone: "0 (sin modelo)",
  parallel: "Comprobaciones simultáneas",
  notify: "Mensajes opcionales",
  interval: "Intervalo mínimo en minutos",
  severity: "A partir de esta gravedad",
  quiet: "Horas de silencio",
  quietFrom: "Desde",
  quietUntil: "Hasta",
  quietNone: "Ninguna",
  mandatory: "Las alertas obligatorias llegan siempre. Estos límites no se les aplican.",
  retention: "Plazo de conservación",
  retentionHost: "Según el servidor",
  retentionDays: "Plazo de conservación en días",
  processor: "Procesamiento",
  local: "Local, sin modelo. Los datos permanecen en este servidor.",
  onlyLocal: "El servidor solo ofrece procesamiento local.",
  tokensFirst: "Un modelo solo se puede elegir con un presupuesto de tokens.",
  destination: "Los datos van a",
  end: "Finaliza",
  untilRevoked: "Hasta que se revoque",
  withAssignment: "Junto con la asignación",
  days: "días",
  ownDays: "Número de días propio",
  duties: "Tareas vigentes",
  observe: "Solo observar",
  noGrant: "No hay tareas concedidas. El asistente no tiene derechos sobre estos hallazgos.",
  learnRetention: "El aprendizaje debe terminar dentro del plazo de conservación. Elige ese plazo o un final anterior.",
  humanOnly: "Solo tú puedes hacerlo. Ningún asistente recibe estos derechos:",
  readOnly: "Solo lectura. Para permitir cambios desde este dispositivo, ejecuta esto en el servidor y confirma la vista previa:",
  notOffered: "Este servidor no ofrece esta función a este dispositivo. El servidor necesita una versión de harw con protección del servidor y un gateway en marcha. Este dispositivo debe ser del propietario y tener acceso al chat.",
  notShared: "Esta función no está habilitada para este dispositivo. Ejecuta esto en el servidor, revisa la vista previa y repítelo con el valor --confirm que se muestra:",
  shareModes: "Con «read» en lugar de «manage», este dispositivo solo puede ver. Con «off», el acceso termina.",
  deviceId: "<ID del dispositivo>",
  instanceId: "<instancia>",
  create: "Nueva asignación",
  changeTerms: "Cambiar condiciones",
  changeDuties: "Cambiar tareas",
  revoke: "Retirar todas las tareas",
  unassign: "Finalizar asignación",
  incomplete: "Elige al menos una regla o un tipo de hallazgo y como máximo 16 por lista. Revisa también los números.",
  check: "Comprobar en el servidor",
  back: "Atrás",
  endsDuties: "Esto no concede derechos y termina todas las tareas anteriores. Las tareas se eligen en un segundo paso.",
  replacesDuties: "Estas tareas sustituyen a todas las anteriores.",
  revokeEffect: "La asignación se mantiene, pero el asistente pierde todos los derechos sobre estos hallazgos.",
  unassignEffect: "La asignación y todas sus tareas terminan.",
  review: "Vista previa",
  fingerprint: "Suma de comprobación",
  confirm: "Confirmar",
  expired: "La vista previa ha caducado. Comprueba de nuevo.",
  applied: "Cambio guardado.",
  replay: "Este cambio ya estaba guardado.",
  overlap: "Este asistente ya acompaña parte de los hallazgos. No se cambió nada:",
  changed: "El estado del servidor ha cambiado. No se guardó nada. Vuelve a abrirlo.",
  protected: "El servidor no puede verificar sus datos de protección o sus reglas no lo permiten. No se cambió nada.",
  uncertain: "El cambio no está confirmado. Abre el estado actual antes de decidir de nuevo.",
  unavailable: "Ahora no se puede acceder a la protección del servidor.",
  duty: {
    orient: ["Explicar la situación", "Resume lo ocurrido."],
    recommend: ["Recomendar los siguientes pasos", "Propone medidas y no ejecuta ninguna."],
    analyze: ["Analizar hallazgos", "Usa solo la primera regla."],
    recover: ["Preparar la recuperación", "Planifica la vuelta al funcionamiento normal."],
    learn: ["Aprender de los hallazgos", "Usa solo la primera regla."],
    notify: ["Enviar mensajes opcionales", "Respeta el intervalo, la gravedad y las horas de silencio."],
    correlate:
      ["Vincular incidentes con sus chats, tareas y terminales", "Los vínculos inciertos están marcados. No incluye mensajes, comandos ni resultados."],
    diagnose:
      ["Ejecutar comprobaciones de solo lectura que usted permitió", "No inicia nada hasta que también elija las fuentes en el terminal."],
    chat_evidence: ["Comentar las pruebas en el chat", "Puede mencionar pruebas autorizadas en la conversación. Si el modelo elegido es también el del chat, recibe identificadores, horas, sensor, servicio, contenedor y puerto de los hallazgos."],
    custody: ["Llevar el registro de pruebas", "Anota quién ha visto cada prueba."],
  },
  human: {
    answer_tickets: "Responder a las solicitudes de decisión", enforce: "Ejecutar medidas de protección", sign: "Firmar decisiones",
  },
  level: { info: "Información", low: "Baja", medium: "Media", high: "Alta", critical: "Crítica" },
  requestWork: "Pedir trabajo sobre un hallazgo",
  findings: "Volver a leer los hallazgos",
  noFindings: "Ahora no hay ningún hallazgo visible para este asistente.",
  findingsUnavailable: "Ahora se desconocen los hallazgos. El servidor no los autorizó ni los confirmó. No se envió nada.",
  findingsStale: "Esta lista ha caducado. Vuelve a leer los hallazgos.",
  noWork: "Ninguna tarea vigente permite pedir desde aquí trabajo sobre este hallazgo.",
  reviewer: "Asistente para la segunda revisión",
  chooseReviewer: "Elige uno",
  reviewersUnknown: "Ahora se desconocen tus otros asistentes. Vuelve a leer los hallazgos para pedir una segunda revisión.",
  noReviewers: "No hay otro asistente tuyo visible para una segunda revisión.",
  reviewLimitTokens: "Como máximo estos tokens",
  reviewLimitTime: "Como máximo estos minutos",
  startWork: "Iniciar este trabajo",
  workLimits: "Con esto no se aísla, pausa ni responde nada. La solicitud espera como máximo 15 minutos a los límites de la asignación.",
  workLost: "Se perdió la respuesta. Puede que la solicitud se guardara. Consulta solo su estado.",
  askState: "Consultar el estado",
  workNotOpen: "No hay ninguna solicitud abierta para este trabajo. Nunca se guardó o ya terminó. Mira primero el hallazgo.",
  workGone: "Aquí ya no se puede consultar el estado de esta solicitud. Mira primero el hallazgo.",
  workUnsupported: "Pedir trabajo no está disponible en este servidor.",
  work: {
    assess:
      ["Evaluación del modelo elegido", "El modelo elegido evalúa este hallazgo una vez. Su respuesta queda sin confirmar."],
    recommend:
      ["Recomendación", "El asistente guarda una recomendación para este hallazgo. No ejecuta nada."],
    analyze:
      ["Análisis aislado (solo la primera regla)", "Una tarea separada analiza este hallazgo sin acceso al objetivo. El servidor solo lo acepta para la primera regla de la asignación."],
    finding_record:
      ["Conservar el registro del hallazgo", "El servidor conserva una copia sellada del registro del hallazgo."],
    defense_audit:
      ["Conservar el registro de las acciones de protección", "El servidor conserva una copia sellada del registro de las acciones de protección."],
    second_review:
      ["Segunda revisión por otro asistente", "Otro asistente tuyo examina este hallazgo sin la primera opinión. Usa tokens hasta el límite mostrado."],
  },
  workState: {
    queued: "Espera a los límites de la asignación.",
    running: "En curso. Aún no hay resultado.",
    done: "Terminado. El resultado figura en el hallazgo.",
    not_started: "Con seguridad no empezó.",
    refused: "Rechazado. La asignación, su tarea o el hallazgo ya no lo permiten.",
    unknown: "Empezó, pero se desconoce el final. No se repite.",
  },
};

const fr: Texts = {
  title: "Protection du serveur",
  intro: "Choisissez les constats de sécurité de ce serveur que l’assistant accompagne.",
  open: "Afficher les affectations",
  again: "Rouvrir",
  unreadable: "La réponse n’a pas pu être lue.",
  stale: "Cet état n’est plus tout à fait à jour. Il est relu avant chaque modification.",
  none: "Aucune affectation. Cet assistant n’accompagne aucun constat de sécurité.",
  assignment: "Affectation",
  older: "Ancienne affectation sans limites enregistrées. Une modification part des valeurs par défaut.",
  olderDuties: "Certaines tâches exigent des limites enregistrées. Enregistrez d’abord de nouvelles conditions pour les proposer.",
  rules: "Règles",
  classes: "Types de constats",
  sources: "Sources",
  sourcesAll: "Toutes les sources",
  sourcesHint: "Sans choix, toutes les sources comptent.",
  noChoices: "Le serveur ne propose actuellement ni règles ni types de constats.",
  limits: "Limites",
  cadence: "Délai entre deux vérifications en minutes",
  runs: "Vérifications au total jusqu’aux nouvelles conditions",
  tokens: "Jetons au total jusqu’aux nouvelles conditions",
  tokensNone: "0 (aucun modèle)",
  parallel: "Vérifications simultanées",
  notify: "Messages facultatifs",
  interval: "Intervalle minimal en minutes",
  severity: "À partir de cette gravité",
  quiet: "Heures calmes",
  quietFrom: "De",
  quietUntil: "À",
  quietNone: "Aucune",
  mandatory: "Les alertes obligatoires arrivent toujours. Ces limites ne s’y appliquent pas.",
  retention: "Durée de conservation",
  retentionHost: "Selon le serveur",
  retentionDays: "Durée de conservation en jours",
  processor: "Traitement",
  local: "Local, sans modèle. Les données restent sur ce serveur.",
  onlyLocal: "Le serveur propose uniquement le traitement local.",
  tokensFirst: "Un modèle ne peut être choisi qu’avec un budget de jetons.",
  destination: "Les données vont à",
  end: "Fin",
  untilRevoked: "Jusqu’à révocation",
  withAssignment: "En même temps que l’affectation",
  days: "jours",
  ownDays: "Nombre de jours personnalisé",
  duties: "Tâches en vigueur",
  observe: "Observer seulement",
  noGrant: "Aucune tâche accordée. L’assistant n’a aucun droit sur ces constats.",
  learnRetention: "L’apprentissage doit prendre fin pendant la durée de conservation. Choisissez cette durée ou une fin plus proche.",
  humanOnly: "Vous seul pouvez le faire. Aucun assistant ne reçoit ces droits :",
  readOnly: "Lecture seule. Pour autoriser les modifications depuis cet appareil, exécutez ceci sur le serveur et confirmez l’aperçu :",
  notOffered: "Ce serveur ne propose pas cette fonction à cet appareil. Le serveur a besoin d’une version de harw avec protection du serveur et d’une passerelle active. Cet appareil doit appartenir au propriétaire et avoir accès au chat.",
  notShared: "Cette fonction n’est pas activée pour cet appareil. Exécutez ceci sur le serveur, vérifiez l’aperçu, puis répétez la commande avec la valeur --confirm affichée :",
  shareModes: "Avec « read » au lieu de « manage », cet appareil peut seulement consulter. Avec « off », l’accès prend fin.",
  deviceId: "<ID de l’appareil>",
  instanceId: "<instance>",
  create: "Nouvelle affectation",
  changeTerms: "Modifier les conditions",
  changeDuties: "Modifier les tâches",
  revoke: "Retirer toutes les tâches",
  unassign: "Mettre fin à l’affectation",
  incomplete: "Choisissez au moins une règle ou un type de constat, et au plus 16 par liste. Vérifiez aussi les nombres.",
  check: "Vérifier sur le serveur",
  back: "Retour",
  endsDuties: "Cela n’accorde aucun droit et met fin à toutes les tâches précédentes. Vous choisissez les tâches dans une deuxième étape.",
  replacesDuties: "Ces tâches remplacent toutes les précédentes.",
  revokeEffect: "L’affectation reste, mais l’assistant perd tous ses droits sur ces constats.",
  unassignEffect: "L’affectation et toutes ses tâches prennent fin.",
  review: "Aperçu",
  fingerprint: "Somme de contrôle",
  confirm: "Confirmer",
  expired: "L’aperçu a expiré. Vérifiez à nouveau.",
  applied: "Modification enregistrée.",
  replay: "Cette modification était déjà enregistrée.",
  overlap: "Cet assistant accompagne déjà une partie des constats. Rien n’a été modifié :",
  changed: "L’état du serveur a changé. Rien n’a été enregistré. Rouvrez la vue.",
  protected: "Le serveur ne peut pas vérifier ses données de protection ou ses règles ne le permettent pas. Rien n’a été modifié.",
  uncertain: "La modification n’est pas confirmée. Ouvrez l’état actuel avant de décider à nouveau.",
  unavailable: "La protection du serveur est actuellement inaccessible.",
  duty: {
    orient: ["Expliquer la situation", "Résume ce qui s’est passé."],
    recommend: ["Recommander la suite", "Propose des mesures et n’en exécute aucune."],
    analyze: ["Analyser les constats", "Utilise uniquement la première règle."],
    recover: ["Préparer la remise en état", "Planifie le retour au fonctionnement normal."],
    learn: ["Apprendre des constats", "Utilise uniquement la première règle."],
    notify: ["Envoyer des messages facultatifs", "Respecte l’intervalle, la gravité et les heures calmes."],
    correlate:
      ["Relier les incidents à vos chats, tâches et terminaux", "Les liens incertains sont signalés. Aucun message, commande ou résultat n'est inclus."],
    diagnose:
      ["Exécuter les vérifications en lecture seule que vous avez autorisées", "Ne démarre rien tant que vous n'avez pas aussi choisi les sources dans le terminal."],
    chat_evidence: ["Discuter des preuves dans le chat", "Peut mentionner des preuves autorisées dans la conversation. Si le modèle choisi est aussi celui du chat, il reçoit les identifiants, heures, capteur, service, conteneur et port des constats."],
    custody: ["Tenir le registre des preuves", "Note qui a consulté chaque preuve."],
  },
  human: {
    answer_tickets: "Répondre aux demandes de décision", enforce: "Exécuter des mesures de protection", sign: "Signer les décisions",
  },
  level: { info: "Information", low: "Faible", medium: "Moyenne", high: "Élevée", critical: "Critique" },
  requestWork: "Demander un travail sur un constat",
  findings: "Relire les constats",
  noFindings: "Aucun constat n’est visible pour cet assistant en ce moment.",
  findingsUnavailable: "Les constats sont inconnus pour le moment. Le serveur ne les a ni autorisés ni confirmés. Rien n’a été envoyé.",
  findingsStale: "Cette liste a expiré. Relisez les constats.",
  noWork: "Aucune tâche en vigueur ne permet de demander ici un travail sur ce constat.",
  reviewer: "Assistant pour le deuxième examen",
  chooseReviewer: "Veuillez choisir",
  reviewersUnknown: "Vos autres assistants sont inconnus pour le moment. Relisez les constats pour demander un deuxième examen.",
  noReviewers: "Aucun autre de vos assistants n’est visible pour un deuxième examen.",
  reviewLimitTokens: "Au plus ce nombre de jetons",
  reviewLimitTime: "Au plus ce nombre de minutes",
  startWork: "Lancer ce travail",
  workLimits: "Cela n’isole, ne suspend et ne répond à rien. La demande attend au plus 15 minutes les limites de l’affectation.",
  workLost: "La réponse a été perdue. La demande a peut-être été enregistrée. Demandez seulement son état.",
  askState: "Demander l’état",
  workNotOpen: "Aucune demande ouverte pour ce travail. Elle n’a jamais été enregistrée ou est déjà terminée. Consultez d’abord le constat.",
  workGone: "L’état de cette demande ne peut plus être demandé ici. Consultez d’abord le constat.",
  workUnsupported: "La demande de travail n’est pas disponible sur ce serveur.",
  work: {
    assess:
      ["Évaluation par le modèle choisi", "Le modèle choisi évalue ce constat une fois. Sa réponse reste non confirmée."],
    recommend:
      ["Recommandation", "L’assistant enregistre une recommandation pour ce constat. Il n’exécute rien."],
    analyze:
      ["Analyse isolée (première règle seulement)", "Une tâche séparée analyse ce constat sans accès à la cible. Le serveur ne l’accepte que pour la première règle de l’affectation."],
    finding_record:
      ["Conserver l’enregistrement du constat", "Le serveur conserve une copie scellée de l’enregistrement du constat."],
    defense_audit:
      ["Conserver le journal des actions de protection", "Le serveur conserve une copie scellée du journal des actions de protection."],
    second_review:
      ["Deuxième examen par un autre assistant", "Un autre de vos assistants examine ce constat sans le premier avis. Il utilise des jetons jusqu’à la limite affichée."],
  },
  workState: {
    queued: "En attente des limites de l’affectation.",
    running: "En cours. Il n’y a pas encore de résultat.",
    done: "Terminé. Le résultat figure dans le constat.",
    not_started: "N’a certainement pas commencé.",
    refused: "Refusé. L’affectation, sa tâche ou le constat ne le permet plus.",
    unknown: "Commencé, mais la fin est inconnue. Ce n’est pas répété.",
  },
};

const TEXTS: Record<"de" | "en" | "es" | "fr", Texts> = { de, en, es, fr };

function language(): keyof typeof TEXTS {
  const lang = typeof document === "undefined" ? "" : document.documentElement.lang.slice(0, 2);
  return lang === "en" || lang === "es" || lang === "fr" ? lang : "de";
}
function texts(): Texts {
  return TEXTS[language()];
}

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function text(value: unknown): string {
  check(typeof value === "string" && value.length > 0 && value.length <= 1_024);
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, min: number, max: number): number {
  check(typeof value === "number" && Number.isInteger(value) && value >= min && value <= max);
  return value;
}
function list<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(read);
}
function known<T extends string>(names: readonly T[]) {
  return (value: unknown): T => {
    const found = names.find(name => name === value);
    check(found !== undefined);
    return found;
  };
}
function distinct<T>(rows: T[]): T[] {
  check(new Set(rows).size === rows.length);
  return rows;
}
function missing(value: unknown): value is null | undefined {
  return value === null || value === undefined;
}

function readEnd(value: Fields): End {
  if (value.until_revoked === true) {
    check(value.expires_at === undefined);
    return null;
  }
  const end = text(value.expires_at);
  check(value.until_revoked === undefined && Number.isFinite(Date.parse(end)));
  return end;
}
function readScope(value: unknown, rows = SCOPE_ROWS): Scope {
  const scope = fields(value);
  const names = (item: unknown) => distinct(list(item, rows, text));
  return { rules: names(scope.rules), classes: names(scope.classes), sources: names(scope.sources) };
}
function readPolicy(value: unknown): Policy {
  const policy = fields(value);
  const contact = fields(policy.contact);
  const quiet = missing(contact.quiet) ? undefined : fields(contact.quiet);
  return {
    cadence_secs: count(policy.cadence_secs, 60, DAY),
    max_runs: count(policy.max_runs, 1, 288),
    max_tokens: count(policy.max_tokens, 0, MAX_U32),
    concurrency: count(policy.concurrency, 1, 4),
    contact: {
      ...(quiet && { quiet: {
        time_zone: text(quiet.time_zone),
        from_minute: count(quiet.from_minute, 0, 1_439), until_minute: count(quiet.until_minute, 0, 1_439),
      } }),
      min_interval_secs: count(contact.min_interval_secs, 0, DAY),
      severity_floor: known(severities)(contact.severity_floor),
    },
    ...(!missing(policy.retain_secs) && { retain_secs: count(policy.retain_secs, 0, MAX_U32) }),
  };
}
function readProcessor(value: unknown): Processor {
  const item = fields(value);
  return { route: text(item.route), model: text(item.model), destination: text(item.destination) };
}
function readDuties(value: unknown): Duty[] {
  return distinct(list(value, duties.length, known(duties)));
}
function readTerms(value: Fields): Terms {
  return {
    scope: readScope(value.scope),
    policy: missing(value.policy) ? null : readPolicy(value.policy),
    processor: missing(value.processor) ? null : readProcessor(value.processor),
    end: readEnd(value),
  };
}
function readAssignment(value: unknown): Assignment {
  const row = fields(value);
  const revision = text(row.revision);
  check(/^[1-9]\d{0,19}$/.test(revision));
  const grant = missing(row.grant) ? null : fields(row.grant);
  return {
    ...readTerms(row), revision,
    assignment: missing(row.assignment) ? null : text(row.assignment),
    grant: grant && { duties: readDuties(grant.duties), end: readEnd(grant) },
  };
}
function readChange(value: unknown): Change {
  const change = fields(value);
  const { kind } = change;
  switch (kind) {
    case "assign": {
      const terms = readTerms(change);
      check(terms.policy !== null);
      return { ...terms, kind, assignment: missing(change.assignment) ? null : text(change.assignment) };
    }
    case "grant":
      return {
        kind, assignment: text(change.assignment),
        duties: readDuties(change.duties), end: readEnd(change),
      };
    case "revoke":
    case "unassign":
      return { kind, assignment: text(change.assignment) };
    default: throw Error();
  }
}

function readHandle(value: unknown): string {
  const handle = text(value);
  check(/^[a-f0-9]{64}$/.test(handle));
  return handle;
}
function readTask(value: unknown): Task {
  const task = fields(value);
  const { kind } = task;
  switch (kind) {
    case "assess":
    case "recommend":
    case "analyze": return { kind };
    case "collect":
      return { kind, evidence: known(["finding_record", "defense_audit"] as const)(task.evidence) };
    case "second_review":
      return {
        kind, reviewer: readHandle(task.reviewer),
        max_tokens: count(task.max_tokens, 2_048, 100_000), wall_secs: count(task.wall_secs, 10, 3_600),
      };
    default: throw Error();
  }
}
function readFinding(value: unknown): Finding {
  const row = fields(value);
  return {
    finding: readHandle(row.finding), rule: text(row.rule),
    work: distinct(list(row.work, works.length, known(works))),
    processor: missing(row.processor) ? null : readProcessor(row.processor),
  };
}
function readReviewer(value: unknown): Reviewer {
  const row = fields(value);
  return { reviewer: readHandle(row.reviewer), name: text(row.name) };
}

/** `undefined` means unreadable. This never throws. */
export function readDefense(value: unknown): Defense | undefined {
  try {
    const answer = fields(value);
    const { status } = answer;
    switch (status) {
      case "view": {
        const choices = fields(answer.choices);
        const assignments = list(answer.assignments, 16, readAssignment);
        check(assignments.every(row => row.assignment !== null));
        distinct(assignments.map(row => row.assignment));
        const human = distinct(list(answer.human_only, humans.length, known(humans)));
        check(human.length === humans.length);
        return {
          status, writable: flag(answer.writable), valid_ms: count(answer.valid_ms, 0, 90_000),
          assignments, human_only: human,
          choices: { ...readScope(choices, 64), processors: list(choices.processors, 8, readProcessor) },
        };
      }
      case "review": {
        const review = text(answer.review);
        const fingerprint = text(answer.fingerprint);
        check(/^[a-f0-9]{64}$/.test(review) && /^[a-f0-9]{64}$/.test(fingerprint));
        const change = readChange(answer.change);
        const device = flag(answer.device);
        check(device === (change.kind === "assign" || change.kind === "grant"));
        return { status, review, fingerprint, change, device, valid_ms: count(answer.valid_ms, 0, 90_000) };
      }
      case "applied":
        return {
          status, replay: flag(answer.replay),
          assignment: missing(answer.assignment) ? null : readAssignment(answer.assignment),
        };
      case "findings": {
        const findings = list(answer.findings, 16, readFinding);
        distinct(findings.map(row => row.finding));
        check(answer.reviewers !== undefined);
        return {
          status, writable: flag(answer.writable), valid_ms: count(answer.valid_ms, 0, 90_000), findings,
          reviewers: answer.reviewers === null ? null : list(answer.reviewers, 64, readReviewer),
        };
      }
      case "work_review": {
        const work = readTask(answer.work);
        const reviewer = missing(answer.reviewer) ? null : text(answer.reviewer);
        const processor = missing(answer.processor) ? null : readProcessor(answer.processor);
        check(answer.device === true && (work.kind === "second_review") === (reviewer !== null)
          && (work.kind !== "assess" || processor !== null));
        return {
          status, review: readHandle(answer.review), finding: readHandle(answer.finding), rule: text(answer.rule),
          work, processor, reviewer, fingerprint: readHandle(answer.fingerprint),
          valid_ms: count(answer.valid_ms, 0, 90_000),
        };
      }
      case "work": return { status, state: known(workStates)(answer.state) };
      case "overlap": return { status, display_name: text(answer.display_name) };
      case "not_shared": return { status, instance: text(answer.instance) };
      case "conflict":
      case "protected":
      case "changed":
      case "uncertain":
      case "unavailable":
      case "work_lost":
      case "work_not_open":
      case "work_unsupported":
      case "findings_unavailable":
      case "not_offered": return { status };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

// A view that is opened again must not restart the clock of its answer.
const seen = new WeakMap<object, number>();

function remaining(data: unknown, valid: number): number {
  if (typeof data !== "object" || data === null) return 0;
  const now = performance.now();
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return valid - (now - since);
}

function useDefense(data: unknown): { answer: Defense | undefined; fresh: boolean } {
  const answer = useMemo(() => readDefense(data), [data]);
  const [expired, setExpired] = useState<unknown>();
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  const fresh = valid === undefined || (expired !== data && remaining(data, valid) > 0);
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, valid)));
    return () => window.clearTimeout(timer);
  }, [data, valid]);
  return { answer, fresh };
}

function defaults(): Policy {
  return {
    cadence_secs: HOUR, max_runs: 24, max_tokens: 0, concurrency: 1,
    contact: { min_interval_secs: HOUR, severity_floor: "medium" },
  };
}

function valid(scope: Scope, policy: Policy): boolean {
  try {
    readScope(scope);
    readPolicy(policy);
    const { quiet } = policy.contact;
    return scope.rules.length + scope.classes.length > 0
      && policy.retain_secs !== 0 && (!quiet || quiet.from_minute !== quiet.until_minute);
  } catch {
    return false;
  }
}

function clock(minute: number): string {
  return String(Math.floor(minute / 60)).padStart(2, "0") + ":" + String(minute % 60).padStart(2, "0");
}
function minutes(value: string): number {
  return /^\d{2}:\d{2}$/.test(value) ? Number(value.slice(0, 2)) * 60 + Number(value.slice(3)) : -1;
}
function amount(value: number): string {
  return value.toLocaleString(language(), { maximumFractionDigits: 2 });
}
function union(offered: string[], kept: string[] | undefined): string[] {
  return [...new Set([...offered, ...(kept ?? [])])];
}
function toggled<T>(rows: T[], item: T): T[] {
  return rows.includes(item) ? rows.filter(row => row !== item) : [...rows, item];
}

function Ending({ value }: { value: End }) {
  if (value === null) return <>{texts().untilRevoked}</>;
  return <time dateTime={value}>{new Date(value).toLocaleString(language(), { dateStyle: "medium", timeStyle: "medium" })}</time>;
}

function Names({ rows }: { rows: string[] }) {
  return <>{rows.map((row, index) => <span key={row}>{index > 0 && ", "}<bdi>{row}</bdi></span>)}</>;
}

function ScopeFacts({ scope }: { scope: Scope }) {
  const t = texts();
  return <>
    {scope.rules.length > 0 && <div><dt>{t.rules}</dt><dd><Names rows={scope.rules} /></dd></div>}
    {scope.classes.length > 0 && <div><dt>{t.classes}</dt><dd><Names rows={scope.classes} /></dd></div>}
    <div><dt>{t.sources}</dt><dd>{scope.sources.length ? <Names rows={scope.sources} /> : t.sourcesAll}</dd></div>
  </>;
}

function ProcessorText({ value }: { value: Processor | null }) {
  const t = texts();
  if (!value) return <>{t.local}</>;
  return <><bdi>{value.route}</bdi> · <bdi>{value.model}</bdi> · {t.destination} <bdi>{value.destination}</bdi></>;
}

function TermFacts({ terms }: { terms: Terms }) {
  const t = texts();
  const { policy, processor } = terms;
  const quiet = policy?.contact.quiet;
  return <dl className="assistant-facts">
    <ScopeFacts scope={terms.scope} />
    {policy && <>
      <div><dt>{t.cadence}</dt><dd>{amount(policy.cadence_secs / 60)}</dd></div>
      <div><dt>{t.runs}</dt><dd>{policy.max_runs}</dd></div>
      <div><dt>{t.tokens}</dt><dd>{policy.max_tokens || t.tokensNone}</dd></div>
      <div><dt>{t.parallel}</dt><dd>{policy.concurrency}</dd></div>
      <div><dt>{t.notify}: {t.interval}</dt><dd>{amount(policy.contact.min_interval_secs / 60)}</dd></div>
      <div><dt>{t.notify}: {t.severity}</dt><dd>{t.level[policy.contact.severity_floor]}</dd></div>
      <div><dt>{t.quiet}</dt><dd>{quiet
        ? <>{clock(quiet.from_minute)}–{clock(quiet.until_minute)} · <bdi>{quiet.time_zone}</bdi></> : t.quietNone}</dd></div>
      <div><dt>{t.retention}</dt><dd>{policy.retain_secs === undefined
        ? t.retentionHost : `${amount(policy.retain_secs / DAY)} ${t.days}`}</dd></div>
    </>}
    <div><dt>{t.processor}</dt><dd><ProcessorText value={processor} /></dd></div>
    <div><dt>{t.end}</dt><dd><Ending value={terms.end} /></dd></div>
  </dl>;
}

function DutyList({ value }: { value: Duty[] }) {
  const t = texts();
  if (!value.length) return <p>{t.observe}</p>;
  return <ul>{value.map(duty => <li key={duty}>{t.duty[duty][0]} · {t.duty[duty][1]}</li>)}</ul>;
}

function Command({ instance }: { instance: string }) {
  const t = texts();
  const target = /^[A-Za-z0-9][A-Za-z0-9._:-]{0,199}$/.test(instance) ? instance : t.instanceId;
  return <code>harw dod assistant --owner-device {t.deviceId} --instance {target} share --access manage</code>;
}

function Choices({ label, rows, chosen, disabled, onToggle }: {
  label: string; rows: string[]; chosen: string[]; disabled: boolean; onToggle: (name: string) => void;
}) {
  if (!rows.length) return null;
  return <fieldset disabled={disabled}>
    <legend>{label}</legend>
    {rows.map(name => <label key={name}>
      <input type="checkbox" checked={chosen.includes(name)} onChange={() => onToggle(name)} />
      <bdi>{name}</bdi>
    </label>)}
  </fieldset>;
}

function Amount({ label, value, min, max, step = 1, onChange }: {
  label: string; value: number; min: number; max: number; step?: number | "any"; onChange: (value: number) => void;
}) {
  return <label>{label}
    <input type="number" inputMode="numeric" min={min} max={max} step={step}
      value={Number.isNaN(value) ? "" : value} onChange={event => onChange(event.currentTarget.valueAsNumber)} />
  </label>;
}

/** Null lasts until revoked, or as long as the assignment. NaN is unfinished. */
function EndChoice({ value, unlimited, retention, onChange }: {
  value: number | null; unlimited: string; retention?: number; onChange: (value: number | null) => void;
}) {
  const t = texts();
  const [own, setOwn] = useState(false);
  const presets = [7, 30, 90].map(days => days * DAY);
  // A chosen retention period stays the visible end when learning is taken out.
  const kept = own || value === null || value === retention || presets.includes(value) ? null : value;
  const chosen = own ? "own" : value === null ? "none" : String(value);
  return <>
    <label>{t.end}
      <select value={chosen} onChange={event => {
        const next = event.currentTarget.value;
        setOwn(next === "own");
        onChange(next === "none" ? null : next === "own" ? NaN : Number(next));
      }}>
        <option value="none">{unlimited}</option>
        {presets.filter(secs => secs !== retention).map(secs => <option key={secs} value={secs}>{secs / DAY} {t.days}</option>)}
        {retention !== undefined && <option value={retention}>{t.retention} ({amount(retention / DAY)} {t.days})</option>}
        {kept !== null && <option value={kept}>{amount(kept / DAY)} {t.days}</option>}
        <option value="own">{t.ownDays}</option>
      </select>
    </label>
    {own && <Amount label={t.ownDays} min={1} max={3_650} value={value === null ? NaN : value / DAY}
      onChange={days => onChange(days * DAY)} />}
  </>;
}

function finished(lifetime: number | null): boolean {
  return lifetime === null || (Number.isInteger(lifetime) && lifetime >= 1 && lifetime <= 3_650 * DAY);
}

function TermsForm({ view, row, disabled, onCheck }: {
  view: View; row?: Assignment; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const t = texts();
  const [scope, setScope] = useState<Scope>(row?.scope ?? { rules: [], classes: [], sources: [] });
  const [policy, setPolicy] = useState<Policy>(row?.policy ?? defaults);
  const [processor, setProcessor] = useState<number | null>(() => {
    const at = view.choices.processors.findIndex(item => row?.processor
      && item.route === row.processor.route && item.model === row.processor.model
      && item.destination === row.processor.destination);
    return at < 0 ? null : at;
  });
  const [lifetime, setLifetime] = useState<number | null>(null);
  const { quiet } = policy.contact;
  const contact = (change: Partial<Policy["contact"]>) =>
    setPolicy({ ...policy, contact: { ...policy.contact, ...change } });
  const model = policy.max_tokens > 0 ? processor : null;
  const ready = valid(scope, policy) && finished(lifetime);
  return <>
    {row && !row.policy && <p>{t.older}</p>}
    <p>{t.endsDuties}</p>
    {(["rules", "classes", "sources"] as const).map(kind => <Choices key={kind} label={t[kind]} disabled={disabled}
      rows={union(view.choices[kind], row?.scope[kind])} chosen={scope[kind]}
      onToggle={name => setScope({ ...scope, [kind]: toggled(scope[kind], name) })} />)}
    <p>{t.sourcesHint}</p>
    <fieldset disabled={disabled}>
      <legend>{t.limits}</legend>
      <Amount label={t.cadence} min={1} max={1_440} step="any" value={policy.cadence_secs / 60}
        onChange={value => setPolicy({ ...policy, cadence_secs: Math.round(value * 60) })} />
      <Amount label={t.runs} min={1} max={288} value={policy.max_runs}
        onChange={value => setPolicy({ ...policy, max_runs: value })} />
      <Amount label={t.tokens} min={0} max={MAX_U32} value={policy.max_tokens}
        onChange={value => setPolicy({ ...policy, max_tokens: value })} />
      <Amount label={t.parallel} min={1} max={4} value={policy.concurrency}
        onChange={value => setPolicy({ ...policy, concurrency: value })} />
      <label>
        <input type="checkbox" checked={policy.retain_secs === undefined} onChange={event => {
          const { retain_secs: _, ...rest } = policy;
          setPolicy(event.currentTarget.checked ? rest : { ...rest, retain_secs: 30 * DAY });
        }} />
        {t.retention}: {t.retentionHost}
      </label>
      {policy.retain_secs !== undefined && <Amount label={t.retentionDays} min={1} max={3_650} step="any"
        value={policy.retain_secs / DAY}
        onChange={value => setPolicy({ ...policy, retain_secs: Math.round(value * DAY) })} />}
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{t.notify}</legend>
      <Amount label={t.interval} min={0} max={1_440} step="any" value={policy.contact.min_interval_secs / 60}
        onChange={value => contact({ min_interval_secs: Math.round(value * 60) })} />
      <label>{t.severity}
        <select value={policy.contact.severity_floor}
          onChange={event => contact({ severity_floor: known(severities)(event.currentTarget.value) })}>
          {severities.map(level => <option key={level} value={level}>{t.level[level]}</option>)}
        </select>
      </label>
      <label>
        <input type="checkbox" checked={!!quiet} onChange={event => contact({
          quiet: event.currentTarget.checked ? {
            time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC",
            from_minute: 22 * 60, until_minute: 7 * 60,
          } : undefined,
        })} />
        {t.quiet}
      </label>
      {quiet && <>
        <label>{t.quietFrom}
          <input type="time" value={quiet.from_minute < 0 ? "" : clock(quiet.from_minute)}
            onChange={event => contact({ quiet: { ...quiet, from_minute: minutes(event.currentTarget.value) } })} />
        </label>
        <label>{t.quietUntil}
          <input type="time" value={quiet.until_minute < 0 ? "" : clock(quiet.until_minute)}
            onChange={event => contact({ quiet: { ...quiet, until_minute: minutes(event.currentTarget.value) } })} />
        </label>
        <small><bdi>{quiet.time_zone}</bdi></small>
      </>}
      <p>{t.mandatory}</p>
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{t.processor}</legend>
      <label><input type="radio" checked={model === null} onChange={() => setProcessor(null)} />{t.local}</label>
      {view.choices.processors.length === 0 ? <p>{t.onlyLocal}</p>
        : policy.max_tokens > 0 ? view.choices.processors.map((item, index) => <label key={index}>
          <input type="radio" checked={model === index} onChange={() => setProcessor(index)} />
          <span><bdi>{item.route}</bdi> · <bdi>{item.model}</bdi> · {t.destination} <bdi>{item.destination}</bdi></span>
        </label>) : <p>{t.tokensFirst}</p>}
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{t.end}</legend>
      <EndChoice value={lifetime} unlimited={t.untilRevoked} onChange={setLifetime} />
    </fieldset>
    {!ready && <p role="status">{t.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => onCheck({
      kind: "assign", assignment: row?.assignment ?? null, scope, policy, processor: model, lifetime_secs: lifetime,
    })}>{t.check}</button>
  </>;
}

function DutiesForm({ row, disabled, onCheck }: {
  row: Assignment & { assignment: string }; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const t = texts();
  const [chosen, setChosen] = useState<Duty[]>(row.grant?.duties ?? []);
  const [lifetime, setLifetime] = useState<number | null>(null);
  const retention = chosen.includes("learn") ? row.policy?.retain_secs : undefined;
  // The bridge compares a limited assignment with the clock of the server.
  const late = retention !== undefined && (lifetime === null ? row.end === null : lifetime > retention);
  return <>
    <dl className="assistant-facts">
      <ScopeFacts scope={row.scope} />
      <div><dt>{t.end}</dt><dd><Ending value={row.end} /></dd></div>
    </dl>
    <p>{t.replacesDuties}</p>
    {!row.policy && <p>{t.olderDuties}</p>}
    <fieldset disabled={disabled}>
      <legend>{t.changeDuties}</legend>
      {duties.filter(duty => row.policy || !limited.includes(duty)).map(duty => <label key={duty}>
        <input type="checkbox" checked={chosen.includes(duty)} onChange={() => setChosen(toggled(chosen, duty))} />
        <span>{t.duty[duty][0]} <small>{t.duty[duty][1]}</small></span>
      </label>)}
      {!chosen.length && <p>{t.observe}</p>}
      <EndChoice value={lifetime} retention={retention} onChange={setLifetime}
        unlimited={row.end === null ? t.untilRevoked : t.withAssignment} />
    </fieldset>
    {late && <p role="status">{t.learnRetention}</p>}
    <button className="primary" disabled={disabled || late || !finished(lifetime)} onClick={() => onCheck({
      kind: "grant", assignment: row.assignment, duties: chosen, lifetime_secs: lifetime,
    })}>{t.check}</button>
  </>;
}

/** Only what the server has previewed, never the form. */
function ChangeFacts({ change, view }: { change: Change; view: View | undefined }) {
  const t = texts();
  const at = view?.assignments.findIndex(row => row.assignment === change.assignment) ?? -1;
  const row = view?.assignments[at];
  const target = change.assignment !== null && at >= 0 && <p>{t.assignment} {at + 1}</p>;
  switch (change.kind) {
    case "assign": return <>
      <h4>{change.assignment === null ? t.create : t.changeTerms}</h4>
      {target}
      <TermFacts terms={change} />
      <p>{t.endsDuties}</p>
    </>;
    case "grant": return <>
      <h4>{t.changeDuties}</h4>
      {target}
      {row && <dl className="assistant-facts"><ScopeFacts scope={row.scope} /></dl>}
      <DutyList value={change.duties} />
      <p>{t.end}: <Ending value={change.end} /></p>
      <p>{t.replacesDuties}</p>
    </>;
    case "revoke": return <><h4>{t.revoke}</h4>{target}<p>{t.revokeEffect}</p></>;
    case "unassign": return <><h4>{t.unassign}</h4>{target}<p>{t.unassignEffect}</p></>;
  }
}

function AssignmentFacts({ row, label }: { row: Assignment; label: ReactNode }) {
  const t = texts();
  return <>
    <h4>{label}</h4>
    {!row.policy && <p>{t.older}</p>}
    <TermFacts terms={row} />
    <h5>{t.duties}</h5>
    {row.grant ? <>
      <DutyList value={row.grant.duties} />
      <p>{t.end}: <Ending value={row.grant.end} /></p>
    </> : <p>{t.noGrant}</p>}
  </>;
}

function offered(task: Task): Work {
  return task.kind === "collect" ? task.evidence : task.kind;
}

/** Both sides are built in the same order of fields. */
function sameTask(left: Task, right: Task): boolean {
  return JSON.stringify(left) === JSON.stringify(right);
}

function SecondReviewForm({ reviewers, disabled, onAsk }: {
  reviewers: Reviewer[] | null; disabled: boolean; onAsk: (task: Task) => void;
}) {
  const t = texts();
  const [reviewer, setReviewer] = useState("");
  const [tokens, setTokens] = useState<number>(reviewTokens[0]);
  const [secs, setSecs] = useState<number>(reviewSecs[0]);
  const [name, effect] = t.work.second_review;
  return <fieldset disabled={disabled}>
    <legend>{name}</legend>
    <p>{effect}</p>
    {reviewers === null ? <p>{t.reviewersUnknown}</p> : !reviewers.length ? <p>{t.noReviewers}</p> : <>
      <label>{t.reviewer}
        <select value={reviewer} onChange={event => setReviewer(event.currentTarget.value)}>
          <option value="">{t.chooseReviewer}</option>
          {reviewers.map(row => <option key={row.reviewer} value={row.reviewer}>{row.name}</option>)}
        </select>
      </label>
      <label>{t.reviewLimitTokens}
        <select value={tokens} onChange={event => setTokens(Number(event.currentTarget.value))}>
          {reviewTokens.map(value => <option key={value} value={value}>{amount(value)}</option>)}
        </select>
      </label>
      <label>{t.reviewLimitTime}
        <select value={secs} onChange={event => setSecs(Number(event.currentTarget.value))}>
          {reviewSecs.map(value => <option key={value} value={value}>{amount(value / 60)}</option>)}
        </select>
      </label>
      <button disabled={disabled || !reviewers.some(row => row.reviewer === reviewer)} onClick={() => onAsk({
        kind: "second_review", reviewer, max_tokens: tokens, wall_secs: secs,
      })}>{t.check}</button>
    </>}
  </fieldset>;
}

function FindingWork({ row, reviewers, disabled, onAsk }: {
  row: Finding; reviewers: Reviewer[] | null; disabled: boolean; onAsk: (task: Task) => void;
}) {
  const t = texts();
  if (!row.work.length) return <p>{t.noWork}</p>;
  return <>
    {row.work.map(kind => {
      if (kind === "second_review") {
        return <SecondReviewForm key={kind} reviewers={reviewers} disabled={disabled} onAsk={onAsk} />;
      }
      const task: Task = kind === "finding_record" || kind === "defense_audit"
        ? { kind: "collect", evidence: kind } : { kind };
      const [name, effect] = t.work[kind];
      return <p key={kind}>
        <button disabled={disabled} onClick={() => onAsk(task)}>{name}</button> <small>{effect}</small>
      </p>;
    })}
  </>;
}

/** Exactly the previewed work. */
function WorkFacts({ value }: { value: WorkReview }) {
  const t = texts();
  const { work } = value;
  const [name, effect] = t.work[offered(work)];
  return <>
    <h5><bdi>{value.rule}</bdi></h5>
    <p>{name}</p>
    <p>{effect}</p>
    {work.kind === "assess" && <p>{t.processor}: <ProcessorText value={value.processor} /></p>}
    {work.kind === "second_review" && <dl className="assistant-facts">
      <div><dt>{t.reviewer}</dt><dd><bdi>{value.reviewer}</bdi></dd></div>
      <div><dt>{t.reviewLimitTokens}</dt><dd>{amount(work.max_tokens)}</dd></div>
      <div><dt>{t.reviewLimitTime}</dt><dd>{amount(work.wall_secs / 60)}</dd></div>
    </dl>}
    <p>{t.workLimits}</p>
  </>;
}

type Form = { kind: "assign"; row?: Assignment } | { kind: "grant"; row: Assignment & { assignment: string } };

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const t = texts();
  const data = state.domains?.defense;
  const { answer, fresh } = useDefense(data);
  // The last view stays behind a review and holds the names of the form.
  const [kept, setKept] = useState<{ data: unknown; view: View }>();
  if (answer?.status === "view" && kept?.data !== data) setKept({ data, view: answer });
  const view = answer?.status === "view" ? answer : kept?.view;
  const [form, setForm] = useState<Form>();
  const [wish, setWish] = useState<Wish>();
  const [closed, setClosed] = useState<unknown>();
  const [sent, setSent] = useState<unknown>();
  // The work that was asked for last, and whether only its state was read.
  const [order, setOrder] = useState<{ finding: string; work: Task }>();
  const [stateOnly, setStateOnly] = useState(false);
  const disabled = busy || session.pending;
  const instance = session.view?.instance ?? "";

  function open() {
    setForm(undefined);
    setWish(undefined);
    setOrder(undefined);
    setStateOnly(false);
    void run({ action: "domain", domain: "defense", operation: { op: "open" } });
  }
  function preview(change: Wish) {
    setWish(change);
    setClosed(data);
    void run({ action: "domain", domain: "defense", operation: { op: "preview", change } });
  }
  function apply(review: Review, code?: string) {
    if (!wish) return;
    // One confirmation per preview, whatever becomes of the answer.
    setSent(data);
    setForm(undefined);
    void run({ action: "domain", domain: "defense", operation: { op: "apply", review: review.review, change: wish } }, code);
  }
  function findings() {
    setForm(undefined);
    setWish(undefined);
    setOrder(undefined);
    setStateOnly(false);
    void run({ action: "domain", domain: "defense", operation: { op: "findings" } });
  }
  function ask(finding: string, work: Task) {
    setOrder({ finding, work });
    void run({ action: "domain", domain: "defense", operation: { op: "ask", finding, work } });
  }
  function start(review: WorkReview, code: string) {
    if (!order) return;
    // Like a change. Afterwards only the state can be asked for.
    setSent(data);
    void run({
      action: "domain", domain: "defense",
      operation: { op: "start", review: review.review, finding: order.finding, work: order.work },
    }, code);
  }
  function askState() {
    setStateOnly(true);
    void run({ action: "domain", domain: "defense", operation: { op: "state" } });
  }
  const toFindings = <button disabled={disabled} onClick={findings}>{t.findings}</button>;
  const stateButton = <button disabled={disabled} onClick={askState}>{t.askState}</button>;
  const again = <button disabled={disabled} onClick={open}>{t.again}</button>;

  if (data === undefined) {
    return <><p>{t.intro}</p><button disabled={disabled} onClick={open}>{t.open}</button></>;
  }
  if (!answer) return <><p role="alert">{t.unreadable}</p>{again}</>;
  if (sent === data && answer.status === "work_review") {
    return <>{!busy && <><p role="alert">{t.workLost}</p>{stateButton}</>}{toFindings}</>;
  }
  if (sent === data) return <>{!busy && <p role="alert">{t.uncertain}</p>}{again}</>;

  const live = answer.status === "review" && fresh && closed !== data && wish?.kind === answer.change.kind;
  // An unfinished form survives a refusal and an ended preview. It stays
  // mounted behind the preview, so that going back finds every entry.
  const editing = !!form && !!view && (answer.status === "view" || answer.status === "overlap"
    || answer.status === "protected" || (answer.status === "review" && !live));
  const next = editing ? null : again;

  function body(shown: Defense): ReactNode {
    switch (shown.status) {
      case "view": return !editing && <>
        {!fresh && <p role="status">{t.stale}</p>}
        {!shown.assignments.length && <p>{t.none}</p>}
        {shown.assignments.map((row, index) => <article key={row.assignment}>
          <AssignmentFacts row={row} label={`${t.assignment} ${index + 1}`} />
          {shown.writable && row.assignment !== null && <div className="assistant-bar">
            <button disabled={disabled} onClick={() => setForm({ kind: "assign", row })}>{t.changeTerms}</button>
            <button disabled={disabled}
              onClick={() => setForm({ kind: "grant", row: { ...row, assignment: row.assignment! } })}>{t.changeDuties}</button>
            {row.grant && <button disabled={disabled}
              onClick={() => preview({ kind: "revoke", assignment: row.assignment! })}>{t.revoke}</button>}
            <button disabled={disabled}
              onClick={() => preview({ kind: "unassign", assignment: row.assignment! })}>{t.unassign}</button>
          </div>}
        </article>)}
        <p>{t.humanOnly}</p>
        <ul>{shown.human_only.map(action => <li key={action}>{t.human[action]}</li>)}</ul>
        {!shown.writable ? <><p>{t.readOnly}</p><Command instance={instance} /></>
          : shown.choices.rules.length + shown.choices.classes.length === 0 ? <p>{t.noChoices}</p>
            : shown.assignments.length < 16
              && <button disabled={disabled} onClick={() => setForm({ kind: "assign" })}>{t.create}</button>}
        {shown.writable && shown.assignments.some(row => row.grant?.duties.some(duty => suited.includes(duty)))
          && <button disabled={disabled} onClick={findings}>{t.requestWork}</button>}
        {again}
      </>;
      case "findings": return <>
        {!fresh && <p role="status">{t.findingsStale}</p>}
        {!shown.writable && <><p>{t.readOnly}</p><Command instance={instance} /></>}
        {!shown.findings.length && <p>{t.noFindings}</p>}
        {shown.findings.map(row => <article key={row.finding}>
          <h4><bdi>{row.rule}</bdi></h4>
          {shown.writable && <FindingWork row={row} reviewers={shown.reviewers} disabled={disabled || !fresh}
            onAsk={work => ask(row.finding, work)} />}
        </article>)}
        {toFindings}{again}
      </>;
      case "work_review": return !fresh || order?.finding !== shown.finding || !sameTask(order.work, shown.work)
        ? <><p role="status">{t.expired}</p>{toFindings}</> : <>
          <h4>{t.review}</h4>
          <p>{session.view?.name}</p>
          <WorkFacts value={shown} />
          <p>{t.fingerprint} <code>{shown.fingerprint}</code></p>
          <CodeForm review={shown.review} host={session.host} label={t.startWork} disabled={disabled}
            onCode={code => start(shown, code)} />
          {toFindings}
        </>;
      case "work": return <>
        <p role="status">{t.workState[shown.state]}</p>
        {(shown.state === "queued" || shown.state === "running") && stateButton}{toFindings}
      </>;
      case "work_lost": return <><p role="alert">{t.workLost}</p>{stateButton}{toFindings}</>;
      case "work_not_open": return <><p role="status">{t.workNotOpen}</p>{toFindings}</>;
      case "work_unsupported": return <><p>{t.workUnsupported}</p>{again}</>;
      case "findings_unavailable": return <><p role="alert">{t.findingsUnavailable}</p>{toFindings}{again}</>;
      case "review": return !live ? <>{!fresh && <p role="status">{t.expired}</p>}{next}</> : <>
        <h4>{t.review}</h4>
        <p>{session.view?.name}</p>
        <ChangeFacts change={shown.change} view={view} />
        <p>{t.fingerprint} <code>{shown.fingerprint}</code></p>
        {shown.device
          ? <CodeForm review={shown.review} host={session.host} label={t.confirm} disabled={disabled}
            onCode={code => apply(shown, code)} />
          : <button className="primary" disabled={disabled} onClick={() => apply(shown)}>{t.confirm}</button>}
        <button disabled={disabled} onClick={() => setClosed(data)}>{t.back}</button>
      </>;
      case "applied": return <>
        <p role="status">{shown.replay ? t.replay : t.applied}</p>
        {shown.assignment && <AssignmentFacts row={shown.assignment} label={t.assignment} />}
        {again}
      </>;
      case "overlap": return <><p role="alert">{t.overlap} <bdi>{shown.display_name}</bdi></p>{next}</>;
      case "protected": return <><p role="alert">{t.protected}</p>{next}</>;
      case "not_shared": return <>
        <p>{t.notShared}</p>
        <Command instance={shown.instance} />
        <p>{t.shareModes}</p>
        {again}
      </>;
      case "not_offered": return <p>{t.notOffered}</p>;
      case "conflict":
      // Without the kept order nobody knows what became of it.
      case "changed": return <><p role="alert">{stateOnly ? t.workGone : t.changed}</p>{again}</>;
      case "uncertain": return <><p role="alert">{t.uncertain}</p>{again}</>;
      case "unavailable": return <><p role="alert">{t.unavailable}</p>{again}</>;
    }
  }

  return <>
    {body(answer)}
    {form && view && <div hidden={!editing}>
      <h4>{form.row ? form.kind === "grant" ? t.changeDuties : t.changeTerms : t.create}</h4>
      {form.kind === "grant" ? <DutiesForm row={form.row} disabled={disabled} onCheck={preview} />
        : <TermsForm view={view} row={form.row} disabled={disabled} onCheck={preview} />}
      <button disabled={disabled} onClick={open}>{t.back}</button>
    </div>}
  </>;
}

// Another assistant never inherits a draft or a review.
function DefensePanel(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const defense: Slot = {
  section: { get label() { return texts().title; }, View: DefensePanel },
};
