import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Teams that work with the assistant. One page is one section as the server
// read it. Rows and people are named by handles of the bridge. Texts of other
// assistants are unverified foreign text and only ever rendered as text. A
// missing number is unknown and never shown as zero.

type Who = { person: string | null; name: string; own: boolean };
type Goal = { kind: "text"; text: string } | { kind: "plan"; project: string; plan: string; revision: string };
type Content = {
  name: string; members: { who: Who; role: string }[]; coordinator: Who; goal: Goal;
  max_tokens: string; wall_secs: number; deadline: string;
};
type Team = {
  team: string; revision: string; archived: boolean; content: Content;
  used_tokens: string | null; used_wall_secs: string | null; editable: boolean; plannable: boolean;
  /** "ready", or why the selected assistant cannot get a permission to ask here. */
  ask: string;
};
type Step = { project: string; plan: string; plan_revision: string; step: string };
type Grant = {
  /** Null for work without a plan step. */
  place: Step | null;
  team: string; issuer: Who; recipient: Who; kind: string; max_bytes: string | null; max_tokens: string | null;
  wall_secs: string | null; expires_at: string; revoked: boolean; revocable: boolean; requestable: boolean;
  /** Empty if the server does not name the approved content. */
  artifacts: string[];
};
type Contribution = {
  team: string | null; issuer: Who; recipient: Who; kind: string; step: string | null; state: string;
  blocked: string | null; stale: boolean | null; updated_at: string | null; cancellable: boolean;
};
type Spec = {
  brief: string; criteria: string[]; dependencies: string[]; artifacts: string[];
  max_tokens: string; wall_secs: number; deadline: string;
};
type Proposal = Step & {
  team: string; recipient: Who; kind: string; spec: Spec; granted: boolean; used: boolean;
  blocked: string | null; stale: boolean | null; approvable: boolean;
};
type Evidence = Step & {
  team: string | null; work: string; result: string; linked: boolean | null; stale: boolean | null;
};
/** The owner's permission for one assistant to ask another by itself. */
type Permission = {
  id: string; revision: string; team: string; issuer: Who; recipient: Who; kind: string; mode: string;
  max_requests: number; max_tokens: string; used: number | null;
  /** Null stands until it is withdrawn. */
  expires_at: string | null; revoked: boolean; expired: boolean; withdrawable: boolean;
  /** The number counts per 24 hours, and no request needs a grant of its own. */
  daily: boolean;
  /** Each request only becomes a suggestion. The number counts those per 24 hours. */
  ask_first: boolean;
};
/** Work that an assistant would like another one to do. It starts nothing. */
type Suggestion = {
  permission: string; revision: string; team: string; issuer: Who; recipient: Who; kind: string;
  /** Unverified text of the assistant. Null after an answer or the end. */
  brief: string | null;
  max_tokens: string; wall_secs: string; asked_at: string; expires_at: string; state: string;
  contribution: boolean; can_answer: boolean;
};
type Named<T> = T & { row: string };
type Rows =
  | { section: "teams"; rows: Named<Team>[] }
  | { section: "grants"; rows: Named<Grant>[] }
  | { section: "contributions"; rows: Named<Contribution>[] }
  | { section: "proposals"; rows: Named<Proposal>[] }
  | { section: "evidence"; rows: Named<Evidence>[] }
  | { section: "permissions"; rows: Named<Permission>[] }
  | { section: "wishes"; rows: Named<Suggestion>[] };
type Person = { person: string; name: string; own: boolean };
type Page = Rows & {
  status: "page"; archived: boolean; team: string | null; writable: boolean; valid_ms: number;
  more: boolean; limited: boolean; people: Person[];
  /** Only permissions tell whether the server knows the mode that asks first. */
  ask_first_supported: boolean | null;
};
type Output = {
  findings: string[]; limitations: string[]; open_questions: string[];
  checks: { criterion: string; outcome: string; note: string | null }[];
};
type Compared = {
  team: string | null; issuer: Who; kind: string; brief: string; limited: boolean;
  /** One outcome for each row, null without a result. */
  criteria: { criterion: string; disagreement: boolean; unresolved: boolean; outcomes: (string | null)[] }[];
  rows: Named<{
    contribution: Contribution; output: Output | null; omitted: boolean; critique: string | null;
    tokens: string | null; wall_secs: string | null;
  }>[];
  critiques: Named<Grant>[];
};
/** One assistant of a task. Null is a part without accepted work, which did not fail. */
type TaskAnswer = { row: string | null; recipient: Who; contribution: Contribution | null };
type Receipt = { contribution: Contribution; output: Output | null; tokens: string | null; wall_secs: string | null };
type Change =
  | { kind: "create"; team: string; content: Content }
  | { kind: "update"; team: string; revision: string; content: Content }
  | { kind: "reassign"; team: string; revision: string; member: Who }
  | { kind: "archive" | "propose" | "link"; team: string; revision: string }
  | {
    kind: "revoke" | "cancel"; revision: string; team: string | null; step: string | null;
    issuer: Who | null; recipient: Who | null;
  }
  | { kind: "request"; team: string; revision: string; recipient: Who; work: string; spec: Spec }
  | {
    kind: "assign"; team: string; work: string; brief: string; criteria: string[]; dependencies: string[];
    recipients: { recipient: Who; revision: string; max_tokens: string; wall_secs: number; deadline: string }[];
    total_tokens: string; total_secs: string;
  }
  | {
    kind: "allow_requests"; id: string; team: string; issuer: Who; recipient: Who; purpose: string; mode: string;
    max_requests: number; max_tokens: string; expires_at: string | null; daily: boolean; ask_first: boolean;
  }
  | {
    kind: "withdraw_requests"; id: string; revision: string; team: string | null; issuer: Who | null;
    recipient: Who | null; purpose: string | null;
  }
  /** The preview of the server holds the terms. The results are in its order after the text. */
  | { kind: "create_grant"; team: string; recipient: Who; work: string; results: (Contribution | null)[] }
  | {
    kind: "accept_wish" | "decline_wish"; revision: string; team: string | null; purpose: string | null;
    issuer: Who | null; recipient: Who | null;
  };
type Shared = { digest: string; bytes: number | null };
/** Everything that a new grant or an accepted suggestion allows. */
type GrantPreview = {
  place: Step | null; team: string; issuer: Who; recipient: Who; kind: string; brief: string; shared: Shared[];
  max_tokens: string; wall_secs: string; expires_at: string; provider: string; model: string;
};
type Review = {
  status: "review"; review: string; device: boolean; change: Change;
  shared: Shared[]; invalidated: number; review_until: string;
  fingerprint: string; valid_ms: number;
  /** Present exactly for a new grant and an accepted suggestion. */
  grant: GrantPreview | null;
};
type Saved = {
  status: "saved"; what: string; replay: boolean; team: Team | null; contribution: Contribution | null;
  count: number | null; plan_revision: string | null; answers: TaskAnswer[] | null;
  permission: Permission | null;
  /** A new grant. Without a row it can only be requested from the list. */
  grant: (Grant & { row: string | null }) | null;
};
type Answer =
  | Page | Review | Saved
  | { status: "receipt"; valid_ms: number; receipt: Receipt }
  | { status: "comparison"; valid_ms: number; comparison: Compared }
  | { status: "results"; valid_ms: number; rows: Named<Contribution>[]; more: boolean }
  | { status: "conflict"; current_revision: string | null }
  | { status: "not_shared"; instance: string }
  | { status: "protected" | "changed" | "uncertain" | "unavailable" | "not_offered" | "no_comparison" | "unsupported" };

type TeamForm = {
  name: string; members: { person: string; role: string }[]; coordinator: string; goal: Goal;
  max_tokens: string; wall_secs: number; lifetime_secs: number | null;
};
type Wish =
  | { kind: "create"; id: string | null; form: TeamForm }
  | { kind: "update"; row: string; form: TeamForm }
  | { kind: "reassign"; row: string; member: string }
  | { kind: "archive" | "propose" | "link" | "revoke" | "cancel" | "approve" | "withdraw" | "accept" | "decline"; row: string }
  | {
    kind: "request"; row: string; brief: string; criteria: string[]; dependencies: string[]; artifacts: string[];
    max_tokens: string; wall_secs: number; lifetime_secs: number | null;
  }
  | {
    kind: "assign"; rows: { row: string; max_tokens: string; wall_secs: number }[]; brief: string;
    criteria: string[]; dependencies: string[]; artifacts: string[]; lifetime_secs: number | null;
  }
  | {
    kind: "allow"; row: string; member: string; purpose: string; mode: string; max_requests: number;
    max_tokens: string; lifetime_secs: number | null; ask_first: boolean;
  }
  | {
    kind: "grant"; row: string; member: string; work: string; brief: string; step: string | null; results: string[];
    max_tokens: string; wall_secs: number; lifetime_secs: number | null;
  };
type Section =
  | "teams" | "archived" | "grants" | "contributions" | "proposals" | "evidence" | "permissions" | "wishes";
/** Results of one team that the server listed for a new grant. */
type Offered = { row: string; rows: Named<Contribution>[]; more: boolean };

const MEMBERS = 8;
const LINES = 8;
const RECIPIENTS = 8;
const MAX_REQUESTS = 100;
const MAX_REQUEST_TOKENS = "1000000";
const MAX_WORK_SECS = 3_600;
const BRIEF_BYTES = 4_096;
/** The text of a grant is the first of its shared contents. */
const GRANT_RESULTS = LINES - 1;
const MAX_U32 = 4_294_967_295;
const HOUR = 3_600;
const DAY = 86_400;
const teamSpans = [DAY, 7 * DAY, 30 * DAY, 90 * DAY, 365 * DAY];
const requestSpans = [HOUR, 6 * HOUR, DAY, 7 * DAY, 30 * DAY];

