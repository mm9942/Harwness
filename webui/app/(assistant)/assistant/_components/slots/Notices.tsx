import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Reminders, results and proposals. Titles, texts and web sources are foreign
// text and only ever rendered as text. `id`, `revision`, `review` and `next`
// belong to the host: never parse or show them. The unread chat is counted
// separately, and nothing here moves its read position.

type Source = { kind: string; name?: string; url?: string };
type Row = {
  id: string; revision: string; kind: string; created_at: string; due_at?: string; expires_at?: string;
  acknowledged_at?: string; protected: boolean; title?: string; text?: string; source?: Source;
};
type Page = {
  status: "notices"; unread_only: boolean; older: boolean; rows: Row[]; next: string | null;
  unread: number | null; review: string; checked_at: string; valid_ms: number;
};
type Outcome =
  | { status: "acknowledged"; id: string; acknowledged_at: string; replay: boolean }
  // Without an id the release or the list has changed, not one notice.
  | { status: "conflict"; id?: string; gone: boolean }
  | { status: "protected" | "uncertain"; id: string };
type Failed = { status: "denied" | "unsupported" | "offline" | "busy" };
type Answer = Page | Outcome | Failed;

const unsupported = "Nicht unterstützt";
const unreadable = "Die Antwort konnte nicht gelesen werden.";
const attempts = 4;

const kinds: Record<string, string> = {
  reminder: "Erinnerung", research: "Recherche", outreach: "Nachricht", watch: "Beobachtung",
  briefing: "Überblick", proposal: "Vorschlag", work: "Arbeit", approval: "Freigabe", security: "Sicherheit",
};
const sources: Record<string, string> = {
  schedule: "Termin", watch: "Beobachtung", proposal: "Vorschlag", incident: "Vorfall", work: "Arbeit",
  approval: "Freigabe", message: "Nachricht", web: "Web",
};
const failures = {
  denied: "Hinweise sind für dieses Gerät nicht freigegeben. Der Eigentümer gibt sie auf dem Server frei mit: harw uia outreach share --notices --access read",
  unsupported: "Der Dienst unterstützt keine Hinweise.",
  offline: "Die Hinweise sind gerade nicht erreichbar.",
  busy: "Der Server bearbeitet noch eine Anfrage.",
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
function count(value: unknown): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0);
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
// The host sends a revision as text, because JavaScript would round it.
function digits(value: unknown): string {
  const found = filled(value);
  check(/^[1-9]\d{0,19}$/.test(found));
  return found;
}
// An absent value stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | undefined {
  return value === undefined ? undefined : read(value);
}

