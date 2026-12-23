// Typed data contract of the registered assistant.client operation.
// Proofs, actual SDK cursors, authorization scopes and host pins stay in Rust.

export type Action =
  | { action: "login" | "resume" | "summary" | "logout" | "discover" | "refresh" | "reconnect" }
  | { action: "session_context" }
  | { action: "endpoints" | "invite_endpoint" | "close_endpoints" }
  | { action: "endpoint"; target: string; operation: import("./diagnostics").Operation }
  | { action: "select"; choice: string }
  | { action: "history"; before?: string }
  | { action: "history_part"; cursor: string }
  | { action: "mark_read"; head: string }
  | { action: "send"; text: string; head: string; recover?: boolean; facts?: string[]; purpose?: string; restriction?: string; files?: string[] }
  | { action: "receipt"; restart: boolean }
  | { action: "settings" | "persona" | "activity" | "export_source" | "preview_cycle" }
  | { action: "lifecycle" | "assigned_incidents" }
  | { action: "setup"; recheck?: string }
  | { action: "original_question"; review: string }
  | { action: "manage"; operation: import("./assistantManagement").ManagementCommand }
  | { action: "notebook"; operation: import("./assistantNotebook").NotebookCommand }
  | { action: "domain"; domain: string; operation: unknown }
  | { action: "apply_lifecycle"; review: string }
  | { action: "apply_settings"; review: string; choice: number }
  | { action: "watch"; kind: ActivityKind; document: string }
  | { action: "start_cycle"; review: string };

export type ActivityKind = "cycle" | "work_driver";
export type View = {
  name: string;
  instance: string;
  description: string | null;
  revision: string;
  availability: "available" | "offline" | "connecting";
  capabilities: string[];
  unread: number | null;
  initials?: string;
  inbox_supported?: boolean;
  avatar_png?: number[] | null;
  grant_ms?: number;
  grant_expires_at?: string;
  // Only present for a grant without an end. The host still checks every use.
  grant_until_revoked?: true;
};
export type Entry = { choice: string; view: View };
export type Message = {
  id: string;
  text: string;
  role: "user" | "assistant";
  opening: boolean;
  recorded_at?: string | null;
  truncated: boolean;
  more: string | null;
  // Null is unknown, which does not mean that no tool was used.
  tools?: UsedTool[] | null;
};
export type UsedTool = { tool: string; outcome: string };
const usedTools: Record<string, string> = {
  peer: "anderer Assistent", investigation: "Diagnose", status: "eigene Arbeit", sessions: "Sitzungen",
  web: "Webseite", work: "Hintergrundarbeit", proposals: "Vorschlag",
};
export function usedTool({ tool, outcome }: UsedTool) {
  const name = Object.hasOwn(usedTools, tool) ? usedTools[tool] : "unbekannt";
  return name + (outcome === "done" ? "" : outcome === "refused" ? " (abgelehnt)" : " (Ausgang unbekannt)");
}
// Without a thread this is the main conversation.
export type History = { messages: Message[]; older: string | null; head: string; thread?: string | null };
// The first row is the main conversation. It has neither an ID nor a name.
export type Thread = {
  thread: string | null; name: string | null;
  // Null is unknown.
  created_at: string | null;
  archived: boolean; pending: boolean;
};
export type ThreadChange =
  | { kind: "create"; name: string }
  | { kind: "rename"; thread: string; name: string }
  | { kind: "archive" | "restore"; thread: string };
