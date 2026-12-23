import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Limits and models of the conversation. The limits are only shown here and
// have their own view. The server previews a change first and the enrolled
// device confirms it. A change without an answer is only sent again when the
// user asks for it, and then unchanged. Names of models are foreign text and
// only ever rendered as text.

type Model = { provider: string; model: string; effort: string | null };
// Null follows the assistant.
type Route = Model | null;
type Disclosure = {
  kind: string; reference: string; purposes: string[]; route: Model | null;
  granted_at: string | null; expires_at: string | null; current: boolean;
};
// Decimal text, because JavaScript would round it. Null is no limit in the
// first and unknown in the other members.
type Row = {
  resource: string; limit: string | null; used: string | null; reserved: string | null; remaining: string | null;
};
type Budget = { resets_at: string | null; currency: string | null; rows: Row[] };
type Change =
  | { kind: "default_purpose"; purpose: string | null }
  | { kind: "restriction"; restriction: string | null }
  | { kind: "working_context"; enabled: boolean }
  | { kind: "worker_route" | "reflection_route"; route: Route }
  | { kind: "tool"; class: string; enabled: boolean }
  | { kind: "revoke_disclosure"; reference: string };
// The bridge gets this back unchanged. Only the shown parts are read.
type Confirm = { raw: Record<string, unknown>; handle: string; change: Change };
type Tool = { class: string; enabled: boolean };
type View = {
  status: "view"; valid_ms: number; writable: boolean; revision: string; default_purpose: string | null;
  restriction: string | null; working_context: string; worker: Route; reflection: Route; choices: Model[];
  disclosures: Disclosure[]; budget: Budget | null;
  /** Null means that the server reports no tools, not that all are off. */
  tools: Tool[] | null;
};
type Review = { status: "review"; valid_ms: number; invalidates: number; confirm: Confirm };
const plain = ["unchanged", "protected", "conflict", "expired", "uncertain", "unavailable"] as const;
type Plain = (typeof plain)[number];
type Answer =
  | View | Review
  | { status: "renewed"; valid_ms: number; confirm: Confirm }
  | { status: "applied"; revision: string; receipt: string; replayed: boolean }
  | { status: "refused"; reason: string }
  | { status: Plain };

const unsupported = "Nicht unterstützt";
const unknown = "unbekannt";

// The server accepts exactly these as a default.
const purposes: Record<string, string> = {
  converse: "Gespräch", explain: "Erklären", explore_idea: "Idee weiterdenken", draft: "Entwurf schreiben",
  plan: "Plan erstellen",
};
const restrictions: Record<string, string> = {
  read_only: "Nur lesen", no_tools: "Keine Werkzeuge", discuss_only: "Nur besprechen",
};
const contexts: Record<string, string> = { not_granted: "Nicht freigegeben", off: "Aus", on: "An" };
const kinds: Record<string, string> = {
  persona: "Persönlichkeit in jeder Nachricht", working_context: "Arbeitskontext", memory: "Erinnerungen",
};
const toolNames: Record<string, string> = {
  status: "Eigene Arbeit ansehen", sessions: "Deine Sitzungen ansehen", web: "Im Web suchen und Webseiten lesen",
  work: "Hintergrundarbeit starten", proposals: "Vorschläge machen",
  host_files: "Mit Dateien auf deinen Rechnern arbeiten",
  host_commands: "Feste Befehle auf deinen Rechnern ausführen",
};
const resources: Record<string, string> = {
  tokens: "Token", wall_seconds: "Arbeitszeit", cost: "Kosten", web_requests: "Webanfragen",
  wakes: "Automatische Starts", concurrency: "Gleichzeitige Aufträge",
};
const reasons: Record<string, string> = {
  choice_not_offered: "Dieses Modell steht nicht in der freigegebenen Auswahl, oder sein Anbieter wurde geändert.",
  not_granted: "Diese Freigabe gibt es nicht mehr.",
  not_supported: "Der Server unterstützt diesen Wert noch nicht.",
};
const outcomes: Record<Plain, string> = {
  unchanged: "Das gilt bereits. Es wurde nichts geändert.",
  protected: "Dieses Gerät darf hier nur lesen. Es wurde nichts geändert.",
  conflict: "Die Einstellungen haben sich auf dem Server geändert. Diese Änderung wurde nicht gespeichert.",
  expired: "Die Zeit für diese Bestätigung ist abgelaufen. Hast du die Änderung vorher schon gesendet, "
    + "prüfe zuerst den aktuellen Stand.",
  uncertain: "Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein.",
  unavailable: "Der Server bietet diese Ansicht gerade nicht an, oder dieses Gerät ist kein Eigentümergerät.",
};