const de = {
  title: "Teams",
  intro: "Teams aus deinen Assistenten, ihre Freigaben und Beiträge.",
  open: "Teams ansehen",
  again: "Erneut laden",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  unsupported: "Nicht unterstützt",
  stale: "Dieser Stand ist nicht mehr ganz aktuell. Der Server prüft vor jeder Änderung erneut.",
  unknown: "Unbekannt",
  own: "dieser Assistent",
  sections: {
    teams: "Teams", archived: "Auch archivierte", grants: "Freigaben", contributions: "Beiträge",
    proposals: "Vorgeschlagene Schritte", evidence: "Ergebnisse zum Plan", permissions: "Erlaubte Anfragen",
    wishes: "Vorschläge von Assistenten",
  } satisfies Record<Section, string> as Record<Section, string>,
  empty: {
    teams: "Keine Teams.", grants: "Keine Freigaben.", contributions: "Keine Beiträge.",
    proposals: "Keine vorgeschlagenen Schritte.", evidence: "Keine Ergebnisse zu Planschritten.",
    permissions: "Noch keine Erlaubnisse. Du kannst eine in einem Team geben.", wishes: "Keine Vorschläge.",
  },
  onlyTeam: "Nur Team",
  more: "Nächste Seite",
  limited: "Die Liste endet an ihrer Grenze. Ältere Einträge können fehlen.",
  readOnly: "Dieses Gerät darf nur ansehen. Um Änderungen zu erlauben, führe das auf dem Server aus und bestätige die Vorschau:",
  notShared: "Dieser Zugriff ist für dieses Gerät nicht freigegeben. Führe das auf dem Server aus, prüfe die Vorschau und wiederhole den Befehl mit dem angezeigten --confirm-Wert:",
  shareModes: "Mit „read“ statt „manage“ darf dieses Gerät nur ansehen.",
  notOffered: "Dieser Server bietet diesem Gerät keine Teams an. Er braucht eine aktuelle harw-Version und ein laufendes Gateway.",
  deviceId: "<Geräte-ID>",
  instanceId: "<Instanz>",
  id: "Team-ID",
  idHint: "Freigaben nennen das Team mit dieser ID. Ohne Eingabe wird eine ID erzeugt.",
  name: "Bezeichnung",
  revision: "Revision",
  archived: "archiviert",
  members: "Mitglieder",
  membersHint: "Die Mitgliedschaft gibt kein Recht.",
  coordinates: "koordiniert",
  coordinator: "Koordination",
  role: "Rolle",
  goal: "Ziel",
  goalText: "Text",
  goalPlan: "Plan",
  project: "Projekt",
  plan: "Plan-ID",
  planRevision: "Revision des Plans",
  step: "Schritt",
  tokens: "Höchstens Tokens",
  seconds: "Höchstens Arbeitszeit in Sekunden",
  bytes: "Höchstens Bytes",
  used: "Verbraucht",
  usedTokens: "Tokens",
  usedSeconds: "Sekunden",
  deadline: "Frist",
  keep: "Bisherige Frist behalten",
  untilGrant: "So lange wie die Freigabe",
  expires: "Gültig bis",
  revoked: "widerrufen",
  issuer: "Von",
  recipient: "An",
  work: "Art",
  state: "Stand",
  updated: "Letzte Änderung",
  fresh: "Passt zum aktuellen Plan",
  moved: "Der Plan hat sich seitdem geändert",
  unchecked: "Nicht mit dem Plan verglichen",
  proposalsHint: "Ein Vorschlag startet nichts. Nur über den koordinierenden Assistenten des Teams kannst du ihm zustimmen.",
  accepted: "Bereits zugestimmt",
  ungranted: "Keine Freigabe deckt diesen Schritt ab. Deshalb ist keine Zustimmung möglich.",
  evidenceHint: "Ein Ergebnis ist ungeprüft und schließt seinen Planschritt nie ab.",
  linked: "An den Plan angehängt",
  notLinked: "Nicht an den Plan angehängt",
  linkUnknown: "Der Plan war nicht lesbar",
  result: "Ergebnis",
  brief: "Aufgabe",
  briefHint: "Der Empfänger sieht diesen Text, die Kriterien und die geteilten Inhalte.",
  criteria: "Kriterien, eines je Zeile",
  dependencies: "Arbeit, die zuerst fertig sein muss, eine ID je Zeile",
  artifacts: "Geteilte Inhalte, eine Prüfsumme je Zeile",
  artifactsHint: "Nenne genau die Inhalte, die die Freigabe erlaubt. Der Server zeigt sie hier nicht und lehnt jede andere Liste ab.",
  shared: "Geteilte Inhalte",
  sharedHint: "Die Freigabe erlaubt genau diese Inhalte. Sie werden so gesendet und lassen sich nicht ändern.",
  assign: "Eine Aufgabe an mehrere Assistenten geben",
  assignHint: "Wähle mindestens zwei Assistenten. Jeder erhält dieselbe Aufgabe mit eigenen Grenzen.",
  taskBriefHint: "Jeder gewählte Assistent sieht diesen Text, die Kriterien und die geteilten Inhalte.",
  grantRevision: "Revision der Freigabe",
  total: "Zusammen höchstens",
  taskShares: "Jeder dieser Assistenten kann danach diese Inhalte lesen:",
  taskPartial: "Die Aufgabe wurde nicht für jeden Assistenten angenommen. Nichts wird von selbst wiederholt.",
  taskNone: "Es ist keine angenommene Arbeit verzeichnet.",
  compare: "Alle Antworten vergleichen",
  comparison: "Vergleich der Antworten",
  compareHint: "Jede Antwort ist eine ungeprüfte Aussage ihres Assistenten. Hier wird nicht entschieden, welche stimmt.",
  compareSingle: "Zu dieser Aufgabe gibt es noch keine andere Antwort.",
  compareLimited: "Es gibt mehr Antworten, als ein Vergleich zeigt.",
  compareOmitted: "Dieses Ergebnis ist zu lang für den Vergleich. Öffne es einzeln.",
  noComparison: "Dieser Beitrag hat keine Aufgabe, deren Antworten sich vergleichen lassen, oder es gibt ihn nicht mehr.",
  disagreement: "Widerspruch",
  unresolved: "ungeklärt",
  missing: "ohne Ergebnis",
  noCriteria: "Die Aufgabe nennt keine Kriterien.",
  critique: "Kritik eines Ergebnisses",
  critiqueHint: "Mit diesen ungenutzten Freigaben kann ein anderer Assistent eines der Ergebnisse prüfen.",
  critiqueCommand: "Mit keiner ungenutzten Freigabe kann ein anderer Assistent eines dieser Ergebnisse prüfen. Dieser Befehl auf dem Server entwirft eine und erlaubt noch nichts:",
  allow: "Anfragen an einen anderen Assistenten erlauben",
  withdraw: "Erlaubnis zurückziehen",
  permissionName: "Name der Erlaubnis",
  asks: "Fragt von selbst",
  asked: "Darf gefragt werden",
  purpose: "Zweck",
  mode: "Umfang",
  requests: "Höchstens Anfragen",
  requestsHint: "Ganze Zahl von 2 bis 100",
  requestsUsed: "Anfragen",
  ofAtMost: "von höchstens",
  tokensEach: "Höchstens Tokens je Anfrage",
  tokensEachHint: "Ganze Zahl von 1 bis 1000000",
  end: "Ende",
  untilWithdrawn: "Gilt, bis du sie zurückziehst",
  given: "erteilt",
  withdrawn: "zurückgezogen",
  ended: "abgelaufen",
  withdrawElsewhere: "Zum Zurückziehen wähle zuerst diesen Assistenten aus:",
  askShares: "Der andere Assistent und sein Modell erhalten die Frage und die Inhalte der verwendeten Freigabe. Die Antwort kommt in das Gespräch dieses Assistenten.",
  askDaily: (count: number) => `Höchstens ${count} Anfragen in 24 Stunden. Es ist keine weitere Freigabe nötig.`,
  askSharesDaily: "Der andere Assistent und sein Modell erhalten nur die Frage, außer es wird eine Freigabe mit Inhalten verwendet. Die Antwort kommt in das Gespräch dieses Assistenten.",
  dailyCount: "Die Anzahl gilt je 24 Stunden.",
  askHint: "Eine Erlaubnis wirkt nicht, solange ihr Team archiviert oder dessen Frist abgelaufen ist, oder nachdem einer der beiden Assistenten anders eingerichtet wurde.",
  askProtected: "Nicht erlaubt. Beide Assistenten müssen aktive Mitglieder eines laufenden Teams sein, und der gefragte braucht ein eigenes Modell. Für dieselben Assistenten und denselben Zweck kann nur eine Erlaubnis offen sein.",
  askReasons: {
    archived: "Keine neue Erlaubnis möglich, weil dieses Team archiviert ist.",
    late: "Keine neue Erlaubnis möglich, weil die Frist dieses Teams abgelaufen ist.",
    not_member: "Keine neue Erlaubnis möglich, weil dieser Assistent kein Mitglied dieses Teams ist.",
    alone: "Keine neue Erlaubnis möglich, weil dieses Team kein weiteres Mitglied hat.",
  } as Record<string, string>,
  modes: { standing: "Mehrere Anfragen", one_task: "Eine einzige Anfrage" } as Record<string, string>,
  askFirst: "Jedes Mal erst fragen",
  askFirstDaily: (count: number) =>
    `Jede Anfrage wird nur ein Vorschlag, höchstens ${count} in 24 Stunden. Nichts startet, bevor du einen annimmst.`,
  askFirstShares: "Nur ein angenommener Vorschlag geht an den anderen Assistenten und sein Modell. Die Antwort kommt in das Gespräch dieses Assistenten.",
  wishesHint: "Ein Vorschlag startet nichts, bevor du ihn annimmst.",
  wishStates: {
    open: "Wartet auf dich", accepted: "Angenommen", declined: "Abgelehnt", ended: "Abgelaufen oder zurückgezogen",
  } as Record<string, string>,
  unverifiedText: "Ungeprüfter Text von",
  askedAt: "Vorgeschlagen am",
  answerUntil: "Kann angenommen werden bis",
  wishWork: "Daraus ist ein Beitrag entstanden. Du findest ihn unter Beiträge.",
  answerElsewhere: "Zum Beantworten wähle zuerst diesen Assistenten aus:",
  accept: "Vorschlag prüfen",
  acceptTitle: "Vorschlag annehmen",
  decline: "Ablehnen",
  declineTitle: "Vorschlag ablehnen",
  wishDeclined: "Der Vorschlag ist abgelehnt. Es wurde nichts gestartet.",
  grant: "Freigabe für eine Arbeit erstellen",
  grantStartsNothing: "Eine neue Freigabe startet nichts. Sie gilt für eine einzige Verwendung.",
  grantCreated: "Die Freigabe ist erstellt. Wenn du willst, fordere die Arbeit jetzt damit an.",
  grantExists: "Diese Freigabe gibt es schon. Nichts wurde geändert.",
  grantMoved: "Der Stand hat sich geändert, es wurde keine Freigabe erstellt.",
  grantProtected: "Nicht geändert. Der Server erlaubt diese Arbeit nicht. Beide Assistenten müssen aktive Mitglieder eines laufenden Teams sein, und der Empfänger braucht ein eigenes Modell. Schritt, Ergebnisse, Grenzen und Ende müssen zum Team passen.",
  grantReconfirm: "Wenn dieses Gerät vor dieser Version freigegeben wurde, führe das auf dem Server noch einmal aus und bestätige es:",
  grantRetry: "Dieselbe Freigabe erneut prüfen",
  grantLook: "Sieh danach bei den Freigaben des Teams nach, ob es sie schon gibt.",
  grantText: "Beschreibe die Arbeit in höchstens 4.096 Bytes. Der Empfänger sieht genau diesen Text und die von dir gewählten Ergebnisse.",
  grantStep: "Planschritt",
  grantStepHint: "Name eines Schritts aus dem Plan des Teams. Für Arbeit ohne Schritt leer lassen.",
  grantLimits: "Höchstens 1000000 Tokens und 3600 Sekunden.",
  noStep: "Ohne Planschritt",
  untilTeam: "Bis zur Frist des Teams",
  results: "Fertige Ergebnisse dieses Teams mitgeben",
  resultsLoad: "Ergebnisse laden",
  resultsMore: "Mehr laden",
  resultsNone: "Bisher wurde kein passendes Ergebnis gefunden.",
  resultsMost: "Mehr als sieben Ergebnisse passen nicht in eine Freigabe.",
  resultsOwn: "Der Empfänger kann sein eigenes Ergebnis nicht prüfen. Lass es weg oder wähle einen anderen Assistenten oder Zweck.",
  grantShares: "Der Empfänger kann danach all das lesen:",
  textAbove: "Der Text oben",
  provider: "Anbieter des Empfängers",
  model: "Modell des Empfängers",
  notHere: "Auf diesem Server nicht verfügbar.",
  incomplete: "Es fehlen Angaben, oder sie passen noch nicht.",
  create: "Neues Team",
  edit: "Bearbeiten",
  reassign: "Koordination neu vergeben",
  archive: "Archivieren",
  propose: "Bereite Planschritte vorschlagen",
  link: "Ergebnisse an den Plan anhängen",
  request: "Beitrag anfordern",
  revoke: "Freigabe widerrufen",
  cancel: "Beitrag abbrechen",
  approve: "Zustimmen",
  receipt: "Ergebnis öffnen",
  remove: "Entfernen",
  add: "Mitglied hinzufügen",
  choose: "Assistent wählen",
  check: "Auf dem Server prüfen",
  back: "Zurück",
  unverified: "Ungeprüfte Ausgabe eines anderen Assistenten",
  noOutput: "Es gibt keinen Ergebnistext zum Anzeigen.",
  noEntries: "Keine Einträge",
  findings: "Erkenntnisse",
  limitations: "Einschränkungen",
  questions: "Offene Fragen",
  checks: "Prüfungen jenes Assistenten",
  review: "Vorschau",
  shares: "Der Empfänger kann danach diese Inhalte lesen:",
  sharesNothing: "Es werden keine Inhalte geteilt.",
  sizeUnknown: "Größe unbekannt",
  invalidated: "Offene Vorschläge, die ungültig werden:",
  reviewUntil: "Die Prüfung endet um",
  fingerprint: "Prüfsumme",
  confirm: "Bestätigen",
  expired: "Die Vorschau ist abgelaufen. Prüfe erneut.",
  saved: "Änderung gespeichert.",
  replay: "Das war bereits erledigt. Es hat sich nichts erneut geändert.",
  grantRevoked: "Die Freigabe ist widerrufen.",
  steps: "Offene Vorschläge für diese Planrevision:",
  attached: "Angehängte Ergebnisse:",
  conflict: "Nicht geändert. Der Eintrag hat jetzt Revision",
  gone: "Nicht geändert. Der Eintrag existiert nicht mehr.",
  protected: "Nicht geändert. Der Server erlaubt diese Änderung nicht. Prüfe Mitglieder, Fristen, Budget, die Freigabe und ihre genauen Inhalte.",
  changed: "Der Stand hat sich geändert. Es wurde nichts gespeichert. Lade die Teams erneut.",
  uncertain: "Die Änderung ist nicht bestätigt. Lade den aktuellen Stand, bevor du erneut entscheidest.",
  unavailable: "Die Teams sind gerade nicht erreichbar.",
  effect: {
    create: "", update: "Der neue Inhalt ersetzt den bisherigen.",
    reassign: "Die übrigen Angaben des Teams bleiben.",
    archive: "Ein archiviertes Team bleibt lesbar und ist nicht mehr änderbar.",
    propose: "Es entstehen nur Vorschläge, weder Freigaben noch Arbeit.",
    link: "Die Planrevision steigt, und die offenen Freigaben des Plans enden. Kein Schritt ändert seinen Status.",
    revoke: "Mit dieser Freigabe ist danach keine neue Arbeit mehr möglich.",
    cancel: "Ein Abbruch kann zu spät kommen. Die Antwort zeigt den erreichten Stand.",
    request: "Der Empfänger kann die Arbeit nach der Bestätigung beginnen.",
    assign: "Jeder dieser Assistenten kann die Arbeit nach der Bestätigung beginnen.",
    allow_requests: "Jede Anfrage verbraucht eine ungenutzte Freigabe für diese beiden Assistenten, dieses Team und diesen Zweck. Ohne eine solche ist keine Anfrage möglich.",
    withdraw_requests: "Danach ist keine neue Anfrage mehr möglich. Bereits angenommene Arbeit mit eigener Freigabe läuft weiter. Offene Vorschläge unter dieser Erlaubnis enden.",
    create_grant: "Eine neue Freigabe startet nichts. Sie gilt für eine einzige Verwendung.",
    accept_wish: "Danach startet genau diese Arbeit einmal.",
    decline_wish: "Nichts startet, und der Text wird entfernt.",
  } satisfies Record<Change["kind"], string> as Record<Change["kind"], string>,
  roles: { contributor: "Arbeitet mit", reviewer: "Prüft" } as Record<string, string>,
  kinds: {
    verify_artifact: "Datei vergleichen", analysis: "Analysieren", review: "Ergebnis prüfen",
  } as Record<string, string>,
  states: {
    blocked: "Blockiert", admitted: "Angenommen, nicht begonnen", running: "Läuft",
    outcome_unknown: "Ausgang unbekannt, wird nicht wiederholt", completed: "Abgeschlossen",
    failed: "Fehlgeschlagen", cancelled: "Abgebrochen", cancelled_before_start: "Vor dem Start abgebrochen",
  } as Record<string, string>,
  reasons: {
    dependency_open: "Andere Arbeit muss zuerst fertig werden", grant_missing: "Die Freigabe fehlt",
    grant_expired: "Die Freigabe ist abgelaufen", grant_revoked: "Die Freigabe wurde widerrufen",
    budget_exhausted: "Das Budget ist aufgebraucht", deadline_passed: "Die Frist ist abgelaufen",
    plan_changed: "Der Plan hat sich geändert", member_unavailable: "Ein Assistent ist nicht verfügbar",
    work_paused: "Neue Arbeit ist angehalten", awaiting_approval: "Wartet auf eine Zustimmung",
  } as Record<string, string>,
  outcomes: { met: "Erfüllt", not_met: "Nicht erfüllt", unresolved: "Unentschieden" } as Record<string, string>,
};