export type Threads = {
  writable: boolean; current: string | null; rows: Thread[]; outcome?: string;
  review?: { review: string; valid_ms: number; change: ThreadChange };
};
export type ProjectState = "isolated" | "locked" | "deleting" | "deleted" | "unavailable" | "unknown";
// A project with its own memory. The settings are known exactly while it is isolated.
export type Project = {
  project: string; thread: string; label: string; state: ProjectState;
  settings: { read_general: boolean; read_projects: boolean } | null;
  pending: boolean;
};
// `known` is false until the host has answered. `rows` null is unknown, never an empty list.
export type Projects = {
  known: boolean; writable: boolean; rows: Project[] | null;
  // A project that is no longer listed still has an open receipt.
  orphaned: boolean; outcome?: string;
};
export type Model = { model: string; provider: string; effort?: string };
export type Settings = {
  current: Model | null;
  choices: { value: Model; review: string }[];
};
// Without a reported work state `work` is null, never active or paused.
export type Lifecycle = {
  paused: boolean;
  review: string;
  work: { paused: boolean; review: string } | null;
};
export type Cycle = {
  id: string;
  review: string;
  document: string;
  digest: string;
  due_at: string;
  expires_at: string;
  token_budget: string;
  read_targets: number;
  checks: number;
};
export type Activity = {
  id: string;
  kind: ActivityKind;
  revision: string;
  state: string;
  updated_at: string;
  attempt?: string;
  result?: { verified: number; owner_acceptance: boolean; attempt: string; sequence: string };
};

// What the host applied to one reply.
export type Turn = { purposes: string[]; restriction: string | null };

export type Failure =
  | "login_required" | "expired" | "signed_out" | "cleanup_failed" | "withdrawn" | "changed"
  | "unsupported" | "invalid" | "offline" | "unknown" | "busy" | "restart"
  | "refresh" | "review" | "page_expired" | "recovery";

export type Session = {
  csrf: string;
  selection: string | null;
  expires_in: number;
  host: string;
  view: View | null;
  pending: boolean;
  // An open receipt in any conversation, also in one that is not on display.
  waiting?: boolean;
  restored?: boolean;
  context_only?: boolean;
  exportable: boolean;
  watching: boolean;
  inbox_alert_ms?: number | null;
  permissions_supported?: boolean;
  domains?: string[];
};

export type Summary = { name: string | null; unread: number | null; valid_ms: number };

// A summary is never a session: every session reader sees `unsupported`.
// Only the navigation reads `summary`.
export type Reply =
  | (Session & { state: "ok"; data: unknown })
  | { state: Failure; csrf?: string; selection?: string | null; pending?: boolean; summary?: Summary; offline_copy?: unknown };

export function isToken(value: unknown): value is string {
  return typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
}

function png(value: unknown): value is number[] {
  return Array.isArray(value) && value.length >= 58 && value.length <= 64 * 1024
    && value.every(n => Number.isInteger(n) && n >= 0 && n <= 255)
    && [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82].every((n, i) => value[i] === n)
    && [0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130].every((n, i) => value[value.length - 12 + i] === n);
}

export function avatar(view: View): string | undefined {
  if (!view.inbox_supported || !view.capabilities.includes("read_conversation") || !png(view.avatar_png)) return;
  let binary = "";
  for (const byte of view.avatar_png) binary += String.fromCharCode(byte);
  return "data:image/png;base64," + btoa(binary);
}

function isView(value: unknown): value is View {
  const view = value as Partial<View> | null;
  return !!view && typeof view.name === "string" && !!view.name
    && typeof view.instance === "string" && !!view.instance
    && typeof view.revision === "string"
    && (view.description === null || typeof view.description === "string")
    && ["available", "offline", "connecting"].includes(view.availability ?? "")
    && Array.isArray(view.capabilities) && view.capabilities.includes("discover")
    && view.capabilities.every(c => typeof c === "string")
    && new Set(view.capabilities).size === view.capabilities.length
    && ((view.grant_ms === undefined && view.grant_expires_at === undefined && view.grant_until_revoked === undefined)
      || (typeof view.grant_ms === "number" && Number.isSafeInteger(view.grant_ms)
        && view.grant_ms >= 0 && typeof view.grant_expires_at === "string"
        && (view.grant_until_revoked === undefined || view.grant_until_revoked === true)
        && Number.isFinite(Date.parse(view.grant_expires_at))))
    && (view.initials === undefined || (typeof view.initials === "string" && Array.from(view.initials).length <= 2))
    && (view.unread === null || (view.capabilities.includes("read_conversation")
      && typeof view.unread === "number" && Number.isInteger(view.unread) && view.unread >= 0))
    && (view.avatar_png == null || (view.inbox_supported === true
      && view.capabilities.includes("read_conversation") && png(view.avatar_png)));
}