// An unknown word of a newer host is never shown as a known one.
function word(names: Record<string, string>, value: string): string {
  return Object.hasOwn(names, value) ? names[value]! : unsupported;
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
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= max);
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
function digits(value: unknown): string {
  const found = filled(value);
  check(/^(0|[1-9]\d{0,19})$/.test(found));
  return found;
}
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function list<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(read);
}

function readModel(value: unknown): Model {
  const row = fields(value);
  return { provider: filled(row.provider), model: filled(row.model), effort: maybe(row.effort, filled) };
}

function readDisclosure(value: unknown): Disclosure {
  const row = fields(value);
  return {
    kind: filled(row.kind), reference: token(row.reference), purposes: list(row.purposes, 16, filled),
    route: maybe(row.route, readModel), granted_at: maybe(row.granted_at, date),
    expires_at: maybe(row.expires_at, date), current: flag(row.current),
  };
}

function readTool(value: unknown): Tool {
  const row = fields(value);
  return { class: filled(row.class), enabled: flag(row.enabled) };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const found: Row = {
    resource: filled(row.resource), limit: maybe(row.limit, digits), used: maybe(row.used, digits),
    reserved: maybe(row.reserved, digits), remaining: maybe(row.remaining, digits),
  };
  // A remainder of unknown parts would be a guess.
  check(found.remaining === null || (found.limit !== null && found.used !== null && found.reserved !== null));
  return found;
}

function readBudget(value: unknown): Budget {
  const budget = fields(value);
  const rows = list(budget.rows, 16, readRow);
  check(new Set(rows.map(row => row.resource)).size === rows.length);
  return { resets_at: maybe(budget.resets_at, date), currency: maybe(budget.currency, filled), rows };
}

// The bridge repeats the change exactly as the server knows it. A member
// without a value is missing there.
function readChange(value: unknown): Change {
  const change = fields(value);
  switch (change.kind) {
    case "default_purpose": return { kind: "default_purpose", purpose: maybe(change.purpose ?? null, filled) };
    case "restriction": return { kind: "restriction", restriction: maybe(change.restriction ?? null, filled) };
    case "working_context": return { kind: "working_context", enabled: flag(change.enabled) };
    case "tool": return { kind: "tool", class: filled(change.class), enabled: flag(change.enabled) };
    case "worker_route":
    case "reflection_route": {
      const route = fields(change.route);
      check(route.kind === "follow_assistant" || route.kind === "model");
      if (route.kind === "follow_assistant") return { kind: change.kind, route: null };
      const choice = fields(route.choice);
      return { kind: change.kind, route: readModel({ ...choice, effort: choice.effort ?? null }) };
    }
    case "revoke_disclosure": return { kind: "revoke_disclosure", reference: token(change.reference) };
    default: throw Error();
  }
}

function readConfirm(value: unknown): Confirm {
  const raw = fields(value);
  return { raw, handle: token(raw.handle), change: readChange(raw.change) };
}