function readSource(value: unknown): Source {
  const source = fields(value);
  const kind = filled(source.kind);
  return kind === "web" ? { kind, name: filled(source.name), url: filled(source.url) } : { kind };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const found: Row = {
    id: filled(row.id), revision: digits(row.revision), kind: filled(row.kind), created_at: date(row.created_at),
    due_at: maybe(row.due_at, date), expires_at: maybe(row.expires_at, date),
    acknowledged_at: maybe(row.acknowledged_at, date), protected: flag(row.protected),
    title: maybe(row.title, filled), text: maybe(row.text, filled), source: maybe(row.source, readSource),
  };
  check(found.protected
    ? found.title === undefined && found.text === undefined && found.source === undefined
    : found.text !== undefined);
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readNotices(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const { status } = answer;
    switch (status) {
      case "denied":
      case "unsupported":
      case "offline":
      case "busy":
        return { status };
      case "protected":
      case "uncertain":
        return { status, id: filled(answer.id) };
      case "conflict":
        return answer.id === undefined ? { status, gone: false }
          : { status, id: filled(answer.id), gone: flag(answer.gone) };
      case "acknowledged":
        return {
          status, id: filled(answer.id), acknowledged_at: date(answer.acknowledged_at), replay: flag(answer.replay),
        };
      case "notices": {
        check(Array.isArray(answer.rows) && answer.rows.length <= 20);
        const rows = answer.rows.map(readRow);
        check(new Set(rows.map(row => row.id)).size === rows.length);
        const only = flag(answer.unread_only);
        check(!only || rows.every(row => !row.protected && row.acknowledged_at === undefined));
        const valid = count(answer.valid_ms);
        check(valid <= 90_000);
        return {
          status, unread_only: only, older: flag(answer.older), rows,
          next: answer.next === null ? null : filled(answer.next),
          unread: answer.unread === null ? null : count(answer.unread),
          review: digits(answer.review), checked_at: date(answer.checked_at), valid_ms: valid,
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** The address is foreign. Only a plain web address without user information becomes a link. */
export function noticeLink(url: string): string | undefined {
  try {
    const found = new URL(url);
    return (found.protocol === "https:" || found.protocol === "http:") && !found.username && !found.password
      ? found.href : undefined;
  } catch {
    return undefined;
  }
}

/** Only a complete answer without unread notices may read as an empty list. */
function emptyText(page: Page): string {
  if (page.older || page.next !== null || page.unread !== 0) {
    return "Keine Hinweise angezeigt. Die Liste ist unvollständig.";
  }
  return page.unread_only ? "Keine ungelesenen Hinweise." : "Keine Hinweise.";
}

function outcomeOf(answer: Answer | undefined): Outcome | undefined {
  switch (answer?.status) {
    case "acknowledged":
    case "conflict":
    case "protected":
    case "uncertain":
      return answer;
    default: return undefined;
  }
}

function outcomeText(outcome: Outcome): string {
  switch (outcome.status) {
    case "acknowledged": return outcome.replay
      ? "Bereits als gelesen markiert." : "Auf allen eigenen Geräten als gelesen markiert.";
    case "conflict":
      if (outcome.id === undefined) return "Die Liste hat sich geändert und beginnt wieder mit den neuesten Hinweisen.";
      return outcome.gone ? "Diesen Hinweis gibt es nicht mehr." : "Der Hinweis wurde geändert.";
    case "protected": return "Geschützt · Die Freigabe der Quelle gilt nicht mehr.";
    case "uncertain": return "Nicht bestätigt. Erst eine neu gelesene Liste zeigt, ob der Hinweis als gelesen gilt.";
  }
}

// The header is always mounted and sees each answer first. A view opened later
// must not restart the clock of that answer.
const seen = new WeakMap<object, number>();

function remaining(data: unknown, answer: Answer | undefined): number {
  if (answer?.status !== "notices" || typeof data !== "object" || data === null) return 0;
  const now = performance.now();
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return answer.valid_ms - (now - since);
}

function useNotices(data: unknown): { answer: Answer | undefined; fresh: boolean } {
  const answer = useMemo(() => readNotices(data), [data]);
  const [expired, setExpired] = useState<unknown>();
  const fresh = expired !== data && remaining(data, answer) > 0;
  useEffect(() => {
    if (answer?.status !== "notices") return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, answer)));
    return () => window.clearTimeout(timer);
  }, [data, answer]);
  return { answer, fresh };
}

function readPage(run: SlotProps["run"], unread: boolean, further?: { after: string; review: string }) {
  void run({ action: "domain", domain: "notices", operation: { op: "page", unread, ...further } });
}

// `run` silently drops a call while another one is active, and other parts of
// the page also read on their own. So only a new answer ends this read, and it
// gives up after a few attempts.
function useFirstPage(wanted: boolean, data: unknown, unread: boolean, delay: number, run: SlotProps["run"]) {
  const asked = useRef<{ data: unknown; tries: number }>({ data: undefined, tries: 0 });
  useEffect(() => {
    const tries = asked.current.data === data ? asked.current.tries : 0;
    if (!wanted || tries >= attempts) return;
    const timer = window.setTimeout(() => {
      asked.current = { data, tries: tries + 1 };
      readPage(run, unread);
    }, delay);
    return () => window.clearTimeout(timer);
  }, [wanted, data, unread, delay, run]);
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function NoticeBadge({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const data = state.domains?.notices;
  const { answer, fresh } = useNotices(data);
  // Once per visit. A sent message drops the answer, but starts no new read.
  const [answered, setAnswered] = useState(false);
  if (data !== undefined && !answered) setAnswered(true);
  // Every read of this kind closes these views, here and in the bridge.
  const open = !!(state.notebook || state.management || state.setup || state.incidents);
  const wait = busy || session.pending || open || !!(state.settings || state.lifecycle || state.cycle);
  useFirstPage(!wait && !answered && data === undefined, data, true, 300, run);
  if (answer?.status === "unsupported") return null;
  if (answer?.status === "notices" && fresh) {
    if (answer.unread === null) return <span>Anzahl ungelesener Hinweise unbekannt</span>;
    return <span>{answer.unread === 1 ? "1 ungelesener Hinweis" : answer.unread + " ungelesene Hinweise"}</span>;
  }
  return <>
    <span>Hinweise nicht geprüft</span>
    {!open && <button disabled={busy} onClick={() => readPage(run, true)}>Hinweise prüfen</button>}
  </>;
}

function Origin({ source }: { source: Source }) {
  const link = source.url === undefined ? undefined : noticeLink(source.url);
  return <>
    {word(sources, source.kind)}
    {source.name !== undefined && <> · <bdi>{source.name}</bdi></>}
    {source.url !== undefined && <> · <bdi>{source.url}</bdi></>}
    {link !== undefined && <> · <a href={link} target="_blank" rel="noopener noreferrer">Link öffnen</a></>}
  </>;
}

function Facts({ row, checked }: { row: Row; checked: string }) {
  if (row.protected) return <>
    <h3>{word(kinds, row.kind)}</h3>
    <p><Time value={row.created_at} /></p>
    <p>Geschützt · Die Freigabe der Quelle gilt nicht mehr.</p>
  </>;
  const expired = row.expires_at !== undefined && Date.parse(row.expires_at) <= Date.parse(checked);
  return <>
    <h3>{row.title === undefined ? word(kinds, row.kind) : <bdi>{row.title}</bdi>}</h3>
    <dl className="assistant-facts">
      <div><dt>Art</dt><dd>{word(kinds, row.kind)}</dd></div>
      <div><dt>Eingegangen</dt><dd><Time value={row.created_at} /></dd></div>
      <div><dt>Status</dt><dd>
        {row.acknowledged_at === undefined ? "Neu" : <>Gelesen <Time value={row.acknowledged_at} /></>}
      </dd></div>
      {row.due_at !== undefined && <div><dt>Fällig</dt><dd><Time value={row.due_at} /></dd></div>}
      {row.expires_at !== undefined && <div><dt>Gültig bis</dt><dd>
        {expired ? "Abgelaufen" : <Time value={row.expires_at} />}
      </dd></div>}
      {row.source && <div><dt>Quelle</dt><dd><Origin source={row.source} /></dd></div>}
    </dl>
    <pre className="assistant-note-body"><bdi>{row.text}</bdi></pre>
  </>;
}

function NoticesView({ state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.notices;
  const { answer, fresh } = useNotices(data);
  // The last page, kept behind the answer to an acknowledgement with its own clock.
  const [kept, setKept] = useState<unknown>(() => answer?.status === "notices" ? data : undefined);
  if (answer?.status === "notices" && kept !== data) setKept(data);
  const last = useNotices(kept);
  const page = last.fresh && last.answer?.status === "notices" ? last.answer : undefined;
  const [unread, setUnread] = useState(() => page?.unread_only ?? true);
  // An answer of an earlier visit to this view is read again, but not told again.
  const [initial] = useState<{ data: unknown } | undefined>(() => fresh ? undefined : { data });
  const [told, setTold] = useState<{ data: unknown; text?: string }>({ data });
  const outcome = outcomeOf(answer);
  if (outcome && told.data !== data) setTold({ data, text: outcomeText(outcome) });
  const wanted = data === undefined || outcome !== undefined || initial?.data === data;
  useFirstPage(!busy && wanted, data, unread, 0, run);

  function load(next: boolean, further?: { after: string; review: string }) {
    setUnread(next);
    setTold({ data });
    readPage(run, next, further);
  }
  const failure = answer?.status === "denied" || answer?.status === "unsupported"
    || answer?.status === "offline" || answer?.status === "busy" ? answer.status : undefined;
  const withdrawn = failure === "denied" || failure === "unsupported";
  const listed = !withdrawn && page?.unread_only === unread ? page : undefined;
  const outdated = !busy && !failure && !listed && kept !== undefined && !last.fresh;
  // The row still shows its state from before this answer.
  const settled = outcome?.id;
  return <section className="assistant-details">
    <h2>Erinnerungen und Ergebnisse</h2>
    <div className="assistant-bar">
      <button disabled={busy} aria-pressed={unread} onClick={() => load(true)}>Nur ungelesene</button>
      <button disabled={busy} aria-pressed={!unread} onClick={() => load(false)}>Alle anzeigen</button>
      <button disabled={busy} onClick={() => load(unread)}>Aktualisieren</button>
    </div>
    {told.text !== undefined && <p role="status">{told.text}</p>}
    {busy && !listed && <p role="status">Hinweise werden geprüft …</p>}
    {data === undefined && !busy && !listed && <p role="status">Hinweise nicht geprüft</p>}
    {data !== undefined && !answer && <p role="alert">{unreadable}</p>}
    {failure && <p role="status">{failures[failure]}</p>}
    {outdated && <p role="status">Der Stand ist nicht mehr aktuell. Rufe ihn erneut ab.</p>}
    {listed && <>
      <p>{listed.unread === null ? "Anzahl ungelesener Hinweise unbekannt" : "Ungelesen: " + listed.unread}</p>
      {listed.rows.length === 0 && <p>{emptyText(listed)}</p>}
      {listed.rows.map(row => <article key={row.id}>
        <Facts row={row} checked={listed.checked_at} />
        {!row.protected && row.acknowledged_at === undefined && row.id !== settled && <button disabled={busy}
          onClick={() => {
            setTold({ data });
            void run({
              action: "domain", domain: "notices",
              operation: { op: "acknowledge", id: row.id, revision: row.revision, review: listed.review },
            });
          }}>Als gelesen markieren</button>}
      </article>)}
      {listed.next !== null && <button disabled={busy}
        onClick={() => load(unread, { after: listed.next!, review: listed.review })}>Ältere</button>}
    </>}
  </section>;
}

export const notices: Slot = { header: NoticeBadge, tab: { label: "Hinweise", View: NoticesView } };