function readSummary(value: unknown): Reply {
  const { name, unread, valid_ms } = value as Summary;
  if ((name !== null && (typeof name !== "string" || !name))
    || (unread !== null && (name === null || !Number.isSafeInteger(unread) || unread < 0))
    || !Number.isSafeInteger(valid_ms) || valid_ms < 0 || valid_ms > 900_000) {
    return { state: "unsupported" };
  }
  return { state: "unsupported", summary: { name, unread, valid_ms } };
}

export function readReply(value: unknown): Reply {
  const result = value as Reply | undefined;
  if (!result || typeof result.state !== "string") return { state: "unsupported" };
  if ((result.state as string) === "summary") return readSummary(value);
  if (result.state !== "ok") {
    const allowed = ["login_required", "expired", "signed_out", "cleanup_failed", "withdrawn", "changed",
      "unsupported", "invalid", "offline", "unknown", "busy", "restart", "refresh",
      "review", "page_expired", "recovery"];
    return allowed.includes(result.state) && result.summary === undefined ? result : { state: "unsupported" };
  }
  if (!isToken(result.csrf) || !Number.isInteger(result.expires_in) || result.expires_in < 0
    || result.expires_in > 900 || typeof result.host !== "string"
    || typeof result.pending !== "boolean" || typeof result.watching !== "boolean"
    || typeof result.exportable !== "boolean"
    || (result.inbox_alert_ms != null && (!Number.isInteger(result.inbox_alert_ms)
      || result.inbox_alert_ms <= 0 || result.inbox_alert_ms > 30_000 || !result.view?.inbox_supported
      || !result.view.unread || !result.permissions_supported))
    || (result.context_only !== undefined && typeof result.context_only !== "boolean")
    || (result.context_only && (result.selection !== null || result.view !== null || result.pending
      || result.watching || result.exportable || result.permissions_supported || result.expires_in > 600))
    || (result.restored !== undefined && typeof result.restored !== "boolean")
    || (result.restored && (!result.pending || result.exportable || !result.selection || !result.permissions_supported))
    || (result.domains !== undefined && (!Array.isArray(result.domains) || !result.selection || !result.permissions_supported
      || result.domains.some(name => typeof name !== "string")))
    || (result.permissions_supported === true) !== (result.view?.grant_ms !== undefined)
    || (result.selection === null ? result.view !== null : !isToken(result.selection) || !isView(result.view))) {
    return { state: "unsupported" };
  }
  return result;
}

// Mirrors harw_protocol::uia::MAX_PROFILE_ASSISTANTS across the complete cursor walk.
const maxAssistants = 64;

export function directory(data: unknown): Entry[] {
  const rows = (data as { items: Entry[] }).items;
  if (!Array.isArray(rows) || rows.length > maxAssistants || rows.some(row => !isToken(row.choice) || !isView(row.view)
      || row.view.avatar_png != null || row.view.unread != null || row.view.grant_ms !== undefined || row.view.capabilities.length !== 1)
    || new Set(rows.map(row => row.view.instance)).size !== rows.length
    || new Set(rows.map(row => row.choice)).size !== rows.length) throw Error();
  return rows;
}

// It only describes a delivery that is already certain. An unreadable report
// is left out and never throws. Unknown words stay as the host sent them.
export function readTurn(value: unknown): Turn | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const { purposes, restriction } = value as Partial<Turn>;
  if (!Array.isArray(purposes) || purposes.length < 1 || purposes.length > 4
    || purposes.some(word => typeof word !== "string")
    || (restriction != null && typeof restriction !== "string")) return undefined;
  return { purposes, restriction: restriction ?? null };
}

