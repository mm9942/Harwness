import { useMemo, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Which tools the server reports for the assistant, and why one is missing.
// Read only: a row grants nothing and promises nothing. A tool that nobody could
// check stays apart from one that is missing. Names are foreign text and only
// ever rendered as text.

type Surface = "conversation" | "work";
type Access =
  | { kind: "direct" }
  | { kind: "delegated"; roles: string[] }
  | { kind: "operator_only" }
  | { kind: "unavailable"; reason: string; node: string | null; feature: string | null };
type Row = { name: string; access: Access; baseline: boolean | null };
type View = {
  status: "view"; surface: Surface; checked_at: string; rows: Row[];
  parity: { baseline: number; available: number } | null; partial: boolean;
};
type Answer = View | { status: "changed" | "unavailable" | "unsupported" };

const surfaces: Record<Surface, string> = { conversation: "Im Chat", work: "In der Hintergrundarbeit" };
const reasons: Record<string, string> = {
  work_session_unavailable: "Es ist keine Arbeit offen, in der das geprüft werden könnte.",
  execution_scope_unavailable: "Die offene Arbeit legt nicht fest, wo sie handeln darf.",
  turn_does_not_allow_tools: "Der Chat nutzt diese Werkzeuge nicht.",
  tool_not_admitted: "Hier nicht erlaubt oder nicht bekannt. Der Server sagt nicht, was davon.",
  operator_command_not_admitted: "Dieser Befehl ist hier nicht erlaubt.",
  node_unreachable: "Der Rechner war nicht erreichbar.",
  feature_not_offered: "Der Rechner bietet die benötigte Funktion nicht an.",
  not_configured: "Nicht eingerichtet, zum Beispiel weil kein Modell freigegeben ist.",
  not_granted: "Das Recht fehlt.",
};
// These say only that nobody could ask. The tool may exist.
const open = ["work_session_unavailable", "execution_scope_unavailable", "node_unreachable"];

// This page's own reading of a tool name, for display only. In the order shown.
const groupNames = {
  files: "Dateien im Arbeitsordner",
  commands: "Befehle und Programme",
  system: "Angaben zum Server",
  git: "Versionsverlauf (Git)",
  notes: "Notizen (Obsidian)",
  web: "Webseiten",
  hosts: "Dateien und Befehle auf deinen Rechnern",
  sessions: "Deine Sitzungen",
  work: "Hintergrundarbeit",
  proposals: "Vorschläge und Persona",
  assistants: "Anfragen an andere Assistenten",
  other: "Andere Werkzeuge",
};
type Group = keyof typeof groupNames;
const names: Record<string, Group> = {
  list_sessions: "sessions", read_session: "sessions", session_state: "sessions", session_approvals: "sessions",
  prepare_session_instruction: "sessions", prepare_session_stop: "sessions", investigate_session: "sessions",
  work_status: "work", start_work: "work", propose_change: "proposals", show_persona: "proposals", read_web_page: "web",
  search_web: "web",
};
const families: Record<string, Group> = {
  fs: "files", fsread: "files", explore: "files", doc: "files",
  shell: "commands", job: "commands", process: "commands", cargo: "commands", container: "commands", tunnel: "commands",
  sys: "system", git: "git", obsidian: "notes", web: "web", browser: "web", hosts: "hosts", work_driver: "work",
};

function group(name: string): Group {
  if (Object.hasOwn(names, name)) return names[name]!;
  if (name.startsWith("peer_")) return "assistants";
  const dot = name.indexOf(".");
  const family = name.slice(0, dot);
  return dot >= 0 && Object.hasOwn(families, family) ? families[family]! : "other";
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
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
function count(value: unknown): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0);
  return value;
}
// The host leaves an unknown value out, and it stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === undefined || value === null ? null : read(value);
}

function readAccess(value: unknown): Access {
  const access = fields(value);
  switch (access.kind) {
    case "direct":
    case "operator_only":
      return { kind: access.kind };
    case "delegated": {
      const { roles } = access;
      check(Array.isArray(roles) && roles.length >= 1 && roles.length <= 8);
      return { kind: "delegated", roles: roles.map(filled) };
    }
    case "unavailable":
      return {
        kind: "unavailable", reason: filled(access.reason),
        node: maybe(access.node, filled), feature: maybe(access.feature, filled),
      };
    default: throw Error();
  }
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return { name: filled(row.name), access: readAccess(row.access), baseline: maybe(row.baseline, flag) };
}

function readParity(value: unknown): View["parity"] {
  if (value === null) return null;
  const parity = fields(value);
  const baseline = count(parity.baseline);
  const available = count(parity.available);
  check(available <= baseline);
  return { baseline, available };
}