/** `undefined` means unreadable. This never throws. */
export function readChatSettings(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    switch (answer.status) {
      case "view": {
        const disclosures = list(answer.disclosures, 16, readDisclosure);
        check(new Set(disclosures.map(row => row.reference)).size === disclosures.length);
        return {
          status: "view", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          revision: digits(answer.revision), default_purpose: maybe(answer.default_purpose, filled),
          restriction: maybe(answer.restriction, filled), working_context: filled(answer.working_context),
          worker: maybe(answer.worker, readModel), reflection: maybe(answer.reflection, readModel),
          choices: list(answer.choices, 8, readModel), disclosures, budget: maybe(answer.budget, readBudget),
          tools: maybe(answer.tools ?? null, value => list(value, 7, readTool)),
        };
      }
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), invalidates: count(answer.invalidates, 65_535),
        confirm: readConfirm(answer.confirm),
      };
      case "renewed": return {
        status: "renewed", valid_ms: count(answer.valid_ms, 90_000), confirm: readConfirm(answer.confirm),
      };
      case "applied": return {
        status: "applied", revision: digits(answer.revision), receipt: filled(answer.receipt),
        replayed: flag(answer.replayed),
      };
      case "refused": return { status: "refused", reason: filled(answer.reason) };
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

function useFresh(data: unknown, valid: number | undefined): boolean {
  const [expired, setExpired] = useState<unknown>();
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, valid)));
    return () => window.clearTimeout(timer);
  }, [data, valid]);
  return valid === undefined || (expired !== data && remaining(data, valid) > 0);
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>
    {new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

function modelText(route: Route): string {
  if (route === null) return "Wie die UIA";
  return `${route.provider} / ${route.model}${route.effort === null ? "" : ` · ${route.effort}`}`;
}

/** Works on the text only, so that a large amount keeps every digit. */
function amount(resource: string, value: string | null, currency: string | null): string {
  if (value === null) return unknown;
  if (resource === "wall_seconds") return `${value} s`;
  if (resource !== "cost") return value;
  // Millionths of the currency.
  const padded = value.padStart(7, "0");
  const cents = padded.slice(-6).replace(/0+$/, "").padEnd(2, "0");
  return `${padded.slice(0, -6)},${cents} ${currency ?? "(Währung unbekannt)"}`;
}

function changeText(change: Change): string {
  switch (change.kind) {
    case "default_purpose":
      return `Standardzweck: ${change.purpose === null ? "Automatisch" : word(purposes, change.purpose)}`;
    case "restriction":
      return `Einschränkung: ${change.restriction === null ? "Keine" : word(restrictions, change.restriction)}`;
    case "working_context": return `Arbeitskontext: ${change.enabled ? "An" : "Aus"}`;
    case "tool":
      return `Werkzeug im Gespräch, ${word(toolNames, change.class)}: ${change.enabled ? "An" : "Aus"}`;
    case "worker_route": return `Modell für neu freigegebene Aufträge: ${modelText(change.route)}`;
    case "reflection_route": return `Modell für Reflexion: ${modelText(change.route)}`;
    case "revoke_disclosure": return "Diese dauerhafte Freigabe widerrufen";
  }
}

function Limits({ budget }: { budget: Budget | null }) {
  if (budget === null) return <p>Es sind keine Tageslimits gesetzt, oder sie sind gerade nicht lesbar.</p>;
  return <>
    <p>Die Limits entscheiden nur vor dem Start einer Antwort. Eine laufende Antwort wird nie abgeschnitten.</p>
    <dl className="assistant-facts">
      {budget.rows.map(row => <div key={row.resource}>
        <dt>{word(resources, row.resource)}</dt>
        <dd>{row.limit === null ? "Kein Limit gesetzt"
          : `Limit ${amount(row.resource, row.limit, budget.currency)}`}</dd>
        <dd>Verbraucht: {amount(row.resource, row.used, budget.currency)}</dd>
        <dd>Reserviert: {amount(row.resource, row.reserved, budget.currency)}</dd>
        {row.limit !== null && <dd>Übrig: {amount(row.resource, row.remaining, budget.currency)}</dd>}
      </div>)}
      <div><dt>Nächster Tag</dt><dd>
        {budget.resets_at === null ? unknown : <>ab <Time value={budget.resets_at} /></>}</dd></div>
    </dl>
  </>;
}

type Option = { key: string; label: string; change: Fields };

const same = (a: Route, b: Route) => JSON.stringify(a) === JSON.stringify(b);

function routes(kind: "worker_route" | "reflection_route", choices: Model[]): (Option & { route: Route })[] {
  return [null, ...choices].map(route => ({
    key: JSON.stringify(route), label: modelText(route), route,
    change: {
      kind,
      route: route === null ? { kind: "follow_assistant" } : {
        kind: "model",
        choice: {
          provider: route.provider, model: route.model, ...(route.effort === null ? {} : { effort: route.effort }),
        },
      },
    },
  }));
}

/** One setting. A choice only asks the server for a preview. */
function Setting({ label, value, options, note, disabled, onPick }: {
  label: string; value: string; options: Option[]; note?: string; disabled: boolean; onPick: (change: Fields) => void;
}) {
  const [picked, setPicked] = useState("");
  const option = options.find(item => item.key === picked);
  return <div>
    <dt>{label}</dt>
    <dd><bdi>{value}</bdi></dd>
    {note && <dd>{note}</dd>}
    {options.length > 0 && <dd>
      <label>Ändern in <select value={option ? picked : ""} disabled={disabled}
        onChange={event => setPicked(event.currentTarget.value)}>
        <option value="">Bitte wählen</option>
        {options.map(item => <option key={item.key} value={item.key}>{item.label}</option>)}
      </select></label>
      <button disabled={disabled || !option} onClick={() => option && onPick(option.change)}>Prüfen</button>
    </dd>}
  </div>;
}

function Settings({ view, policy, disabled, onPick }: {
  view: View; policy: boolean; disabled: boolean; onPick: (change: Fields) => void;
}) {
  const offer = (options: Option[]) => view.writable ? options : [];
  const pick = { disabled, onPick };
  const words = (kind: string, member: string, none: string, names: Record<string, string>, current: string | null) =>
    offer([
      ...(current === null ? [] : [{ key: "none", label: none, change: { kind } }]),
      ...Object.entries(names).filter(([key]) => key !== current)
        .map(([key, label]) => ({ key: `=${key}`, label, change: { kind, [member]: key } })),
    ]);
  const other = view.working_context === "on" ? false : view.working_context === "off" ? true : undefined;
  return <>
    <h4>Tageslimits</h4>
    <Limits budget={view.budget} />
    {policy && <p>Die Limits änderst du auf dieser Seite unter den Regeln für Hintergrundarbeit.</p>}
    <h4>Modelle und Vorgaben</h4>
    <dl className="assistant-facts">
      <Setting label="Modell für neu freigegebene Aufträge" value={modelText(view.worker)} {...pick}
        note="Bereits freigegebene Aufträge behalten ihr Modell."
        options={offer(routes("worker_route", view.choices).filter(item => !same(item.route, view.worker)))} />
      <Setting label="Modell für Reflexion" value={modelText(view.reflection)} {...pick}
        options={offer(routes("reflection_route", view.choices).filter(item => !same(item.route, view.reflection)))} />
      <Setting label="Standardzweck" {...pick}
        value={view.default_purpose === null ? "Automatisch" : word(purposes, view.default_purpose)}
        options={words("default_purpose", "purpose", "Automatisch", purposes, view.default_purpose)} />
      <Setting label="Einschränkung" {...pick}
        value={view.restriction === null ? "Keine" : word(restrictions, view.restriction)}
        options={words("restriction", "restriction", "Keine", restrictions, view.restriction)} />
      <Setting label="Arbeitskontext" value={word(contexts, view.working_context)} {...pick}
        options={offer(other === undefined ? [] : [{
          key: "switch", label: other ? "An" : "Aus", change: { kind: "working_context", enabled: other },
        }])} />
    </dl>
    <h4>Werkzeuge im Gespräch</h4>
    <p>{view.tools === null ? "Der Server meldet nicht, welche Werkzeuge an sind."
      : "Was an ist, darf der Assistent in seinen Antworten nutzen, bis du es ausschaltest. "
        + "Die Rechte jedes Geräts gelten weiterhin."}</p>
    {view.tools !== null && <dl className="assistant-facts">
      {view.tools.map(tool => <Setting key={tool.class} label={word(toolNames, tool.class)}
        value={tool.enabled ? "An" : "Aus"} {...pick}
        options={offer([{
          key: "switch", label: tool.enabled ? "Aus" : "An",
          change: { kind: "tool", class: tool.class, enabled: !tool.enabled },
        }])} />)}
    </dl>}
    <h4>Dauerhafte Freigaben</h4>
    {view.disclosures.length === 0 && <p>Keine dauerhaften Freigaben</p>}
    {view.disclosures.map(row => <article key={row.reference}>
      <h5>{word(kinds, row.kind)}{!row.current && " · Nicht in Gebrauch"}</h5>
      <dl className="assistant-facts">
        {row.purposes.length > 0 && <div><dt>Zweck</dt><dd>
          {row.purposes.map(purpose => word(purposes, purpose)).join(", ")}</dd></div>}
        <div><dt>Modell</dt><dd>{row.route === null ? unknown : <bdi>{modelText(row.route)}</bdi>}</dd></div>
        <div><dt>Freigegeben am</dt><dd>
          {row.granted_at === null ? unknown : <Time value={row.granted_at} />}</dd></div>
        <div><dt>Gültig bis</dt><dd>
          {row.expires_at === null ? "bis zum Widerruf" : <Time value={row.expires_at} />}</dd></div>
      </dl>
      {view.writable && <button disabled={disabled}
        onClick={() => onPick({ kind: "revoke_disclosure", reference: row.reference })}>Widerrufen</button>}
    </article>)}
    {!view.writable && <p>Dieses Gerät darf hier nur lesen. Für eine Änderung braucht es das Recht, ein freigegebenes
      Modell auszuwählen. Der Eigentümer gibt es auf dem Server frei.</p>}
  </>;
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.chat_settings;
  const answer = useMemo(() => readChatSettings(data), [data]);
  const fresh = useFresh(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  const [reviewed, setReviewed] = useState<{ data: unknown; review: Review }>();
  if (answer?.status === "review" && reviewed?.data !== data) setReviewed({ data, review: answer });
  const inTime = useFresh(reviewed?.data, reviewed?.review.valid_ms);
  // This belongs to exactly one answer and ends with it.
  const [sent, setSent] = useState<unknown>();
  // Only the first result of a sent confirmation tells what became of it. Later
  // background reads change the notice.
  const [result, setResult] = useState<{ data: unknown; refused: boolean }>();
  if (sent !== undefined && sent === data && !busy && result?.data !== data) {
    setResult({ data, refused: state.notice === "review" });
  }
  const refused = result?.data === data && result?.refused === true;
  const disabled = busy || session.pending;

  function send(operation: Fields, code?: string) {
    void run({ action: "domain", domain: "chat_settings", operation }, code);
  }
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={disabled} onClick={() => send({ op: "show" })}>{label}</button>
  </div>;

  if (data === undefined) return load("Limits und Modelle anzeigen");

  /** Without a confirmed answer only the user can send the same change again. */
  function unconfirmed(notSent: boolean) {
    const confirm = reviewed?.review.confirm;
    return <>
      <p role="alert">{!notSent ? outcomes.uncertain
        : "Der Code wurde nicht angenommen. Bei diesem Versuch wurde nichts gesendet."
          + (answer?.status === "renewed"
            ? " Hast du die Änderung vorher schon gesendet, prüfe zuerst den aktuellen Stand." : "")}</p>
      {confirm && inTime && <>
        <p>Du kannst genau dieselbe Änderung mit einem neuen Code noch einmal bestätigen. Der Server speichert sie nur
          einmal.</p>
        <button disabled={disabled}
          onClick={() => send({ op: "renew", confirm: confirm.raw })}>Dieselbe Änderung erneut bestätigen</button>
      </>}
      {load("Aktuellen Stand prüfen")}
    </>;
  }
  if (sent === data) return busy && result?.data !== data
    ? <p role="status">Die Änderung wird gespeichert …</p> : unconfirmed(refused);

  /** The code form belongs to the change above it. */
  function confirmation(review: Review, confirm: Confirm) {
    const { change } = confirm;
    return <div role="group" aria-label="Änderung bestätigen">
      <h4>Vorschau</h4>
      <p><bdi>{changeText(change)}</bdi></p>
      {change.kind === "worker_route" && <p>Bereits freigegebene Aufträge behalten ihr Modell.</p>}
      {change.kind === "reflection_route" && <p>Der gewählte Anbieter erhält dann die Nachrichten, die für die
        Reflexion verwendet werden.</p>}
      {change.kind === "revoke_disclosure" && <p>Die Freigabe endet für alle späteren Nachrichten. Eine zeitlich
        begrenzte Freigabe mit /persona ist davon getrennt.</p>}
      {review.invalidates > 0 && <p>Freigaben, die mit dieser Änderung enden: {review.invalidates}</p>}
      <p>Prüfsumme <code>{confirm.handle}</code></p>
      <CodeForm review={confirm.handle} host={session.host} label="Speichern" disabled={disabled}
        onCode={code => {
          // One confirmation per answer, whatever becomes of it.
          setSent(data);
          send({ op: "apply", confirm: confirm.raw }, code);
        }} />
    </div>;
  }

  function body(shown: Answer): ReactNode {
    switch (shown.status) {
      case "view": return <>
        {!fresh && <p role="status">Dieser Stand ist nicht mehr aktuell. Lade ihn vor einer Änderung neu.</p>}
        <Settings key={shown.revision} view={shown} disabled={disabled || !fresh}
          policy={session.domains?.includes("policy") === true}
          onPick={change => send({ op: "preview", expected: shown.revision, change })} />
        {load("Neu laden")}
      </>;
      case "review": return !fresh ? <>
        <p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gespeichert.</p>
        {load("Neu laden")}
      </> : <>
        {confirmation(shown, shown.confirm)}
        {load("Abbrechen")}
      </>;
      case "renewed": return fresh && reviewed?.review.confirm.handle === shown.confirm.handle ? <>
        <p>Das ist genau dieselbe Änderung wie zuvor. Der Server speichert sie nur einmal.</p>
        {confirmation(reviewed.review, shown.confirm)}
        {load("Aktuellen Stand prüfen")}
      </> : <>
        <p role="status">{outcomes.expired}</p>
        {load("Neu laden")}
      </>;
      case "applied": return <>
        <p role="status">{shown.replayed ? "Diese Änderung war bereits gespeichert" : "Die Änderung ist gespeichert"}
          {" "}als Revision {shown.revision}.</p>
        <p>Beleg <code>{shown.receipt}</code></p>
        {load("Neu laden")}
      </>;
      case "refused": return <>
        <p role="alert">{word(reasons, shown.reason)} Es wurde nichts gespeichert.</p>
        {load("Neu laden")}
      </>;
      case "uncertain": return unconfirmed(false);
      default: return <>
        <p role="status">{outcomes[shown.status]}</p>
        {load("Neu laden")}
      </>;
    }
  }

  if (!answer) return <>
    <p role="alert">Die Antwort konnte nicht gelesen werden.</p>
    {load("Neu laden")}
  </>;
  return <>{body(answer)}</>;
}

// A choice for one assistant never reaches another one.
function ChatSettings(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const chatSettings: Slot = { section: { label: "Limits und Modelle", View: ChatSettings } };