// An older gateway omits the work state.
export function readLifecycle(data: unknown): Lifecycle {
  const { paused, review, work } = data as Lifecycle;
  if (typeof paused !== "boolean" || !isToken(review)
    || (work != null && (typeof work.paused !== "boolean" || !isToken(work.review)
      || work.review === review))) throw Error();
  return { paused, review, work: work ? { paused: work.paused, review: work.review } : null };
}

function recorded(value: unknown): boolean {
  // Retain every stored digit in the original spelling, including submillisecond precision.
  return value == null || (typeof value === "string"
    && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z$/.test(value)
    && Number.isFinite(Date.parse(value)));
}

// Older pages are already chronological. A replacement page is canonical.
// Never guess an order by timestamp or merge across a broken cursor.
export function readPage(data: unknown, previous?: History): History {
  const page = data as History;
  if ((page.thread != null && (typeof page.thread !== "string" || !page.thread))
    || !isToken(page.head) || (page.older !== null && !isToken(page.older))
    || !Array.isArray(page.messages) || page.messages.length > 8
    || page.messages.some(m => typeof m.id !== "string" || typeof m.text !== "string"
      || !recorded(m.recorded_at) || typeof m.truncated !== "boolean"
      || (m.opening !== undefined && typeof m.opening !== "boolean")
      || !["user", "assistant"].includes(m.role) || (m.more !== null && (!m.truncated || !isToken(m.more))))
    || (page.messages.some(m => m.recorded_at != null) && page.messages.some(m => m.recorded_at == null))
    || (previous && (page.thread ?? null) !== (previous.thread ?? null))
    // Each page of a named conversation is a visit of its own.
    || (page.thread == null && previous?.messages.length && page.messages.length
      && (previous.messages[0]?.recorded_at == null) !== (page.messages[0]?.recorded_at == null))
    || (previous && page.head !== previous.head)) throw Error();
  const messages = previous ? [...page.messages, ...previous.messages.map(m => ({ ...m, more: null }))] : page.messages;
  if (new Set(messages.map(m => m.id)).size !== messages.length) throw Error();
  return { ...page, messages };
}

function threadText(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}

function readThreadChange(value: unknown): ThreadChange {
  const change = value as { kind?: unknown; thread?: unknown; name?: unknown } | null;
  if (change?.kind === "create" && threadText(change.name)) return { kind: change.kind, name: change.name };
  if (change?.kind === "rename" && threadText(change.thread) && threadText(change.name)) {
    return { kind: change.kind, thread: change.thread, name: change.name };
  }
  if ((change?.kind === "archive" || change?.kind === "restore") && threadText(change.thread)) {
    return { kind: change.kind, thread: change.thread };
  }
  throw Error();
}

// Undefined means that this server has only the main conversation, as far as
// it is known. An unavailable list keeps the former one.
export function readThreads(data: unknown, previous?: Threads): Threads | undefined {
  const { status, writable, current, rows, outcome, review: open } = data as Record<string, unknown>;
  if (status === "unsupported") return undefined;
  if (status === "unavailable") return previous && { ...previous, outcome: "unavailable", review: undefined };
  if (status !== "view" || typeof writable !== "boolean"
    || (current !== null && !threadText(current))
    || !Array.isArray(rows) || rows.length < 1 || rows.length > 256
    || (outcome != null && !threadText(outcome))) throw Error();
  const list = rows.map((value: unknown, index): Thread => {
    const row = value as Thread | null;
    if (!row || (index === 0 ? row.thread !== null || row.name !== null || row.archived !== false
      : !threadText(row.thread) || !threadText(row.name))
      || !recorded(row.created_at) || typeof row.archived !== "boolean" || typeof row.pending !== "boolean") throw Error();
    return { thread: row.thread, name: row.name, created_at: row.created_at ?? null,
      archived: row.archived, pending: row.pending };
  });
  if (new Set(list.map(row => row.thread)).size !== list.length
    || !list.some(row => row.thread === current)) throw Error();
  const threads: Threads = { writable, current, rows: list };
  if (threadText(outcome)) threads.outcome = outcome;
  if (open != null) {
    const { review, valid_ms, change } = open as Record<string, unknown>;
    if (!isToken(review) || typeof valid_ms !== "number" || !Number.isSafeInteger(valid_ms) || valid_ms < 0) throw Error();
    threads.review = { review, valid_ms, change: readThreadChange(change) };
  }
  return threads;
}