/** `undefined` means unreadable. This never throws. */
export function readCapabilities(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "changed":
      case "unavailable":
      case "unsupported":
        return { status: answer.status };
      case "view": {
        const { surface, rows } = answer;
        check(surface === "conversation" || surface === "work");
        check(Array.isArray(rows) && rows.length <= 1024);
        const list = rows.map(readRow);
        check(new Set(list.map(row => row.name)).size === list.length);
        return {
          status: "view", surface, checked_at: date(answer.checked_at), rows: list,
          parity: readParity(answer.parity), partial: flag(answer.partial),
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** A reason this page does not know is no proof that the tool is missing. */
function unchecked({ access }: Row): boolean {
  return access.kind === "unavailable" && (open.includes(access.reason) || !Object.hasOwn(reasons, access.reason));
}

/** An unknown number is said to be unknown and never shown as zero. */
function coverage({ parity, partial, rows }: View): string {
  if (parity === null) return "Der Server hat nicht verglichen. Ob weitere Werkzeuge fehlen, ist unbekannt.";
  // The host counts a tool it could not check as not available.
  if (partial || rows.some(unchecked)) {
    return `Verglichen mit ${parity.baseline} eingebauten Werkzeugen der Terminal-Version. Wie viele hier verfügbar sind, ist unbekannt.`;
  }
  return `Eingebaute Werkzeuge der Terminal-Version, die hier verfügbar sind: ${parity.available} von ${parity.baseline}`;
}

// The technical names are always shown, because the group is only a reading.
function Tools({ rows }: { rows: Row[] }) {
  return <ul>
    {(Object.keys(groupNames) as Group[]).map(key => {
      const found = rows.filter(row => group(row.name) === key);
      return found.length > 0 && <li key={key}>
        {groupNames[key]}: {found.map((row, index) => <span key={row.name}>{index > 0 && ", "}<bdi>{row.name}</bdi></span>)}
      </li>;
    })}
  </ul>;
}

/** Rows with the same facts, in the order of their first appearance. */
function together<T>(rows: Row[], facts: (row: Row) => T | undefined): { key: string; facts: T; rows: Row[] }[] {
  const found = new Map<string, { key: string; facts: T; rows: Row[] }>();
  for (const row of rows) {
    const value = facts(row);
    if (value === undefined) continue;
    const key = JSON.stringify(value);
    const entry = found.get(key) ?? { key, facts: value, rows: [] };
    entry.rows.push(row);
    found.set(key, entry);
  }
  return [...found.values()];
}

/** Why tools are missing or unchecked, with the exact target if the server named one. */
function Gaps({ rows }: { rows: Row[] }) {
  return <>{together(rows, ({ access }) => access.kind === "unavailable"
    ? { reason: access.reason, node: access.node, feature: access.feature } : undefined)
    .map(({ key, facts: { reason, node, feature }, rows }) => <div key={key}>
      <p>{Object.hasOwn(reasons, reason) ? reasons[reason] : "Unbekannter Grund."}</p>
      {node !== null && <p>Rechner: <bdi>{node}</bdi></p>}
      {feature !== null && <p>Benötigte Funktion: <bdi>{feature}</bdi></p>}
      <Tools rows={rows} />
    </div>)}</>;
}

function Inventory({ view }: { view: View }) {
  const { rows, partial, checked_at } = view;
  const direct = rows.filter(row => row.access.kind === "direct");
  const delegated = together(rows, ({ access }) => access.kind === "delegated" ? access.roles : undefined);
  const owner = rows.filter(row => row.access.kind === "operator_only");
  const missing = rows.filter(row => row.access.kind === "unavailable" && !unchecked(row));
  return <>
    <p>Das meldet der Server jetzt. Es erteilt keine Erlaubnis und verspricht nicht, dass ein Werkzeug funktioniert.
      {" "}Jede Nutzung wird neu geprüft.</p>
    <p>Stand: <time dateTime={checked_at}>
      {new Date(checked_at).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
    </time></p>
    <p>{coverage(view)}</p>
    {partial && <p>Das ist nur ein Teil der Liste.</p>}
    {direct.length > 0 ? <>
      <h4>Als verfügbar gemeldet</h4>
      <Tools rows={direct} />
    </> : !partial && <p>Der Server meldet keine als verfügbar.</p>}
    {delegated.length > 0 && <>
      <h4>Nur über einen Helfer</h4>
      {delegated.map(({ key, facts, rows }) => <div key={key}>
        <p>Helfer: <bdi>{facts.join(", ")}</bdi></p>
        <Tools rows={rows} />
      </div>)}
    </>}
    {owner.length > 0 && <>
      <h4>Nur du selbst, nicht der Assistent</h4>
      <Tools rows={owner} />
    </>}
    {missing.length > 0 && <>
      <h4>Fehlt</h4>
      <Gaps rows={missing} />
    </>}
    <h4>Nicht geprüft</h4>
    <Gaps rows={rows.filter(unchecked)} />
    <p>Ob ein Werkzeug gerade funktionieren würde. Ein Limit, eine offene Freigabe oder ein nicht erreichbarer Rechner
      {" "}kann es noch verhindern.</p>
    <p>Werkzeuge, die es nur durch zusätzliche Konfiguration gibt, etwa MCP-Server, sind nicht Teil des Vergleichs.</p>
  </>;
}

const notices = {
  changed: "Die Werkzeuge haben sich inzwischen geändert. Lade die Liste neu.",
  unavailable: "Die Liste der Werkzeuge ist gerade nicht erreichbar. Über die Werkzeuge sagt das nichts aus.",
  unsupported: "Dieser Server bietet die Liste nicht an.",
};

function Capabilities({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.capabilities;
  const answer = useMemo(() => readCapabilities(data), [data]);
  const wait = busy || session.pending;
  if (answer?.status === "unsupported") return <p role="status">{notices.unsupported}</p>;
  return <>
    <div className="assistant-bar">
      {(Object.keys(surfaces) as Surface[]).map(surface => <button key={surface} disabled={wait}
        aria-pressed={answer?.status === "view" && answer.surface === surface}
        onClick={() => void run({ action: "domain", domain: "capabilities", operation: { op: "show", surface } })}>
        {surfaces[surface]}
      </button>)}
    </div>
    {data !== undefined && !answer && <p role="status">Die Antwort konnte nicht gelesen werden.</p>}
    {answer && (answer.status === "view" ? <Inventory view={answer} /> : <p role="status">{notices[answer.status]}</p>)}
  </>;
}

export const capabilities: Slot = { tab: { label: "Werkzeuge", View: Capabilities } };