// An unknown word of a newer host is never shown as a known one.
function word(names: Record<string, string>, value: string): string {
  return Object.hasOwn(names, value) ? names[value]! : de.unsupported;
}

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function filled(value: unknown): string {
  check(typeof value === "string" && value !== "");
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, max: number): number {
  check(typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= max);
  return value;
}
// Revisions and token counts can exceed the exact range of a number.
function digits(value: unknown): string {
  const text = filled(value);
  check(/^(0|[1-9]\d{0,19})$/.test(text));
  return text;
}
// The sum of a task can be longer than one count.
function sum(value: unknown): string {
  const text = filled(value);
  check(/^(0|[1-9]\d{0,20})$/.test(text));
  return text;
}
function date(value: unknown): string {
  const text = filled(value);
  check(Number.isFinite(Date.parse(text)));
  return text;
}
function handle(value: unknown): string {
  const text = filled(value);
  check(/^[a-f0-9]{64}$/.test(text));
  return text;
}
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null || value === undefined ? null : read(value);
}
function list<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(item => read(item));
}

function readWho(value: unknown): Who {
  const who = fields(value);
  return { person: maybe(who.person, handle), name: filled(who.name), own: flag(who.own) };
}
function readGoal(value: unknown): Goal {
  const goal = fields(value);
  if (goal.kind === "text") return { kind: "text", text: filled(goal.text) };
  check(goal.kind === "plan");
  return { kind: "plan", project: filled(goal.project), plan: filled(goal.plan), revision: digits(goal.revision) };
}
function readContent(value: unknown): Content {
  const content = fields(value);
  return {
    name: filled(content.name), coordinator: readWho(content.coordinator), goal: readGoal(content.goal),
    members: list(content.members, MEMBERS, item => {
      const member = fields(item);
      return { who: readWho(member.who), role: filled(member.role) };
    }),
    max_tokens: digits(content.max_tokens), wall_secs: count(content.wall_secs, MAX_U32),
    deadline: date(content.deadline),
  };
}
function readTeam(value: unknown): Team {
  const row = fields(value);
  return {
    team: filled(row.team), revision: digits(row.revision), archived: flag(row.archived),
    content: readContent(row.content), used_tokens: maybe(row.used_tokens, digits),
    used_wall_secs: maybe(row.used_wall_secs, digits), editable: flag(row.editable), plannable: flag(row.plannable),
    ask: filled(row.ask),
  };
}
function readStep(row: Fields): Step {
  return {
    project: filled(row.project), plan: filled(row.plan),
    plan_revision: digits(row.plan_revision), step: filled(row.step),
  };
}
/** All four names of a plan step, or none of them. */
function readPlace(row: Fields): Step | null {
  const names = [row.project, row.plan, row.plan_revision, row.step];
  if (names.every(name => name === null)) return null;
  return readStep(row);
}
function readGrant(value: unknown): Grant {
  const row = fields(value);
  return {
    place: readPlace(row), team: filled(row.team), issuer: readWho(row.issuer), recipient: readWho(row.recipient),
    kind: filled(row.kind), max_bytes: maybe(row.max_bytes, digits), max_tokens: maybe(row.max_tokens, digits),
    wall_secs: maybe(row.wall_secs, digits), expires_at: date(row.expires_at), revoked: flag(row.revoked),
    revocable: flag(row.revocable), requestable: flag(row.requestable),
    artifacts: list(row.artifacts, LINES, handle),
  };
}
function readContribution(value: unknown): Contribution {
  const row = fields(value);
  return {
    team: maybe(row.team, filled), issuer: readWho(row.issuer), recipient: readWho(row.recipient),
    kind: filled(row.kind), step: maybe(row.step, filled), state: filled(row.state),
    blocked: maybe(row.blocked, filled), stale: maybe(row.stale, flag), updated_at: maybe(row.updated_at, date),
    cancellable: flag(row.cancellable),
  };
}
function readSpec(value: unknown): Spec {
  const spec = fields(value);
  return {
    brief: filled(spec.brief), criteria: list(spec.criteria, LINES, filled),
    dependencies: list(spec.dependencies, LINES, filled), artifacts: list(spec.artifacts, LINES, handle),
    max_tokens: digits(spec.max_tokens), wall_secs: count(spec.wall_secs, MAX_U32), deadline: date(spec.deadline),
  };
}
function readProposal(value: unknown): Proposal {
  const row = fields(value);
  return {
    ...readStep(row), team: filled(row.team), recipient: readWho(row.recipient), kind: filled(row.kind),
    spec: readSpec(row.spec), granted: flag(row.granted), used: flag(row.used),
    blocked: maybe(row.blocked, filled), stale: maybe(row.stale, flag), approvable: flag(row.approvable),
  };
}
function readEvidence(value: unknown): Evidence {
  const row = fields(value);
  return {
    ...readStep(row), team: maybe(row.team, filled), work: filled(row.work), result: handle(row.result),
    linked: maybe(row.linked, flag), stale: maybe(row.stale, flag),
  };
}
function readPermission(value: unknown): Permission {
  const row = fields(value);
  return {
    id: filled(row.id), revision: digits(row.revision), team: filled(row.team), issuer: readWho(row.issuer),
    recipient: readWho(row.recipient), kind: filled(row.kind), mode: filled(row.mode),
    max_requests: count(row.max_requests, MAX_REQUESTS), max_tokens: digits(row.max_tokens),
    used: maybe(row.used, item => count(item, MAX_U32)), expires_at: maybe(row.expires_at, date),
    revoked: flag(row.revoked), expired: flag(row.expired), withdrawable: flag(row.withdrawable),
    daily: flag(row.daily), ask_first: flag(row.ask_first),
  };
}
function readSuggestion(value: unknown): Suggestion {
  const row = fields(value);
  return {
    permission: filled(row.permission), revision: digits(row.revision), team: filled(row.team),
    issuer: readWho(row.issuer), recipient: readWho(row.recipient), kind: filled(row.kind),
    brief: maybe(row.brief, filled), max_tokens: digits(row.max_tokens), wall_secs: digits(row.wall_secs),
    asked_at: date(row.asked_at), expires_at: date(row.expires_at), state: filled(row.state),
    contribution: flag(row.contribution), can_answer: flag(row.can_answer),
  };
}
function readShared(value: unknown): Shared {
  const shared = fields(value);
  return { digest: handle(shared.digest), bytes: maybe(shared.bytes, bytes => count(bytes, MAX_U32)) };
}
function readGrantPreview(value: unknown): GrantPreview {
  const grant = fields(value);
  return {
    place: readPlace(grant), team: filled(grant.team), issuer: readWho(grant.issuer),
    recipient: readWho(grant.recipient), kind: filled(grant.kind), brief: filled(grant.brief),
    shared: list(grant.shared, LINES, readShared), max_tokens: digits(grant.max_tokens),
    wall_secs: digits(grant.wall_secs), expires_at: date(grant.expires_at), provider: filled(grant.provider),
    model: filled(grant.model),
  };
}
/** The whole preview is there exactly for the changes that allow work. */
function wholeGrant(change: Change, grant: GrantPreview | null): boolean {
  if (change.kind === "create_grant") return grant?.shared.length === change.results.length + 1;
  if (change.kind === "accept_wish") return grant?.shared.length === 1;
  return grant === null;
}
function readNamed<T>(read: (item: unknown) => T): (item: unknown) => Named<T> {
  return item => ({ ...read(item), row: handle(fields(item).row) });
}
function readRows(section: unknown, value: unknown): Rows {
  const named = <T,>(read: (item: unknown) => T) => list(value, 8, readNamed(read));
  switch (section) {
    case "teams": return { section, rows: named(readTeam) };
    case "grants": return { section, rows: named(readGrant) };
    case "contributions": return { section, rows: named(readContribution) };
    case "proposals": return { section, rows: named(readProposal) };
    case "evidence": return { section, rows: named(readEvidence) };
    case "permissions": return { section, rows: named(readPermission) };
    case "wishes": return { section, rows: named(readSuggestion) };
    default: throw Error();
  }
}
function readOutput(value: unknown): Output {
  const output = fields(value);
  return {
    findings: list(output.findings, 16, filled), limitations: list(output.limitations, LINES, filled),
    open_questions: list(output.open_questions, LINES, filled),
    checks: list(output.checks, LINES, entry => {
      const row = fields(entry);
      return { criterion: filled(row.criterion), outcome: filled(row.outcome), note: maybe(row.note, filled) };
    }),
  };
}
function readReceipt(value: unknown): Receipt {
  const receipt = fields(value);
  return {
    contribution: readContribution(receipt.contribution), output: maybe(receipt.output, readOutput),
    tokens: maybe(receipt.tokens, digits), wall_secs: maybe(receipt.wall_secs, digits),
  };
}
function readComparison(value: unknown): Compared {
  const compared = fields(value);
  const rows = list(compared.rows, RECIPIENTS, readNamed(item => {
    const row = fields(item);
    return {
      contribution: readContribution(row.contribution), output: maybe(row.output, readOutput),
      omitted: flag(row.omitted), critique: maybe(row.critique, handle),
      tokens: maybe(row.tokens, digits), wall_secs: maybe(row.wall_secs, digits),
    };
  }));
  check(rows.length > 0);
  return {
    team: maybe(compared.team, filled), issuer: readWho(compared.issuer), kind: filled(compared.kind),
    brief: filled(compared.brief), limited: flag(compared.limited), rows,
    criteria: list(compared.criteria, LINES, item => {
      const row = fields(item);
      const outcomes = list(row.outcomes, RECIPIENTS, outcome => maybe(outcome, filled));
      check(outcomes.length === rows.length);
      return {
        criterion: filled(row.criterion), disagreement: flag(row.disagreement), unresolved: flag(row.unresolved),
        outcomes,
      };
    }),
    critiques: list(compared.critiques, 8, readNamed(readGrant)),
  };
}
function readAnswer(value: unknown): TaskAnswer {
  const answer = fields(value);
  return {
    row: maybe(answer.row, handle), recipient: readWho(answer.recipient),
    contribution: maybe(answer.contribution, readContribution),
  };
}
function readChange(value: unknown): Change {
  const change = fields(value);
  const { kind } = change;
  switch (kind) {
    case "create": return { kind, team: filled(change.team), content: readContent(change.content) };
    case "update":
      return {
        kind, team: filled(change.team), revision: digits(change.revision), content: readContent(change.content),
      };
    case "reassign":
      return { kind, team: filled(change.team), revision: digits(change.revision), member: readWho(change.member) };
    case "archive":
    case "propose":
    case "link": return { kind, team: filled(change.team), revision: digits(change.revision) };
    case "revoke":
    case "cancel":
      return {
        kind, revision: digits(change.revision), team: maybe(change.team, filled), step: maybe(change.step, filled),
        issuer: maybe(change.issuer, readWho), recipient: maybe(change.recipient, readWho),
      };
    case "request":
      return {
        kind, team: filled(change.team), revision: digits(change.revision), recipient: readWho(change.recipient),
        work: filled(change.work), spec: readSpec(change.spec),
      };
    case "assign":
      return {
        kind, team: filled(change.team), work: filled(change.work), brief: filled(change.brief),
        criteria: list(change.criteria, LINES, filled), dependencies: list(change.dependencies, LINES, filled),
        recipients: list(change.recipients, RECIPIENTS, item => {
          const to = fields(item);
          return {
            recipient: readWho(to.recipient), revision: digits(to.revision), max_tokens: digits(to.max_tokens),
            wall_secs: count(to.wall_secs, MAX_U32), deadline: date(to.deadline),
          };
        }),
        total_tokens: sum(change.total_tokens), total_secs: sum(change.total_secs),
      };
    case "allow_requests":
      return {
        kind, id: filled(change.id), team: filled(change.team), issuer: readWho(change.issuer),
        recipient: readWho(change.recipient), purpose: filled(change.purpose), mode: filled(change.mode),
        max_requests: count(change.max_requests, MAX_REQUESTS), max_tokens: digits(change.max_tokens),
        expires_at: maybe(change.expires_at, date), daily: flag(change.daily), ask_first: flag(change.ask_first),
      };
    case "withdraw_requests":
      return {
        kind, id: filled(change.id), revision: digits(change.revision), team: maybe(change.team, filled),
        issuer: maybe(change.issuer, readWho), recipient: maybe(change.recipient, readWho),
        purpose: maybe(change.purpose, filled),
      };
    case "create_grant":
      return {
        kind, team: filled(change.team), recipient: readWho(change.recipient), work: filled(change.work),
        results: list(change.results, GRANT_RESULTS, item => maybe(item, readContribution)),
      };
    case "accept_wish":
    case "decline_wish":
      return {
        kind, revision: digits(change.revision), team: maybe(change.team, filled),
        purpose: maybe(change.purpose, filled), issuer: maybe(change.issuer, readWho),
        recipient: maybe(change.recipient, readWho),
      };
    default: throw Error();
  }
}
// The bridge decides. A disagreement means that the answer is unreadable.
function needsDevice(kind: Change["kind"]): boolean {
  return kind !== "archive" && kind !== "revoke" && kind !== "cancel" && kind !== "withdraw_requests"
    && kind !== "decline_wish";
}