const projectStates: readonly string[] = ["isolated", "locked", "deleting", "deleted", "unavailable", "unknown"];

// Only the exact form of a conversation in a project with its own memory.
export function isProjectThread(value: unknown): value is string {
  return typeof value === "string" && /^project-[0-9a-f]{64}$/.test(value);
}

// Every answer names the conversation on display. Without `projects` this
// server has no such function. An unavailable list keeps the former one.
export function readProjects(data: unknown, previous?: Projects): { projects?: Projects; current: string | null } {
  const { status, writable, current, rows, orphaned, outcome } = data as Record<string, unknown>;
  if (current !== null && !threadText(current)) throw Error();
  if (status === "unsupported") return { current };
  if (status === "unavailable") {
    const former: Projects = previous ?? { known: false, writable: false, rows: null, orphaned: false };
    return { projects: { ...former, outcome: "unavailable" }, current };
  }
  if (status !== "view" || typeof writable !== "boolean" || typeof orphaned !== "boolean"
    || (rows !== null && (!Array.isArray(rows) || rows.length > 64))
    || (outcome != null && !threadText(outcome))) throw Error();
  const list = rows === null ? null : (rows as unknown[]).map((value): Project => {
    const row = value as Project | null;
    if (!row || !threadText(row.project) || !isProjectThread(row.thread) || !threadText(row.label)
      || !threadText(row.state) || typeof row.pending !== "boolean"
      || (row.settings !== null) !== (row.state === "isolated")
      || (row.settings !== null && (typeof row.settings?.read_general !== "boolean"
        || typeof row.settings.read_projects !== "boolean"))) throw Error();
    return { project: row.project, thread: row.thread, label: row.label,
      state: projectStates.includes(row.state) ? row.state : "unknown",
      settings: row.settings && { read_general: row.settings.read_general, read_projects: row.settings.read_projects },
      pending: row.pending };
  });
  if (list && (new Set(list.map(row => row.project)).size !== list.length
    || new Set(list.map(row => row.thread)).size !== list.length)) throw Error();
  const projects: Projects = { known: true, writable, rows: list, orphaned };
  if (threadText(outcome)) projects.outcome = outcome;
  return { projects, current };
}

// The conversation of a project is on display like a named one, but it is not
// in the list of threads. On a server without threads the list stays empty.
export function showThread(threads: Threads | undefined, current: string | null): Threads | undefined {
  if (!threads) return isProjectThread(current) ? { writable: false, current, rows: [] } : undefined;
  if (threads.current === current) return threads;
  if (!threads.rows.length && !isProjectThread(current)) return undefined;
  return { ...threads, current, outcome: undefined, review: undefined };
}

export function appendPart(data: unknown, page: History, cursor: string): History {
  const part = data as Pick<Message, "id" | "text" | "truncated" | "more">;
  if (!page.messages.some(m => m.more === cursor && m.id === part.id)
    || typeof part.text !== "string" || !part.text || typeof part.truncated !== "boolean"
    || (part.more !== null && (!part.truncated || !isToken(part.more)))) throw Error();
  return { ...page, messages: page.messages.map(m => m.more !== cursor ? m
    : { ...m, text: m.text + part.text, more: part.more, truncated: part.truncated }) };
}