/** `undefined` means unreadable. This never throws. */
export function readTeams(value: unknown): Answer | undefined {
  try {
    const answer = fields(value);
    const { status } = answer;
    switch (status) {
      case "page":
        return {
          ...readRows(answer.section, answer.rows), status, archived: flag(answer.archived),
          team: maybe(answer.team, filled), writable: flag(answer.writable), valid_ms: count(answer.valid_ms, 90_000),
          more: flag(answer.more), limited: flag(answer.limited),
          people: list(answer.people, 256, item => {
            const person = fields(item);
            return { person: handle(person.person), name: filled(person.name), own: flag(person.own) };
          }),
          ask_first_supported: maybe(answer.ask_first_supported, flag),
        };
      case "receipt": return { status, valid_ms: count(answer.valid_ms, 90_000), receipt: readReceipt(answer.receipt) };
      case "comparison":
        return { status, valid_ms: count(answer.valid_ms, 90_000), comparison: readComparison(answer.comparison) };
      case "results":
        return {
          status, valid_ms: count(answer.valid_ms, 90_000), rows: list(answer.rows, 8, readNamed(readContribution)),
          more: flag(answer.more),
        };
      case "review": {
        const change = readChange(answer.change);
        const device = flag(answer.device);
        check(device === needsDevice(change.kind));
        const grant = maybe(answer.grant, readGrantPreview);
        check(wholeGrant(change, grant));
        return {
          status, change, device, grant, review: handle(answer.review), fingerprint: handle(answer.fingerprint),
          shared: list(answer.shared, LINES, readShared),
          invalidated: count(answer.invalidated, 65_535), review_until: date(answer.review_until),
          valid_ms: count(answer.valid_ms, 90_000),
        };
      }
      case "saved":
        return {
          status, what: filled(answer.what), replay: flag(answer.replay), team: maybe(answer.team, readTeam),
          contribution: maybe(answer.contribution, readContribution),
          count: maybe(answer.count, item => count(item, 65_535)),
          plan_revision: maybe(answer.plan_revision, digits),
          answers: maybe(answer.answers, rows => list(rows, RECIPIENTS, readAnswer)),
          permission: maybe(answer.permission, readPermission),
          grant: maybe(answer.grant, item => ({ ...readGrant(item), row: maybe(fields(item).row, handle) })),
        };
      case "conflict": return { status, current_revision: maybe(answer.current_revision, digits) };
      case "not_shared": return { status, instance: filled(answer.instance) };
      case "protected":
      case "changed":
      case "uncertain":
      case "unavailable":
      case "not_offered":
      case "no_comparison":
      case "unsupported": return { status };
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

function useTeams(data: unknown): { answer: Answer | undefined; fresh: boolean } {
  const answer = useMemo(() => readTeams(data), [data]);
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

/** One entry per line. Null for too many or repeated entries. */
function lines(text: string): string[] | null {
  const rows = text.split("\n").map(row => row.trim()).filter(row => row !== "");
  return rows.length <= LINES && new Set(rows).size === rows.length ? rows : null;
}
function whole(text: string): boolean {
  return /^[1-9]\d{0,19}$/.test(text);
}
function seconds(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= MAX_U32;
}
function within(value: string, limit: string | null): boolean {
  return limit === null || BigInt(value) <= BigInt(limit);
}
/** The server counts bytes, and an umlaut needs two of them. */
function briefFits(text: string): boolean {
  return text !== "" && new TextEncoder().encode(text).length <= BRIEF_BYTES;
}
function modeName(mode: string, askFirst: boolean): string {
  return askFirst ? de.askFirst : word(de.modes, mode);
}
function span(secs: number): string {
  return secs % DAY === 0 ? `${secs / DAY} ${secs === DAY ? "Tag" : "Tage"}` : `${secs / HOUR} Std.`;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de", { dateStyle: "medium", timeStyle: "medium" })}</time>;
}
function Name({ who }: { who: Who | Person }) {
  return <><bdi>{who.name}</bdi>{who.own && ` (${de.own})`}</>;
}
function Fact({ label, children }: { label: string; children: ReactNode }) {
  return <div><dt>{label}</dt><dd>{children}</dd></div>;
}
function Amount({ value }: { value: string | null }) {
  return <>{value ?? de.unknown}</>;
}
function Lines({ rows }: { rows: string[] }) {
  if (!rows.length) return <p>{de.noEntries}</p>;
  return <ul>{rows.map((row, index) => <li key={index} style={{ whiteSpace: "pre-wrap" }}><bdi>{row}</bdi></li>)}</ul>;
}
function drift(stale: boolean | null): string {
  return stale === null ? de.unchecked : stale ? de.moved : de.fresh;
}

function ContentFacts({ content }: { content: Content }) {
  const { goal } = content;
  return <>
    <Fact label={de.members}><ul>{content.members.map((member, index) => <li key={index}>
      <Name who={member.who} /> · {word(de.roles, member.role)}
      {member.who.name === content.coordinator.name && member.who.person === content.coordinator.person
        && ` · ${de.coordinates}`}
    </li>)}</ul></Fact>
    {goal.kind === "text"
      ? <Fact label={de.goal}><span style={{ whiteSpace: "pre-wrap" }}><bdi>{goal.text}</bdi></span></Fact>
      : <Fact label={de.goal}>
        {de.goalPlan} <bdi>{goal.plan}</bdi> · {de.project} <bdi>{goal.project}</bdi> · {de.revision} {goal.revision}
      </Fact>}
    <Fact label={de.tokens}>{content.max_tokens}</Fact>
    <Fact label={de.seconds}>{content.wall_secs}</Fact>
    <Fact label={de.deadline}><Time value={content.deadline} /></Fact>
  </>;
}
function TeamFacts({ row }: { row: Team }) {
  return <>
    <h4><bdi>{row.content.name}</bdi>{row.archived && ` · ${de.archived}`}</h4>
    <dl className="assistant-facts">
      <Fact label={de.id}><bdi>{row.team}</bdi></Fact>
      <Fact label={de.revision}>{row.revision}</Fact>
      <ContentFacts content={row.content} />
      <Fact label={de.used}>
        {de.usedTokens}: <Amount value={row.used_tokens} /> · {de.usedSeconds}: <Amount value={row.used_wall_secs} />
      </Fact>
    </dl>
  </>;
}
function StepFacts({ row }: { row: Step }) {
  return <>
    <Fact label={de.step}><bdi>{row.step}</bdi></Fact>
    <Fact label={de.plan}><bdi>{row.plan}</bdi> · {de.revision} {row.plan_revision}</Fact>
    <Fact label={de.project}><bdi>{row.project}</bdi></Fact>
  </>;
}
function SpecFacts({ spec }: { spec: Spec }) {
  return <>
    <Fact label={de.brief}><span style={{ whiteSpace: "pre-wrap" }}><bdi>{spec.brief}</bdi></span></Fact>
    {spec.criteria.length > 0 && <Fact label={de.criteria}><Lines rows={spec.criteria} /></Fact>}
    {spec.dependencies.length > 0 && <Fact label={de.dependencies}><Lines rows={spec.dependencies} /></Fact>}
    <Fact label={de.tokens}>{spec.max_tokens}</Fact>
    <Fact label={de.seconds}>{spec.wall_secs}</Fact>
    <Fact label={de.deadline}><Time value={spec.deadline} /></Fact>
  </>;
}
function ContributionFacts({ row }: { row: Contribution }) {
  return <dl className="assistant-facts">
    <Fact label={de.issuer}><Name who={row.issuer} /></Fact>
    <Fact label={de.recipient}><Name who={row.recipient} /></Fact>
    <Fact label={de.work}>{word(de.kinds, row.kind)}</Fact>
    <Fact label={de.state}>
      {word(de.states, row.state)}{row.blocked !== null && `: ${word(de.reasons, row.blocked)}`}
    </Fact>
    {row.team !== null && <Fact label={de.id}><bdi>{row.team}</bdi></Fact>}
    {row.step !== null && <Fact label={de.step}><bdi>{row.step}</bdi></Fact>}
    <Fact label={de.goalPlan}>{drift(row.stale)}</Fact>
    <Fact label={de.updated}>{row.updated_at === null ? de.unknown : <Time value={row.updated_at} />}</Fact>
  </dl>;
}
function OutputFacts({ output }: { output: Output }) {
  return <section>
    <h4>{de.unverified}</h4>
    <h5>{de.findings}</h5><Lines rows={output.findings} />
    <h5>{de.limitations}</h5><Lines rows={output.limitations} />
    <h5>{de.questions}</h5><Lines rows={output.open_questions} />
    <h5>{de.checks}</h5>
    {output.checks.length === 0 ? <p>{de.noEntries}</p> : <ul>{output.checks.map(row => <li key={row.criterion}>
      <bdi>{row.criterion}</bdi>: {word(de.outcomes, row.outcome)}
      {row.note !== null && <> · <bdi>{row.note}</bdi></>}
    </li>)}</ul>}
  </section>;
}
function Used({ tokens, secs }: { tokens: string | null; secs: string | null }) {
  return <p>{de.used}: {de.usedTokens} <Amount value={tokens} /> · {de.usedSeconds} <Amount value={secs} /></p>;
}
function ReceiptFacts({ receipt }: { receipt: Receipt }) {
  const { output } = receipt;
  return <>
    <ContributionFacts row={receipt.contribution} />
    <Used tokens={receipt.tokens} secs={receipt.wall_secs} />
    {output === null ? <p>{de.noOutput}</p> : <OutputFacts output={output} />}
  </>;
}

/**
 * Every answer to one task. Differences stay open, and the order of the
 * assistants says nothing about them.
 */
function ComparisonFacts({ compared, disabled, onOpen, onRequest }: {
  compared: Compared; disabled: boolean; onOpen: (row: string) => void; onRequest: (row: Named<Grant>) => void;
}) {
  const { rows } = compared;
  const open = compared.critiques.filter(row => row.requestable);
  const results = rows.flatMap(row => row.critique === null ? [] : [row.critique]);
  return <>
    <h4>{de.comparison}</h4>
    <p>{de.compareHint}</p>
    {rows.length === 1 && <p>{de.compareSingle}</p>}
    {compared.limited && <p>{de.compareLimited}</p>}
    <dl className="assistant-facts">
      {compared.team !== null && <Fact label={de.id}><bdi>{compared.team}</bdi></Fact>}
      <Fact label={de.issuer}><Name who={compared.issuer} /></Fact>
      <Fact label={de.work}>{word(de.kinds, compared.kind)}</Fact>
      <Fact label={de.brief}><span style={{ whiteSpace: "pre-wrap" }}><bdi>{compared.brief}</bdi></span></Fact>
    </dl>
    {compared.criteria.length === 0 && <p>{de.noCriteria}</p>}
    {compared.criteria.map(item => <section key={item.criterion}>
      <h5><bdi>{item.criterion}</bdi>
        {item.disagreement && ` · ${de.disagreement}`}{item.unresolved && ` · ${de.unresolved}`}</h5>
      <ul>{rows.map((row, index) => {
        const outcome = item.outcomes[index] ?? null;
        return <li key={row.row}>
          <Name who={row.contribution.recipient} />: {outcome === null ? de.missing : word(de.outcomes, outcome)}
        </li>;
      })}</ul>
    </section>)}
    {rows.map(row => <article key={row.row}>
      <ContributionFacts row={row.contribution} />
      <Used tokens={row.tokens} secs={row.wall_secs} />
      {row.output !== null ? <OutputFacts output={row.output} />
        : <p>{row.omitted ? de.compareOmitted : de.noOutput}</p>}
      <button disabled={disabled} onClick={() => onOpen(row.row)}>{de.receipt}</button>
    </article>)}
    {open.length > 0 ? <section>
      <h4>{de.critique}</h4>
      <p>{de.critiqueHint}</p>
      {open.map(row => <article key={row.row}>
        <GrantFacts row={row} />
        <button disabled={disabled} onClick={() => onRequest(row)}>{de.request}</button>
      </article>)}
    </section> : results.length > 0 && <section>
      <h4>{de.critique}</h4>
      <p>{de.critiqueCommand}</p>
      <ul>{results.map(id => <li key={id}><code>
        harw uia team --device {de.deviceId} compare critique --contribution {id} --recipient {de.instanceId} --max-tokens
        {" "}N --wall-secs N --expires-at {"<Zeit>"} --result {"<Datei>"} --grant {"<Datei>"}
      </code></li>)}</ul>
    </section>}
  </>;
}

function Command({ instance }: { instance: string }) {
  const target = /^[A-Za-z0-9_-]{1,96}$/.test(instance) ? instance : de.instanceId;
  return <code>harw uia team --device {de.deviceId} share --instance {target} --access manage</code>;
}

function Lifetime({ value, spans, none, label = de.deadline, onChange }: {
  value: number | null; spans: number[]; none?: string; label?: string; onChange: (value: number | null) => void;
}) {
  return <label>{label}
    <select value={value ?? "none"} onChange={event => {
      const next = event.currentTarget.value;
      onChange(next === "none" ? null : Number(next));
    }}>
      {none !== undefined && <option value="none">{none}</option>}
      {spans.map(secs => <option key={secs} value={secs}>{span(secs)}</option>)}
    </select>
  </label>;
}
function Budget({ tokens, secs, onTokens, onSeconds }: {
  tokens: string; secs: number; onTokens: (value: string) => void; onSeconds: (value: number) => void;
}) {
  return <>
    <label>{de.tokens}
      <input inputMode="numeric" autoComplete="off" maxLength={20} value={tokens}
        onChange={event => onTokens(event.currentTarget.value)} />
    </label>
    <label>{de.seconds}
      <input type="number" inputMode="numeric" min={1} max={MAX_U32} value={Number.isNaN(secs) ? "" : secs}
        onChange={event => onSeconds(event.currentTarget.valueAsNumber)} />
    </label>
  </>;
}

type PlanGoal = Extract<Goal, { kind: "plan" }>;
const emptyPlan: PlanGoal = { kind: "plan", project: "", plan: "", revision: "" };

function TeamEditor({ page, row, disabled, onCheck }: {
  page: Page; row?: Named<Team>; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const stored = row?.content;
  const before = stored?.goal;
  const own = page.people.find(person => person.own)?.person ?? "";
  const [id, setId] = useState("");
  const [name, setName] = useState(stored?.name ?? "");
  const [members, setMembers] = useState<{ person: string; role: string }[]>(stored
    ? stored.members.map(member => ({ person: member.who.person ?? "", role: member.role }))
    : own ? [{ person: own, role: "contributor" }] : []);
  const [coordinator, setCoordinator] = useState(stored?.coordinator.person ?? own);
  const [text, setText] = useState(before?.kind === "text" ? before.text : "");
  const [plan, setPlan] = useState<PlanGoal>(before?.kind === "plan" ? before : emptyPlan);
  const [planned, setPlanned] = useState(before?.kind === "plan");
  const [tokens, setTokens] = useState(stored?.max_tokens ?? "");
  const [secs, setSecs] = useState(stored?.wall_secs ?? NaN);
  const [lifetime, setLifetime] = useState<number | null>(stored ? null : 30 * DAY);
  const label = (person: string) => page.people.find(item => item.person === person);
  const others = page.people.filter(person => !members.some(member => member.person === person.person));
  const goal: Goal = planned ? plan : { kind: "text", text: text.trim() };
  const ready = name.trim() !== "" && members.length > 0 && members.every(member => member.person !== "")
    && members.some(member => member.person === coordinator)
    && (goal.kind === "text" ? goal.text !== ""
      : goal.project !== "" && goal.plan !== "" && /^(0|[1-9]\d{0,19})$/.test(goal.revision))
    && whole(tokens) && seconds(secs) && (id === "" || /^[A-Za-z0-9._-]{1,96}$/.test(id));
  return <>
    <fieldset disabled={disabled}>
      {!row && <>
        <label>{de.id}<input autoComplete="off" maxLength={96} value={id}
          onChange={event => setId(event.currentTarget.value)} /></label>
        <small>{de.idHint}</small>
      </>}
      <label>{de.name}<input autoComplete="off" maxLength={80} value={name}
        onChange={event => setName(event.currentTarget.value)} /></label>
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{de.members}</legend>
      <p>{de.membersHint}</p>
      {members.map(member => {
        const person = label(member.person);
        // Moving the coordination of a stored team is a separate change.
        const fixed = members.length === 1 || (row !== undefined && member.person === coordinator);
        return <div key={member.person} className="assistant-bar">
          <span>{person ? <Name who={person} /> : de.unknown}{member.person === coordinator && ` · ${de.coordinates}`}</span>
          <select aria-label={de.role} value={member.role} onChange={event => {
            const role = event.currentTarget.value;
            setMembers(members.map(item => item === member ? { ...item, role } : item));
          }}>
            {Object.keys(de.roles).map(role => <option key={role} value={role}>{word(de.roles, role)}</option>)}
          </select>
          <button type="button" disabled={disabled || fixed} onClick={() => {
            const left = members.filter(item => item !== member);
            setMembers(left);
            if (member.person === coordinator) setCoordinator(left[0]?.person ?? "");
          }}>{de.remove}</button>
        </div>;
      })}
      {members.length < MEMBERS && others.length > 0 && <label>{de.add}
        <select value="" onChange={event => {
          const person = event.currentTarget.value;
          if (person) setMembers([...members, { person, role: "contributor" }]);
        }}>
          <option value="">{de.choose}</option>
          {others.map(person => <option key={person.person} value={person.person}>{person.name}</option>)}
        </select>
      </label>}
      {!row && members.length > 1 && <label>{de.coordinator}
        <select value={coordinator} onChange={event => setCoordinator(event.currentTarget.value)}>
          {members.map(member => <option key={member.person} value={member.person}>
            {label(member.person)?.name ?? de.unknown}
          </option>)}
        </select>
      </label>}
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{de.goal}</legend>
      <label><input type="radio" checked={!planned} onChange={() => setPlanned(false)} />{de.goalText}</label>
      <label><input type="radio" checked={planned} onChange={() => setPlanned(true)} />{de.goalPlan}</label>
      {!planned ? <label>{de.goal}<textarea rows={3} maxLength={1_024} value={text}
        onChange={event => setText(event.currentTarget.value)} /></label> : <>
        <label>{de.project}<input autoComplete="off" maxLength={96} value={plan.project}
          onChange={event => setPlan({ ...plan, project: event.currentTarget.value.trim() })} /></label>
        <label>{de.plan}<input autoComplete="off" maxLength={192} value={plan.plan}
          onChange={event => setPlan({ ...plan, plan: event.currentTarget.value.trim() })} /></label>
        <label>{de.planRevision}<input inputMode="numeric" autoComplete="off" maxLength={20} value={plan.revision}
          onChange={event => setPlan({ ...plan, revision: event.currentTarget.value.trim() })} /></label>
      </>}
    </fieldset>
    <fieldset disabled={disabled}>
      <Budget tokens={tokens} secs={secs} onTokens={setTokens} onSeconds={setSecs} />
      <Lifetime value={lifetime} spans={teamSpans} none={row && de.keep} onChange={setLifetime} />
    </fieldset>
    {!ready && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => {
      const form = {
        name: name.trim(), members, coordinator, goal, max_tokens: tokens, wall_secs: secs, lifetime_secs: lifetime,
      };
      onCheck(row ? { kind: "update", row: row.row, form } : { kind: "create", id: id || null, form });
    }}>{de.check}</button>
  </>;
}

function CoordinatorEditor({ row, disabled, onCheck }: {
  row: Named<Team>; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const { members, coordinator } = row.content;
  const others = members.filter(member => member.who.person !== coordinator.person && member.who.person !== null);
  return <>
    <p>{de.coordinator}: <Name who={coordinator} /></p>
    <ul>{others.map(member => <li key={member.who.person}>
      <button disabled={disabled}
        onClick={() => onCheck({ kind: "reassign", row: row.row, member: member.who.person! })}>
        <Name who={member.who} />
      </button>
    </li>)}</ul>
  </>;
}

function Listed({ digests }: { digests: string[] }) {
  return <>
    <p>{de.shared}</p>
    <ul>{digests.map(digest => <li key={digest}><code>{digest}</code></li>)}</ul>
    <small>{de.sharedHint}</small>
  </>;
}

/** Grants that allow the same task: one team, one kind and the same content. */
function sameTask(a: Grant, b: Grant): boolean {
  return a.team === b.team && a.kind === b.kind && a.artifacts.length === b.artifacts.length
    && a.artifacts.every(digest => b.artifacts.includes(digest));
}
function sameWho(a: Who, b: Who): boolean {
  return a.person === b.person && a.name === b.name;
}
/** Every group of open grants that at least two assistants could share a task with. */
function tasks(rows: Named<Grant>[]): Named<Grant>[][] {
  const groups: Named<Grant>[][] = [];
  for (const row of rows) {
    if (!row.requestable || row.artifacts.length === 0) continue;
    const group = groups.find(([first]) => first !== undefined && sameTask(first, row));
    if (group) group.push(row);
    else groups.push([row]);
  }
  return groups.filter(([first, ...others]) =>
    first !== undefined && others.some(row => !sameWho(row.recipient, first.recipient)));
}

function TaskEditor({ grants, disabled, onCheck }: {
  grants: Named<Grant>[]; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const [brief, setBrief] = useState("");
  const [criteria, setCriteria] = useState("");
  const [dependencies, setDependencies] = useState("");
  const [lifetime, setLifetime] = useState<number | null>(DAY);
  const [parts, setParts] = useState(() => grants.map(row => ({
    row, chosen: false, tokens: row.max_tokens ?? "", secs: row.wall_secs === null ? NaN : Number(row.wall_secs),
  })));
  const [goals, works] = [lines(criteria), lines(dependencies)];
  const chosen = parts.filter(part => part.chosen);
  const ready = brief.trim() !== "" && goals !== null && works !== null
    && chosen.length >= 2 && chosen.length <= RECIPIENTS
    && chosen.every(part => whole(part.tokens) && within(part.tokens, part.row.max_tokens)
      && seconds(part.secs) && within(String(part.secs), part.row.wall_secs));
  const change = (at: number, next: { tokens?: string; secs?: number }) =>
    setParts(parts.map((part, index) => index === at ? { ...part, ...next } : part));
  // One assistant has only one part, so another grant for it is given up.
  const turn = (at: number, on: boolean) => {
    const recipient = parts[at]?.row.recipient;
    setParts(parts.map((part, index) => index === at ? { ...part, chosen: on }
      : recipient && sameWho(part.row.recipient, recipient) ? { ...part, chosen: false } : part));
  };
  return <>
    <fieldset disabled={disabled}>
      <label>{de.brief}<textarea rows={5} maxLength={4_096} value={brief}
        onChange={event => setBrief(event.currentTarget.value)} /></label>
      <small>{de.taskBriefHint}</small>
      <label>{de.criteria}<textarea rows={3} value={criteria}
        onChange={event => setCriteria(event.currentTarget.value)} /></label>
      <label>{de.dependencies}<textarea rows={2} spellCheck={false} value={dependencies}
        onChange={event => setDependencies(event.currentTarget.value)} /></label>
      {grants[0] && <Listed digests={grants[0].artifacts} />}
      <Lifetime value={lifetime} spans={requestSpans} none={de.untilGrant} onChange={setLifetime} />
    </fieldset>
    <p>{de.assignHint}</p>
    {parts.map((part, at) => <fieldset key={part.row.row} disabled={disabled}>
      <label><input type="checkbox" checked={part.chosen}
        onChange={event => turn(at, event.currentTarget.checked)} /><Name who={part.row.recipient} /></label>
      <GrantFacts row={part.row} />
      {part.chosen && <Budget tokens={part.tokens} secs={part.secs}
        onTokens={tokens => change(at, { tokens })} onSeconds={secs => change(at, { secs })} />}
    </fieldset>)}
    {ready && <p>{de.total}: {de.usedTokens} {String(chosen.reduce((all, part) => all + BigInt(part.tokens), BigInt(0)))}
      {" "}· {de.usedSeconds} {chosen.reduce((all, part) => all + part.secs, 0)}</p>}
    {!ready && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => {
      if (!goals || !works || !grants[0]) return;
      onCheck({
        kind: "assign", brief: brief.trim(), criteria: goals, dependencies: works, artifacts: grants[0].artifacts,
        rows: chosen.map(part => ({ row: part.row.row, max_tokens: part.tokens, wall_secs: part.secs })),
        lifetime_secs: lifetime,
      });
    }}>{de.check}</button>
  </>;
}

function RequestEditor({ row, brief: known, disabled, onCheck }: {
  row: Named<Grant>; brief?: string; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const [brief, setBrief] = useState(known ?? "");
  const [criteria, setCriteria] = useState("");
  const [dependencies, setDependencies] = useState("");
  // The approved content is fixed. It is typed only if the server does not name it.
  const listed = row.artifacts.length > 0;
  const [artifacts, setArtifacts] = useState("");
  const [tokens, setTokens] = useState(row.max_tokens ?? "");
  const [secs, setSecs] = useState(row.wall_secs === null ? NaN : Number(row.wall_secs));
  const [lifetime, setLifetime] = useState<number | null>(DAY);
  const [goals, works, shared] = [
    lines(criteria), lines(dependencies), listed ? row.artifacts : lines(artifacts),
  ];
  const ready = brief.trim() !== "" && goals !== null && works !== null
    && shared !== null && shared.every(digest => /^[a-fA-F0-9]{64}$/.test(digest))
    && whole(tokens) && within(tokens, row.max_tokens)
    && seconds(secs) && within(String(secs), row.wall_secs);
  return <>
    <GrantFacts row={row} />
    <fieldset disabled={disabled}>
      <label>{de.brief}<textarea rows={5} maxLength={4_096} value={brief}
        onChange={event => setBrief(event.currentTarget.value)} /></label>
      <small>{de.briefHint}</small>
      <label>{de.criteria}<textarea rows={3} value={criteria}
        onChange={event => setCriteria(event.currentTarget.value)} /></label>
      <label>{de.dependencies}<textarea rows={2} spellCheck={false} value={dependencies}
        onChange={event => setDependencies(event.currentTarget.value)} /></label>
      {listed ? <Listed digests={row.artifacts} /> : <>
        <label>{de.artifacts}<textarea rows={3} spellCheck={false} value={artifacts}
          onChange={event => setArtifacts(event.currentTarget.value)} /></label>
        <small>{de.artifactsHint}</small>
      </>}
      <Budget tokens={tokens} secs={secs} onTokens={setTokens} onSeconds={setSecs} />
      <Lifetime value={lifetime} spans={requestSpans} none={de.untilGrant} onChange={setLifetime} />
    </fieldset>
    {!ready && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => {
      if (!goals || !works || !shared) return;
      onCheck({
        kind: "request", row: row.row, brief: brief.trim(), criteria: goals, dependencies: works, artifacts: shared,
        max_tokens: tokens, wall_secs: secs, lifetime_secs: lifetime,
      });
    }}>{de.check}</button>
  </>;
}

function AllowEditor({ row, askFirst, disabled, onCheck }: {
  row: Named<Team>; askFirst: boolean; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const others = row.content.members.flatMap(({ who }) => who.own || who.person === null ? []
    : [{ person: who.person, name: who.name }]);
  const [member, setMember] = useState(others[0]?.person ?? "");
  const [purpose, setPurpose] = useState("analysis");
  const [choice, setChoice] = useState("standing");
  // Asking first is a standing permission whose requests only become suggestions.
  const first = choice === "ask_first";
  const mode = first ? "standing" : choice;
  const [requests, setRequests] = useState(NaN);
  const [tokens, setTokens] = useState("");
  // Without a chosen end the permission stands until it is withdrawn.
  const [lifetime, setLifetime] = useState<number | null>(null);
  const most = mode === "standing" ? requests : 1;
  const ready = others.some(who => who.person === member) && whole(tokens) && within(tokens, MAX_REQUEST_TOKENS)
    && (mode !== "standing" || (Number.isInteger(most) && most >= 2 && most <= MAX_REQUESTS));
  return <>
    <p>{de.id} <bdi>{row.team}</bdi></p>
    <fieldset disabled={disabled}>
      <label>{de.asked}
        <select value={member} onChange={event => setMember(event.currentTarget.value)}>
          {others.map(who => <option key={who.person} value={who.person}>{who.name}</option>)}
        </select>
      </label>
      <label>{de.purpose}
        <select value={purpose} onChange={event => setPurpose(event.currentTarget.value)}>
          {["analysis", "review"].map(name => <option key={name} value={name}>{word(de.kinds, name)}</option>)}
        </select>
      </label>
      <label>{de.mode}
        <select value={choice} onChange={event => setChoice(event.currentTarget.value)}>
          {Object.keys(de.modes).map(name => <option key={name} value={name}>{word(de.modes, name)}</option>)}
          {askFirst && <option value="ask_first">{de.askFirst}</option>}
        </select>
      </label>
      {mode === "standing" && <>
        <label>{de.requests}
          <input type="number" inputMode="numeric" min={2} max={MAX_REQUESTS}
            value={Number.isNaN(requests) ? "" : requests}
            onChange={event => setRequests(event.currentTarget.valueAsNumber)} />
        </label>
        <small>{de.requestsHint}</small>
      </>}
      <label>{de.tokensEach}
        <input inputMode="numeric" autoComplete="off" maxLength={7} value={tokens}
          onChange={event => setTokens(event.currentTarget.value)} />
      </label>
      <small>{de.tokensEachHint}</small>
      <Lifetime value={lifetime} spans={teamSpans} none={de.untilWithdrawn} label={de.end} onChange={setLifetime} />
    </fieldset>
    {mode === "one_task" ? <p>{de.effect.allow_requests}</p>
      : Number.isInteger(requests) && requests >= 2 && requests <= MAX_REQUESTS
        && <p>{first ? de.askFirstDaily(requests) : de.askDaily(requests)}</p>}
    <p>{de.askHint}</p>
    {!ready && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => onCheck({
      kind: "allow", row: row.row, member, purpose, mode, max_requests: most, max_tokens: tokens,
      lifetime_secs: lifetime, ask_first: first,
    })}>{de.check}</button>
  </>;
}

/** A new grant for one piece of work of another member. It starts nothing. */
function GrantEditor({ row, offered, disabled, onResults, onCheck }: {
  row: Named<Team>; offered: Offered | undefined; disabled: boolean; onResults: (next: boolean) => void;
  onCheck: (wish: Wish) => void;
}) {
  const others = row.content.members.filter(({ who }) => !who.own && who.person !== null).map(item => item.who);
  const [member, setMember] = useState(others[0]?.person ?? "");
  const [work, setWork] = useState("analysis");
  const [text, setText] = useState("");
  const [step, setStep] = useState("");
  const [tokens, setTokens] = useState("");
  const [secs, setSecs] = useState(NaN);
  const [lifetime, setLifetime] = useState<number | null>(DAY);
  const [chosen, setChosen] = useState<string[]>([]);
  const planned = row.content.goal.kind === "plan";
  const brief = text.trim();
  // Nobody checks an own result. A chosen one stays visible and says why.
  const own = (result: Contribution) => work === "review" && result.recipient.person === member;
  const listed = offered?.rows ?? [];
  const results = listed.filter(result => chosen.includes(result.row));
  const ready = others.some(who => who.person === member) && briefFits(brief)
    && (step === "" || (planned && /^[A-Za-z0-9._-]{1,96}$/.test(step)))
    && whole(tokens) && within(tokens, MAX_REQUEST_TOKENS) && seconds(secs) && secs <= MAX_WORK_SECS
    && results.length === chosen.length && chosen.length <= GRANT_RESULTS && !results.some(own);
  return <>
    <p>{de.id} <bdi>{row.team}</bdi></p>
    <p>{de.grantStartsNothing}</p>
    <fieldset disabled={disabled}>
      <label>{de.recipient}
        <select value={member} onChange={event => setMember(event.currentTarget.value)}>
          {others.map(who => <option key={who.person} value={who.person ?? ""}>{who.name}</option>)}
        </select>
      </label>
      <label>{de.purpose}
        <select value={work} onChange={event => setWork(event.currentTarget.value)}>
          {["analysis", "review"].map(name => <option key={name} value={name}>{word(de.kinds, name)}</option>)}
        </select>
      </label>
      <label>{de.brief}<textarea rows={5} maxLength={BRIEF_BYTES} value={text}
        onChange={event => setText(event.currentTarget.value)} /></label>
      <small>{de.grantText}</small>
      {planned && <>
        <label>{de.grantStep}<input autoComplete="off" maxLength={96} value={step}
          onChange={event => setStep(event.currentTarget.value.trim())} /></label>
        <small>{de.grantStepHint}</small>
      </>}
      <Budget tokens={tokens} secs={secs} onTokens={setTokens} onSeconds={setSecs} />
      <small>{de.grantLimits}</small>
      <Lifetime value={lifetime} spans={requestSpans} none={de.untilTeam} label={de.end} onChange={setLifetime} />
    </fieldset>
    <fieldset disabled={disabled}>
      <legend>{de.results}</legend>
      {listed.map(result => {
        const on = chosen.includes(result.row);
        return <label key={result.row}>
          <input type="checkbox" checked={on} disabled={!on && (own(result) || chosen.length >= GRANT_RESULTS)}
            onChange={() => setChosen(on ? chosen.filter(item => item !== result.row) : [...chosen, result.row])} />
          {word(de.kinds, result.kind)} · <Name who={result.recipient} />
          {" "}· {result.updated_at === null ? de.unknown : <Time value={result.updated_at} />}
        </label>;
      })}
      {offered && listed.length === 0 && <p>{de.resultsNone}</p>}
      {chosen.length >= GRANT_RESULTS && <p>{de.resultsMost}</p>}
      {results.some(own) && <p role="status">{de.resultsOwn}</p>}
      {(!offered || offered.more) && <button type="button" disabled={disabled}
        onClick={() => onResults(offered !== undefined)}>{offered ? de.resultsMore : de.resultsLoad}</button>}
    </fieldset>
    {!ready && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={disabled || !ready} onClick={() => onCheck({
      kind: "grant", row: row.row, member, work, brief, step: step === "" ? null : step, results: chosen,
      max_tokens: tokens, wall_secs: secs, lifetime_secs: lifetime,
    })}>{de.check}</button>
  </>;
}

function End({ value }: { value: string | null }) {
  return <Fact label={de.end}>{value === null ? de.untilWithdrawn : <>{de.expires} <Time value={value} /></>}</Fact>;
}
/** An older permission has no daily number, so its count states no time span. */
function PermissionFacts({ row }: { row: Permission }) {
  return <dl className="assistant-facts">
    <Fact label={de.id}><bdi>{row.team}</bdi></Fact>
    <Fact label={de.state}>{row.revoked ? de.withdrawn : row.expired ? de.ended : de.given}</Fact>
    <Fact label={de.asks}><Name who={row.issuer} /></Fact>
    <Fact label={de.asked}><Name who={row.recipient} /></Fact>
    <Fact label={de.purpose}>{word(de.kinds, row.kind)}</Fact>
    <Fact label={de.mode}>{modeName(row.mode, row.ask_first)}</Fact>
    <Fact label={de.requestsUsed}>
      {row.used ?? de.unknown} {de.ofAtMost} {row.max_requests}{(row.daily || row.ask_first) && <> · {de.dailyCount}</>}
    </Fact>
    <Fact label={de.tokensEach}>{row.max_tokens}</Fact>
    <End value={row.expires_at} />
    <Fact label={de.permissionName}><bdi>{row.id}</bdi> · {de.revision} {row.revision}</Fact>
  </dl>;
}

/** The text of another assistant is only ever shown under its mark. */
function UnverifiedText({ who, text }: { who: Who; text: string }) {
  return <section>
    <h5>{de.unverifiedText} <Name who={who} /></h5>
    <p style={{ whiteSpace: "pre-wrap" }}><bdi>{text}</bdi></p>
  </section>;
}
function SuggestionFacts({ row }: { row: Suggestion }) {
  return <>
    <dl className="assistant-facts">
      <Fact label={de.id}><bdi>{row.team}</bdi></Fact>
      <Fact label={de.state}>{word(de.wishStates, row.state)}</Fact>
      <Fact label={de.issuer}><Name who={row.issuer} /></Fact>
      <Fact label={de.recipient}><Name who={row.recipient} /></Fact>
      <Fact label={de.purpose}>{word(de.kinds, row.kind)}</Fact>
      <Fact label={de.tokens}>{row.max_tokens}</Fact>
      <Fact label={de.seconds}>{row.wall_secs}</Fact>
      <Fact label={de.askedAt}><Time value={row.asked_at} /></Fact>
      <Fact label={de.answerUntil}><Time value={row.expires_at} /></Fact>
      <Fact label={de.permissionName}><bdi>{row.permission}</bdi></Fact>
    </dl>
    {row.brief !== null && <UnverifiedText who={row.issuer} text={row.brief} />}
    {row.contribution && <p>{de.wishWork}</p>}
  </>;
}

function PlaceFacts({ place }: { place: Step | null }) {
  return place ? <StepFacts row={place} /> : <Fact label={de.step}>{de.noStep}</Fact>;
}
function GrantFacts({ row }: { row: Grant }) {
  return <dl className="assistant-facts">
    <Fact label={de.id}><bdi>{row.team}</bdi>{row.revoked && ` · ${de.revoked}`}</Fact>
    <Fact label={de.issuer}><Name who={row.issuer} /></Fact>
    <Fact label={de.recipient}><Name who={row.recipient} /></Fact>
    <Fact label={de.work}>{word(de.kinds, row.kind)}</Fact>
    <PlaceFacts place={row.place} />
    <Fact label={de.bytes}><Amount value={row.max_bytes} /></Fact>
    <Fact label={de.tokens}><Amount value={row.max_tokens} /></Fact>
    <Fact label={de.seconds}><Amount value={row.wall_secs} /></Fact>
    <Fact label={de.expires}><Time value={row.expires_at} /></Fact>
  </dl>;
}

const titles: Record<Change["kind"], string> = {
  create: de.create, update: de.edit, reassign: de.reassign, archive: de.archive, propose: de.propose,
  link: de.link, revoke: de.revoke, cancel: de.cancel, request: de.request, assign: de.assign,
  allow_requests: de.allow, withdraw_requests: de.withdraw, create_grant: de.grant,
  accept_wish: de.acceptTitle, decline_wish: de.declineTitle,
};

function size(item: Shared): string {
  return item.bytes === null ? de.sizeUnknown : `${item.bytes} Bytes`;
}
/** The whole work that is about to be allowed, as the server would write it. */
function GrantPreviewFacts({ grant, change }: { grant: GrantPreview; change: Change }) {
  const results = change.kind === "create_grant" ? change.results : [];
  return <>
    <dl className="assistant-facts">
      <Fact label={de.issuer}><Name who={grant.issuer} /></Fact>
      <Fact label={de.recipient}><Name who={grant.recipient} /></Fact>
      <Fact label={de.work}>{word(de.kinds, grant.kind)}</Fact>
      <PlaceFacts place={grant.place} />
      {change.kind === "create_grant"
        && <Fact label={de.brief}><span style={{ whiteSpace: "pre-wrap" }}><bdi>{grant.brief}</bdi></span></Fact>}
      <Fact label={de.tokens}>{grant.max_tokens}</Fact>
      <Fact label={de.seconds}>{grant.wall_secs}</Fact>
      <Fact label={de.expires}><Time value={grant.expires_at} /></Fact>
      <Fact label={de.provider}><bdi>{grant.provider}</bdi></Fact>
      <Fact label={de.model}><bdi>{grant.model}</bdi></Fact>
    </dl>
    {change.kind !== "create_grant" && <UnverifiedText who={grant.issuer} text={grant.brief} />}
    <p>{de.grantShares}</p>
    <ul>{grant.shared.map((item, index) => {
      const result = index === 0 ? null : results[index - 1] ?? null;
      return <li key={item.digest}>
        {index === 0 ? de.textAbove : <>{de.result}{result && <>: {word(de.kinds, result.kind)} · <Name
          who={result.recipient} /></>}</>}
        {" "}· <code>{item.digest}</code> · {size(item)}
      </li>;
    })}</ul>
  </>;
}

/** Only what the server has previewed, never the form. */
function ChangeFacts({ review }: { review: Review }) {
  const { change } = review;
  return <>
    <h4>{titles[change.kind]}</h4>
    <dl className="assistant-facts">
      {change.team !== null && <Fact label={de.id}><bdi>{change.team}</bdi></Fact>}
      {change.kind !== "create" && change.kind !== "assign" && change.kind !== "allow_requests"
        && change.kind !== "create_grant" && <Fact label={change.kind === "propose" || change.kind === "link"
          ? de.planRevision : de.revision}>{change.revision}</Fact>}
      {(change.kind === "create" || change.kind === "update") && <>
        <Fact label={de.name}><bdi>{change.content.name}</bdi></Fact>
        <ContentFacts content={change.content} />
      </>}
      {change.kind === "reassign" && <Fact label={de.coordinator}><Name who={change.member} /></Fact>}
      {(change.kind === "revoke" || change.kind === "cancel") && <>
        {change.issuer && <Fact label={de.issuer}><Name who={change.issuer} /></Fact>}
        {change.recipient && <Fact label={de.recipient}><Name who={change.recipient} /></Fact>}
        {change.step !== null && <Fact label={de.step}><bdi>{change.step}</bdi></Fact>}
      </>}
      {change.kind === "request" && <>
        <Fact label={de.recipient}><Name who={change.recipient} /></Fact>
        <Fact label={de.work}>{word(de.kinds, change.work)}</Fact>
        <SpecFacts spec={change.spec} />
      </>}
      {change.kind === "assign" && <>
        <Fact label={de.work}>{word(de.kinds, change.work)}</Fact>
        <Fact label={de.brief}><span style={{ whiteSpace: "pre-wrap" }}><bdi>{change.brief}</bdi></span></Fact>
        {change.criteria.length > 0 && <Fact label={de.criteria}><Lines rows={change.criteria} /></Fact>}
        {change.dependencies.length > 0 && <Fact label={de.dependencies}><Lines rows={change.dependencies} /></Fact>}
        {change.recipients.map((to, index) => <Fact key={index} label={de.recipient}>
          <Name who={to.recipient} /> · {de.tokens} {to.max_tokens} · {de.seconds} {to.wall_secs}
          {" "}· {de.deadline} <Time value={to.deadline} /> · {de.grantRevision} {to.revision}
        </Fact>)}
        <Fact label={de.total}>
          {de.usedTokens}: {change.total_tokens} · {de.usedSeconds}: {change.total_secs}
        </Fact>
      </>}
      {(change.kind === "allow_requests" || change.kind === "withdraw_requests") && <>
        {change.issuer && <Fact label={de.asks}><Name who={change.issuer} /></Fact>}
        {change.recipient && <Fact label={de.asked}><Name who={change.recipient} /></Fact>}
        {change.purpose !== null && <Fact label={de.purpose}>{word(de.kinds, change.purpose)}</Fact>}
        <Fact label={de.permissionName}><bdi>{change.id}</bdi></Fact>
      </>}
      {change.kind === "allow_requests" && <>
        <Fact label={de.mode}>{modeName(change.mode, change.ask_first)}</Fact>
        <Fact label={de.requests}>{change.max_requests}</Fact>
        <Fact label={de.tokensEach}>{change.max_tokens}</Fact>
        <End value={change.expires_at} />
      </>}
      {change.kind === "decline_wish" && <>
        {change.issuer && <Fact label={de.issuer}><Name who={change.issuer} /></Fact>}
        {change.recipient && <Fact label={de.recipient}><Name who={change.recipient} /></Fact>}
        {change.purpose !== null && <Fact label={de.purpose}>{word(de.kinds, change.purpose)}</Fact>}
      </>}
    </dl>
    {review.grant && <GrantPreviewFacts grant={review.grant} change={change} />}
    {change.kind === "allow_requests" && change.ask_first ? <p>{de.askFirstDaily(change.max_requests)}</p>
      : change.kind === "allow_requests" && change.daily ? <p>{de.askDaily(change.max_requests)}</p>
        : de.effect[change.kind] && <p>{de.effect[change.kind]}</p>}
    {change.kind === "allow_requests" && <>
      <p>{change.ask_first ? de.askFirstShares : change.daily ? de.askSharesDaily : de.askShares}</p>
      <p>{de.askHint}</p>
    </>}
    {(change.kind === "request" || change.kind === "assign") && (review.shared.length === 0 ? <p>{de.sharesNothing}</p> : <>
      <p>{change.kind === "assign" ? de.taskShares : de.shares}</p>
      <ul>{review.shared.map(item => <li key={item.digest}>
        <code>{item.digest}</code> · {size(item)}
      </li>)}</ul>
    </>)}
    {review.invalidated > 0 && <p>{de.invalidated} {review.invalidated}</p>}
    <p>{de.reviewUntil} <Time value={review.review_until} /></p>
  </>;
}

/** One entry for each assistant of an accepted task. */
function TaskAnswers({ rows, disabled, onCompare }: {
  rows: TaskAnswer[]; disabled: boolean; onCompare: (row: string) => void;
}) {
  const first = rows.find(row => row.row !== null)?.row;
  return <>
    {rows.map((row, index) => <article key={index}>
      {row.contribution ? <ContributionFacts row={row.contribution} />
        : <p><Name who={row.recipient} />: {de.taskNone}</p>}
    </article>)}
    {first && <button disabled={disabled} onClick={() => onCompare(first)}>{de.compare}</button>}
  </>;
}

type Form =
  | { kind: "team"; row?: Named<Team> }
  | { kind: "reassign"; row: Named<Team> }
  | { kind: "request"; row: Named<Grant>; brief?: string }
  | { kind: "assign"; grants: Named<Grant>[] }
  | { kind: "allow"; row: Named<Team> }
  | { kind: "grant"; row: Named<Team> };

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.teams;
  const { answer, fresh } = useTeams(data);
  // The last page stays behind a review and holds the names of the form.
  const [kept, setKept] = useState<{ data: unknown; page: Page }>();
  if (answer?.status === "page" && kept?.data !== data) setKept({ data, page: answer });
  // A change can use up what the last page offered.
  if (answer?.status === "saved" && kept) setKept(undefined);
  const page = answer?.status === "page" ? answer : kept?.page;
  const [form, setForm] = useState<Form>();
  const [wish, setWish] = useState<Wish>();
  // Hidden only once the server has shown that it does not know this mode.
  const [askFirst, setAskFirst] = useState(true);
  const known = answer?.status === "page" ? answer.ask_first_supported : null;
  if (known !== null && known !== askFirst) setAskFirst(known);
  // Every loaded page of results stays usable for the open draft.
  const [loading, setLoading] = useState<{ row: string; next: boolean }>();
  const [loaded, setLoaded] = useState<{ data: unknown; offered: Offered }>();
  if (answer?.status === "results" && loading && loaded?.data !== data) {
    const before = loading.next && loaded?.offered.row === loading.row ? loaded.offered.rows : [];
    setLoaded({ data, offered: { row: loading.row, rows: [...before, ...answer.rows], more: answer.more } });
  }
  // A new grant opens the draft of its request. Only the owner sends it.
  const [created, setCreated] = useState<unknown>();
  if (answer?.status === "saved" && answer.grant && created !== data) {
    const grant = answer.grant;
    setCreated(data);
    if (grant.row !== null && grant.requestable) {
      setForm({
        kind: "request", row: { ...grant, row: grant.row }, brief: wish?.kind === "grant" ? wish.brief : undefined,
      });
    }
  }
  const [closed, setClosed] = useState<unknown>();
  const [sent, setSent] = useState<unknown>();
  const disabled = busy || session.pending;
  const instance = session.view?.instance ?? "";

  // A draft never waits in a hidden tab. A review ends by its own short time,
  // because its code may have to be fetched elsewhere.
  useEffect(() => {
    const hide = () => {
      if (document.visibilityState === "hidden") setForm(undefined);
    };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, []);

  function send(operation: Record<string, unknown>, code?: string) {
    void run({ action: "domain", domain: "teams", operation }, code);
  }
  function open(operation: Record<string, unknown> = { op: "open" }) {
    setForm(undefined);
    setWish(undefined);
    send(operation);
  }
  function section(name: Section, team: string | null = null) {
    open({ op: "section", section: name, team });
  }
  function compare(row: string) {
    send({ op: "compare", row });
  }
  function draftGrant(row: Named<Team>) {
    // An earlier list may name rows that the bridge no longer holds.
    setLoading(undefined);
    setLoaded(undefined);
    setForm({ kind: "grant", row });
  }
  function results(row: string, next: boolean) {
    setLoading({ row, next });
    send({ op: "results", row, next });
  }
  function preview(change: Wish) {
    setWish(change);
    setClosed(data);
    send({ op: "preview", change });
  }
  function apply(review: Review, code?: string) {
    if (!wish) return;
    // One confirmation per preview, whatever becomes of the answer.
    setSent(data);
    setForm(undefined);
    send({ op: "apply", review: review.review, change: wish }, code);
  }
  const again = <button disabled={disabled} onClick={() => open()}>{de.again}</button>;

  if (data === undefined) {
    return <><p>{de.intro}</p><button disabled={disabled} onClick={() => open()}>{de.open}</button></>;
  }
  if (!answer) return <><p role="alert">{de.unreadable}</p>{again}</>;
  if (sent === data) return <>
    {!busy && <p role="alert">{de.uncertain}{wish?.kind === "grant" && ` ${de.grantLook}`}</p>}
    {again}
  </>;

  const live = answer.status === "review" && fresh && closed !== data && wish !== undefined;
  // An unfinished form survives a refusal and an ended preview. It stays
  // mounted behind the preview, so that going back finds every entry.
  const editing = !!form && (form.kind !== "team" || !!page)
    && (answer.status === "page" || answer.status === "comparison" || answer.status === "results"
    || (answer.status === "saved" && answer.grant !== null) || answer.status === "unsupported"
    || answer.status === "protected" || (answer.status === "review" && !live));
  const next = editing ? null : again;
  const act = (label: string, action: () => void) => <button disabled={disabled} onClick={action}>{label}</button>;

  function rows(shown: Page): ReactNode {
    switch (shown.section) {
      case "teams": return shown.rows.map(row => <article key={row.row}>
        <TeamFacts row={row} />
        <div className="assistant-bar">
          {(["grants", "contributions", "proposals", "evidence"] as const).map(name =>
            <button key={name} disabled={disabled} onClick={() => section(name, row.row)}>{de.sections[name]}</button>)}
        </div>
        {row.editable && <div className="assistant-bar">
          {act(de.edit, () => setForm({ kind: "team", row }))}
          {row.content.members.length > 1 && act(de.reassign, () => setForm({ kind: "reassign", row }))}
          {row.plannable && act(de.propose, () => preview({ kind: "propose", row: row.row }))}
          {row.plannable && act(de.link, () => preview({ kind: "link", row: row.row }))}
          {act(de.archive, () => preview({ kind: "archive", row: row.row }))}
        </div>}
        {row.ask === "ready" ? <div className="assistant-bar">
          {act(de.allow, () => setForm({ kind: "allow", row }))}
          {act(de.grant, () => draftGrant(row))}
        </div>
          : row.ask !== "read_only" && <p>{word(de.askReasons, row.ask)}</p>}
      </article>);
      case "grants": return <>
        {shown.rows.map(row => <article key={row.row}>
          <GrantFacts row={row} />
          <div className="assistant-bar">
            {row.requestable && act(de.request, () => setForm({ kind: "request", row }))}
            {row.revocable && act(de.revoke, () => preview({ kind: "revoke", row: row.row }))}
          </div>
        </article>)}
        {tasks(shown.rows).map(grants => <section key={grants[0]?.row}>
          <p><bdi>{grants[0]?.team}</bdi> · {word(de.kinds, grants[0]?.kind ?? "")}: {grants.map((row, index) =>
            <span key={row.row}>{index > 0 && ", "}<Name who={row.recipient} /></span>)}</p>
          {act(de.assign, () => setForm({ kind: "assign", grants }))}
        </section>)}
      </>;
      case "contributions": return shown.rows.map(row => <article key={row.row}>
        <ContributionFacts row={row} />
        <div className="assistant-bar">
          {act(de.receipt, () => send({ op: "receipt", row: row.row }))}
          {row.kind !== "verify_artifact" && act(de.compare, () => compare(row.row))}
          {row.cancellable && act(de.cancel, () => preview({ kind: "cancel", row: row.row }))}
        </div>
      </article>);
      case "proposals": return <>
        <p>{de.proposalsHint}</p>
        {shown.rows.map(row => <article key={row.row}>
          <dl className="assistant-facts">
            <Fact label={de.id}><bdi>{row.team}</bdi></Fact>
            <Fact label={de.recipient}><Name who={row.recipient} /></Fact>
            <Fact label={de.work}>{word(de.kinds, row.kind)}</Fact>
            <Fact label={de.state}>{row.used ? de.accepted
              : row.blocked !== null ? word(de.reasons, row.blocked) : drift(row.stale)}</Fact>
            <StepFacts row={row} />
            <SpecFacts spec={row.spec} />
          </dl>
          {!row.used && !row.granted && <p>{de.ungranted}</p>}
          {row.approvable && act(de.approve, () => preview({ kind: "approve", row: row.row }))}
        </article>)}
      </>;
      case "evidence": return <>
        <p>{de.evidenceHint}</p>
        {shown.rows.map(row => <article key={row.row}>
          <dl className="assistant-facts">
            {row.team !== null && <Fact label={de.id}><bdi>{row.team}</bdi></Fact>}
            <StepFacts row={row} />
            <Fact label={de.goalPlan}>
              {row.linked === null ? de.linkUnknown : row.linked ? de.linked : de.notLinked} · {drift(row.stale)}
            </Fact>
            <Fact label={de.result}><code>{row.result}</code></Fact>
          </dl>
          <div className="assistant-bar">
            {act(de.receipt, () => send({ op: "receipt", row: row.row }))}
            {act(de.compare, () => compare(row.row))}
          </div>
        </article>)}
      </>;
      case "permissions": return <>
        <p>{de.askHint}</p>
        {shown.rows.map(row => <article key={row.row}>
          <PermissionFacts row={row} />
          {row.withdrawable ? act(de.withdraw, () => preview({ kind: "withdraw", row: row.row }))
            : !row.revoked && !row.issuer.own && <p>{de.withdrawElsewhere} <Name who={row.issuer} /></p>}
        </article>)}
      </>;
      case "wishes": return <>
        <p>{de.wishesHint}</p>
        {shown.rows.map(row => <article key={row.row}>
          <SuggestionFacts row={row} />
          {row.can_answer ? <div className="assistant-bar">
            {act(de.accept, () => preview({ kind: "accept", row: row.row }))}
            {act(de.decline, () => preview({ kind: "decline", row: row.row }))}
          </div>
            : row.state === "open" && !row.issuer.own && <p>{de.answerElsewhere} <Name who={row.issuer} /></p>}
        </article>)}
      </>;
    }
  }

  function list(shown: Page): ReactNode {
    const current: Section = shown.section === "teams" && shown.archived ? "archived" : shown.section;
    return <>
      <div className="assistant-bar">{(Object.keys(de.sections) as Section[]).map(name =>
        <button key={name} disabled={disabled} aria-pressed={name === current && shown.team === null}
          onClick={() => section(name)}>{de.sections[name]}</button>)}</div>
      {shown.team !== null && <p>{de.onlyTeam} <bdi>{shown.team}</bdi></p>}
      {!fresh && <p role="status">{de.stale}</p>}
      {shown.rows.length === 0 && <p>{de.empty[shown.section]}</p>}
      {shown.rows.length > 0 && rows(shown)}
      {shown.limited && <p>{de.limited}</p>}
      {shown.more && act(de.more, () => open({ op: "next" }))}
      {!shown.writable ? <><p>{de.readOnly}</p><Command instance={instance} /></>
        : shown.section === "teams" && act(de.create, () => setForm({ kind: "team" }))}
      {again}
    </>;
  }

  function body(shown: Answer): ReactNode {
    switch (shown.status) {
      case "page": return !editing && list(shown);
      case "receipt": return closed === data && page ? list(page) : <>
        <ReceiptFacts receipt={shown.receipt} />
        {page ? act(de.back, () => setClosed(data)) : again}
      </>;
      case "comparison": return !editing && (closed === data && page ? list(page) : <>
        {!fresh && <p role="status">{de.stale}</p>}
        <ComparisonFacts compared={shown.comparison} disabled={disabled}
          onOpen={row => send({ op: "receipt", row })} onRequest={row => setForm({ kind: "request", row })} />
        {page ? act(de.back, () => setClosed(data)) : again}
      </>);
      case "results": return !editing && (page ? list(page) : again);
      case "review": return !live ? <>{!fresh && <p role="status">{de.expired}</p>}{next}</> : <>
        <h4>{de.review}</h4>
        <p>{session.view?.name}</p>
        <ChangeFacts review={shown} />
        <p>{de.fingerprint} <code>{shown.fingerprint}</code></p>
        {shown.device
          ? <CodeForm review={shown.review} host={session.host} label={de.confirm} disabled={disabled}
            onCode={code => apply(shown, code)} />
          : <button className="primary" disabled={disabled} onClick={() => apply(shown)}>{de.confirm}</button>}
        {act(de.back, () => setClosed(data))}
      </>;
      case "saved": return <>
        <p role="status">{shown.answers?.some(row => row.contribution === null) ? de.taskPartial
          : shown.replay ? de.replay : de.saved}</p>
        {shown.what === "grant" && <p>{de.grantRevoked}</p>}
        {shown.what === "declined" && <p>{de.wishDeclined}</p>}
        {shown.grant && <>
          <p>{de.grantCreated}</p>
          <p>{de.grantStartsNothing}</p>
          {!editing && <GrantFacts row={shown.grant} />}
        </>}
        {shown.what === "steps" && shown.count !== null && <p>{de.steps} {shown.count}</p>}
        {shown.what === "evidence" && shown.count !== null && <p>
          {de.attached} {shown.count}{shown.plan_revision !== null && ` · ${de.planRevision} ${shown.plan_revision}`}
        </p>}
        {shown.team && <TeamFacts row={shown.team} />}
        {shown.contribution && <ContributionFacts row={shown.contribution} />}
        {shown.permission && <PermissionFacts row={shown.permission} />}
        {shown.answers && <TaskAnswers rows={shown.answers} disabled={disabled} onCompare={compare} />}
        {next}
      </>;
      case "conflict": return wish?.kind === "grant" ? <>
        <p role="alert">{shown.current_revision === null ? de.grantMoved : de.grantExists}</p>
        {act(de.sections.grants, () => section("grants"))}
        {again}
      </> : <><p role="alert">{shown.current_revision === null
        ? de.gone : `${de.conflict} ${shown.current_revision}.`}</p>{again}</>;
      case "protected": return wish?.kind === "grant" || wish?.kind === "accept" ? <>
        <p role="alert">{de.grantProtected}</p>
        <p>{de.grantReconfirm}</p>
        <Command instance={instance} />
        {next}
      </> : <>
        <p role="alert">{wish?.kind === "allow" ? de.askProtected : de.protected}</p>{next}
      </>;
      case "unsupported": return <><p role="alert">{de.notHere}</p>{next}</>;
      case "not_shared": return <>
        <p>{de.notShared}</p>
        <Command instance={shown.instance} />
        <p>{de.shareModes}</p>
        {again}
      </>;
      case "not_offered": return <p>{de.notOffered}</p>;
      case "changed": return <><p role="alert">{de.changed}</p>{again}</>;
      // The same words name the same grant, so checking them again cannot
      // create a second one. Nothing is confirmed by that.
      case "uncertain": return <>
        <p role="alert">{de.uncertain}</p>
        {wish?.kind === "grant" && act(de.grantRetry, () => preview(wish))}
        {again}
      </>;
      case "no_comparison": return <><p role="alert">{de.noComparison}</p>{page && list(page)}{!page && again}</>;
      case "unavailable": return <><p role="alert">{de.unavailable}</p>{again}</>;
    }
  }

  return <>
    {body(answer)}
    {form && <div hidden={!editing}>
      <h4>{form.kind === "request" ? de.request : form.kind === "assign" ? de.assign
        : form.kind === "reassign" ? de.reassign : form.kind === "allow" ? de.allow
          : form.kind === "grant" ? de.grant : form.row ? de.edit : de.create}</h4>
      {form.kind === "request"
        ? <RequestEditor row={form.row} brief={form.brief} disabled={disabled} onCheck={preview} />
        : form.kind === "assign" ? <TaskEditor grants={form.grants} disabled={disabled} onCheck={preview} />
          : form.kind === "reassign" ? <CoordinatorEditor row={form.row} disabled={disabled} onCheck={preview} />
            : form.kind === "allow"
              ? <AllowEditor row={form.row} askFirst={askFirst} disabled={disabled} onCheck={preview} />
              : form.kind === "grant" ? <GrantEditor row={form.row} disabled={disabled} onCheck={preview}
                offered={loaded?.offered.row === form.row.row ? loaded.offered : undefined}
                onResults={next => results(form.row.row, next)} />
              : page && <TeamEditor page={page} row={form.row} disabled={disabled} onCheck={preview} />}
      <button disabled={disabled} onClick={() => open()}>{de.back}</button>
    </div>}
  </>;
}

// Another assistant never inherits a draft or a review.
function TeamsPanel(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const teams: Slot = { section: { label: de.title, View: TeamsPanel } };
