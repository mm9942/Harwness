// Read and edit are negotiated separately on the enrolled owner device.
// Review handles are short-lived and scoped to the current selection.
import { isToken, type History } from "./assistant";

export type ChecklistItem = { text: string; done: boolean };
export type NoteContent = { title?: string; text: string; tags?: string[]; checklist?: ChecklistItem[] };
export type NoteEdit =
  | { kind: "save"; content: NoteContent }
  | { kind: "check"; index: number; done: boolean }
  | { kind: "archive"; archived: boolean }
  | { kind: "pin"; pinned: boolean }
  | { kind: "delete" };
export type ScheduleChoice = "cancel" | "detach";

// The full commands exist only for a view that the host marked as full.
export type NotebookCommand =
  | { op: "list"; query: string; archived: boolean }
  | { op: "scheduled" | "renew" }
  | { op: "suggest"; turn: string; head: string }
  | { op: "confirm_suggestion"; review: string }
  | { op: "more"; cursor: string }
  | { op: "get" | "preview_delete" | "related"; note: string }
  | { op: "preview_create"; id: string; text: string }
  | { op: "preview_save"; note: string; text: string }
  | { op: "save"; review: string; text: string }
  | { op: "delete"; review: string }
  | { op: "preview_full_create"; id: string; content: NoteContent }
  | { op: "preview_full"; note: string; edit: NoteEdit; schedules?: ScheduleChoice }
  | { op: "apply_full"; review: string; edit: NoteEdit }
  | { op: "runs"; schedule: string }
  | { op: "save_run"; run: string };

export const scheduleKinds = {
  reminder: "Erinnerung", research: "Recherche", setup_health: "Einrichtungsprüfung",
  persona_anniversary: "Jahrestag",
};
export const scheduleStates = {
  scheduled: "Geplant", paused: "Pausiert", cancelled: "Abgebrochen", finished: "Abgeschlossen",
  expired: "Abgelaufen", source_changed: "Quelle geändert", revoked: "Freigabe entzogen",
};

export const linkedKinds = {
  ...scheduleKinds, briefing: "Briefing", reflect: "Reflexion", goal_revisit: "Zielprüfung",
  survey: "Themenrecherche",
};
export const linkedStates = { ...scheduleStates, source_forgotten: "Quelle vergessen" };

export type Note = {
  handle: string; id: string; revision: string; author: "owner" | "assistant";
  title: string | null; excerpt: string; updated_at: string;
  pinned: boolean; archived: boolean; protected: boolean;
  // Present in full views only.
  tags?: string[]; checklist_total?: number; checklist_done?: number; schedules?: number;
};

export type LinkedSchedule = {
  id: string; revision: string; kind: keyof typeof linkedKinds; status: keyof typeof linkedStates;
  next_due: string | null; busy: boolean;
};

export type Schedule = {
  id: string; revision: string; kind: keyof typeof scheduleKinds; status: keyof typeof scheduleStates;
  next_due: string | null; expires_at: string; time_zone: string; runs: number;
  last_run_at: string | null; last_change: boolean | null;
};

export type RunChange = "baseline" | "no_match" | "unchanged" | "appeared" | "removed" | "changed";
export type RunGap = "refused" | "redirect" | "gone" | "unreachable" | "timeout" | "unsupported" | "too_large"
  | "stale" | "untrusted" | "interrupted" | "budget_exhausted" | "pending_domain";
export type RunEvidence = "available" | "withdrawn" | "expired";
export type RunOutcome =
  | { kind: "delivered" }
  | { kind: "measured"; url: string; observed_at: string; change: RunChange; compared_with?: string;
      digest: string; evidence: RunEvidence; excerpt?: string }
  | { kind: "checked"; observed_at: string; change: RunChange }
  | { kind: "unavailable"; gap: RunGap };
export type RunReport = {
  partial: boolean; findings: { text: string; evidence: string[] }[]; gaps: RunGap[]; next_step?: string;
};
export type RunRow = {
  work: string; due_at: string; completed_at: string; outcome: RunOutcome;
  report?: RunReport; saved_note?: string;
  // One-use handle, only for an available result without a note.
  save: string | null;
};

type Review = {
  status: "review"; valid_ms: number; writable: boolean; review: string;
  id: string; expected: string; delete: boolean;
  full?: true; edit?: NoteEdit; choice?: ScheduleChoice | null; schedules?: LinkedSchedule[];
};
export type Relation = {
  kind: "note" | "topic"; id: string; incoming: boolean; state: "current" | "needs_review";
};
// An older host offers no relations.
export type Related = { supported: boolean; rows: Relation[]; removed: number; more: boolean };
// The host changed nothing. The same edit needs an explicit decision.
export type Choice = { edit: NoteEdit; schedules: LinkedSchedule[] };

type Access = { valid_ms: number; writable: boolean; review?: Review };
export type RunHistory = Access & { status: "runs"; schedule: string; rows: RunRow[]; more: string | null };
export type Notes = Access & { status: "notes"; full?: true; rows: Note[]; more: string | null };
export type Opened = Access & {
  status: "note"; note: Note; text: string;
  full?: true; checklist?: ChecklistItem[]; schedules?: LinkedSchedule[]; choice?: Choice; related?: Related;
};
type Suggested = Access & { status: "suggestion"; review: Review; text: string; turn: string; id: string };
export type Notebook = Notes | Opened | Suggested
  | (Access & { status: "scheduled"; rows: Schedule[]; more: string | null })
  | { status: "saved"; id: string; revision: string; current: string; replay: boolean; deleted: boolean }
  | { status: "conflict"; id: string; current: string | null }
  | { status: "protected"; id: string }
  | { status: "unavailable" | "changed" | "uncertain" }
  | RunHistory
  | { status: "run_saved"; schedule: string; note: string; revision: string; replay: boolean }
  | { status: "run_refused"; schedule: string };

export function noteId(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9][A-Za-z0-9_-]{0,79}$/.test(value);
}
function revision(value: unknown): value is string {
  return typeof value === "string" && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) <= 18446744073709551615n;
}
function date(value: unknown) {
  return typeof value === "string" && Number.isFinite(Date.parse(value));
}
function label(value: unknown, length: number) {
  return typeof value === "string" && new TextEncoder().encode(value).length <= length;
}
export function noteText(value: unknown): value is string {
  return typeof value === "string" && !!value.trim() && label(value, 16_384)
    && !/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u206f]/u.test(value);
}
function line(value: unknown, length: number): value is string {
  return noteText(value) && label(value, length) && !/[\n\t]/.test(value);
}
function tagList(value: unknown): value is string[] {
  return Array.isArray(value) && value.length <= 16 && value.every(tag => line(tag, 64));
}
function checkItems(value: unknown): value is ChecklistItem[] {
  return Array.isArray(value) && value.length <= 64
    && value.every(item => !!item && line(item.text, 256) && typeof item.done === "boolean");
}
export function noteContent(value: NoteContent) {
  const tags = value.tags ?? [];
  return (value.title === undefined || line(value.title, 256)) && noteText(value.text)
    && tagList(tags) && new Set(tags).size === tags.length && checkItems(value.checklist ?? [])
    // The complete request has a fixed limit after escaping.
    && label(JSON.stringify(value), 61_000);
}
function linked(rows: unknown): rows is LinkedSchedule[] {
  return Array.isArray(rows) && rows.length <= 32 && new Set(rows.map(row => row?.id)).size === rows.length
    && rows.every((row: LinkedSchedule) => noteId(row.id) && revision(row.revision)
      && typeof row.kind === "string" && Object.hasOwn(linkedKinds, row.kind)
      && typeof row.status === "string" && Object.hasOwn(linkedStates, row.status)
      && (row.next_due === null || date(row.next_due)) && typeof row.busy === "boolean"
      && (row.busy || row.status === "scheduled" || row.status === "paused"));
}
function count(value: unknown, limit: number): value is number {
  return Number.isInteger(value) && (value as number) >= 0 && (value as number) <= limit;
}
function fullNote(row: Note) {
  return base(row) && (row.title === null || line(row.title, 256)) && (row.protected || row.author === "owner")
    && tagList(row.tags) && count(row.checklist_total, 64) && count(row.checklist_done, row.checklist_total)
    && count(row.schedules, 32);
}
function note(row: Note) {
  return base(row) && (row.protected || (!row.archived && row.author === "owner"));
}
function base(row: Note) {
  return isToken(row.handle) && noteId(row.id) && revision(row.revision)
    && (row.title === null || label(row.title, 256)) && label(row.excerpt, 320)
    && date(row.updated_at) && ["owner", "assistant"].includes(row.author)
    && typeof row.pinned === "boolean" && typeof row.archived === "boolean"
    && typeof row.protected === "boolean";
}
export function schedule(row: Schedule) {
  return noteId(row.id) && revision(row.revision) && typeof row.kind === "string" && Object.hasOwn(scheduleKinds, row.kind)
    && typeof row.status === "string" && Object.hasOwn(scheduleStates, row.status) && date(row.expires_at)
    && (row.next_due === null || (date(row.next_due) && Date.parse(row.next_due) < Date.parse(row.expires_at)))
    && !!row.time_zone && label(row.time_zone, 80) && Number.isInteger(row.runs) && row.runs >= 0 && row.runs <= 65_535
    && (row.runs === 0 ? row.last_run_at === null : date(row.last_run_at))
    && (row.last_change === null || (row.runs > 0 && typeof row.last_change === "boolean"));
}
function plain(value: unknown, length: number): value is string {
  return noteText(value) && label(value, length);
}
function outcome(value: RunOutcome) {
  // Unknown words are shown as unsupported, but a gap never carries a change.
  switch (value?.kind) {
    case "delivered": return true;
    case "unavailable": return typeof value.gap === "string" && !("change" in value);
    case "checked": return date(value.observed_at) && typeof value.change === "string";
    case "measured": return plain(value.url, 2048) && date(value.observed_at) && typeof value.change === "string"
      && isToken(value.digest) && typeof value.evidence === "string"
      && (value.compared_with === undefined || plain(value.compared_with, 256))
      && (value.excerpt === undefined || (value.evidence === "available" && plain(value.excerpt, 640)));
    default: return false;
  }
}
function report(value: RunReport) {
  return typeof value.partial === "boolean" && Array.isArray(value.findings)
    && value.findings.every(item => plain(item?.text, 4096))
    && Array.isArray(value.gaps) && value.gaps.every(gap => typeof gap === "string")
    && (value.next_step === undefined || plain(value.next_step, 4096));
}
function runRow(row: RunRow) {
  return plain(row.work, 256) && date(row.due_at) && date(row.completed_at) && outcome(row.outcome)
    && (row.report === undefined || report(row.report)) && (row.saved_note === undefined || noteId(row.saved_note))
    && (row.save === null || (isToken(row.save) && row.saved_note === undefined
      && row.outcome.kind === "measured" && row.outcome.evidence === "available"));
}

export function readNotebook(data: unknown, op: NotebookCommand, previous?: Notebook, history?: History): Notebook {
  const view = data as Exclude<Notebook, Suggested> | Review | { status: "renewed"; valid_ms: number; writable: boolean }
    | { status: "choice"; full: true; valid_ms: number; writable: boolean; id: string; schedules: LinkedSchedule[] }
    | ({ status: "related"; full: true; valid_ms: number; writable: boolean; id: string } & Related)
    | { status: "suggestion"; valid_ms: number; writable: boolean; turn: string; review: string; id: string; text: string };
  if (view.status === "unavailable" || view.status === "changed" || view.status === "uncertain") {
    return { status: view.status };
  }
  if (["note", "notes", "scheduled", "renewed", "review", "suggestion", "choice", "related", "runs"].includes(view.status) && !("valid_ms" in view)) throw Error();
  if ("valid_ms" in view && (!Number.isInteger(view.valid_ms) || view.valid_ms < 0
    || view.valid_ms > 90_000 || typeof view.writable !== "boolean")) throw Error();
  // A view never moves between the two notebook versions.
  const mark = (data as { full?: unknown }).full;
  if (mark !== undefined && mark !== true) throw Error();
  const full = mark === true;
  const before = (previous as { full?: unknown } | undefined)?.full === true;
  switch (view.status) {
    case "suggestion": {
      if (op.op !== "suggest" || !history || op.head !== history.head || op.turn !== view.turn || !view.writable
        || !isToken(view.review) || !/^turn-[a-f0-9]{64}$/.test(view.id) || !noteText(view.text)) throw Error();
      const original = history.messages.find(item => item.id === op.turn);
      if (!original || original.truncated || original.more || original.text !== view.text) throw Error();
      const review: Review = { status: "review", id: view.id, review: view.review, valid_ms: view.valid_ms,
        expected: "0", delete: false, writable: true };
      return { ...view, review };
    }
    case "notes":
    case "scheduled": {
      if (op.op === "more") {
        if (previous?.status !== view.status || !("more" in previous) || previous.more !== op.cursor) throw Error();
      } else if (op.op !== (view.status === "notes" ? "list" : "scheduled")) throw Error();
      if (!Array.isArray(view.rows) || view.rows.length > 20 || "review" in view
        || (view.more !== null && (!isToken(view.more) || view.rows.length !== 20))
        || new Set(view.rows.map(row => row.id)).size !== view.rows.length) throw Error();
      if (view.status === "notes") {
        if ((op.op === "more" && full !== before) || !view.rows.every(full ? fullNote : note)
          || new Set(view.rows.map(row => row.handle)).size !== view.rows.length
          || (op.op === "list" && !op.archived && view.rows.some(row => row.archived))) throw Error();
      } else if (!view.rows.every(schedule)) throw Error();
      return view;
    }
    case "note": {
      if (op.op !== "get" || previous?.status !== "notes" || full !== before
        || !(full ? fullNote : note)(view.note) || "review" in view || "choice" in view
        || !noteText(view.text) || !view.text.startsWith(view.note.excerpt)
        || previous.writable !== view.writable) throw Error();
      const observed = previous.rows.find(row => row.handle === op.note);
      if (observed?.id !== view.note.id || observed.revision !== view.note.revision
        || observed.protected !== view.note.protected) throw Error();
      if (full && (!checkItems(view.checklist) || view.checklist.length !== view.note.checklist_total
        || view.checklist.filter(item => item.done).length !== view.note.checklist_done
        || !linked(view.schedules) || view.schedules.length !== view.note.schedules)) throw Error();
      return view;
    }
    case "renewed":
      if (op.op !== "renew" || !previous || previous.status === "suggestion" || !("valid_ms" in previous) || previous.writable !== view.writable) throw Error();
      return { ...previous, valid_ms: view.valid_ms, review: undefined };
    case "choice": {
      const edit: NoteEdit | undefined = op.op === "preview_delete" ? { kind: "delete" }
        : op.op === "preview_full" && op.schedules === undefined ? op.edit : undefined;
      if (!full || !before || !edit || previous?.status !== "note" || !previous.writable || !view.writable
        || (op.op !== "preview_delete" && op.op !== "preview_full") || previous.note.handle !== op.note
        || previous.note.id !== view.id || !linked(view.schedules) || !view.schedules.length) throw Error();
      return { ...previous, valid_ms: view.valid_ms, review: undefined, choice: { edit, schedules: view.schedules } };
    }
    case "related": {
      if (op.op !== "related" || !full || !before || previous?.status !== "note"
        || previous.note.handle !== op.note || previous.note.id !== view.id || previous.writable !== view.writable
        || typeof view.supported !== "boolean" || typeof view.more !== "boolean" || !count(view.removed, 16)
        || !Array.isArray(view.rows) || view.rows.length > 64
        || (!view.supported && (view.rows.length || view.removed || view.more))
        || !view.rows.every(row => !!row && noteId(row.id) && typeof row.incoming === "boolean"
          && (row.kind === "note" || (row.kind === "topic" && row.incoming))
          && (row.state === "current" || row.state === "needs_review"))) throw Error();
      return { ...previous, valid_ms: view.valid_ms, review: undefined, choice: undefined,
        related: { supported: view.supported, rows: view.rows, removed: view.removed, more: view.more } };
    }
    case "review": {
      if (!view.writable || !isToken(view.review) || !noteId(view.id) || !previous
        || !("writable" in previous) || !previous.writable || full !== before) throw Error();
      if (full) return reviewed(view, op, previous);
      if (view.delete !== (op.op === "preview_delete")) throw Error();
      if (op.op === "preview_create") {
        if (previous.status !== "notes" || op.id !== view.id || view.expected !== "0") throw Error();
      } else if ((op.op !== "preview_save" && op.op !== "preview_delete")
        || previous.status !== "note" || previous.note.handle !== op.note
        || previous.note.id !== view.id || previous.note.revision !== view.expected || previous.note.protected) {
        throw Error();
      }
      return { ...previous, valid_ms: view.valid_ms, review: view };
    }
    case "runs": {
      if (op.op === "more") {
        if (previous?.status !== "runs" || previous.more !== op.cursor || previous.schedule !== view.schedule) throw Error();
      } else if (op.op !== "runs" || op.schedule !== view.schedule) throw Error();
      if (!noteId(view.schedule) || !Array.isArray(view.rows) || view.rows.length > 6 || !view.rows.every(runRow)
        || (view.more !== null && (!isToken(view.more) || view.rows.length !== 6))
        || (!view.writable && view.rows.some(row => row.save !== null))
        || new Set(view.rows.map(row => row.work)).size !== view.rows.length) throw Error();
      return view;
    }
    case "run_saved":
    case "run_refused": {
      if (op.op !== "save_run" || previous?.status !== "runs" || previous.schedule !== view.schedule
        || !previous.rows.some(row => row.save === op.run)) throw Error();
      if (view.status === "run_saved" && (!noteId(view.note) || !revision(view.revision)
        || typeof view.replay !== "boolean")) throw Error();
      return view;
    }
    case "saved":
    case "protected":
    case "conflict": {
      if (view.status === "protected" && before && previous?.status === "note" && previous.note.id === view.id
        && (op.op === "preview_full" || op.op === "preview_delete") && previous.note.handle === op.note) return view;
      if ((op.op !== "save" && op.op !== "delete" && op.op !== "confirm_suggestion" && op.op !== "apply_full")
        || (op.op !== "delete" && (op.op === "apply_full") !== before)
        || !previous || !("valid_ms" in previous) || (op.op === "confirm_suggestion") !== (previous.status === "suggestion")
        || !previous.review || previous.review.review !== op.review || previous.review.id !== view.id
        || previous.review.delete !== (op.op === "delete")) throw Error();
      if (view.status === "conflict" && view.current !== null && !revision(view.current)) throw Error();
      if (view.status === "saved" && (!revision(view.revision) || !revision(view.current)
        || typeof view.replay !== "boolean" || typeof view.deleted !== "boolean"
        || BigInt(view.revision) !== BigInt(previous.review.expected) + 1n
        || BigInt(view.current) < BigInt(view.revision) || (!view.replay && view.current !== view.revision)
        || (view.current === view.revision && view.deleted !== previous.review.delete))) throw Error();
      return view;
    }
    default: throw Error();
  }
}

// A full review repeats the exact edit of the request, including the decision
// for linked schedules.
function reviewed(view: Review, op: NotebookCommand, previous: Notebook): Notebook {
  if (!linked(view.schedules)) throw Error();
  if (op.op === "preview_full_create") {
    if (previous.status !== "notes" || op.id !== view.id || view.expected !== "0" || view.delete
      || view.choice !== null || view.schedules.length) throw Error();
    const edit: NoteEdit = { kind: "save", content: op.content };
    return { ...previous, valid_ms: view.valid_ms, review: { ...view, edit } };
  }
  if ((op.op !== "preview_full" && op.op !== "preview_delete") || previous.status !== "note"
    || previous.note.handle !== op.note || previous.note.id !== view.id
    || previous.note.revision !== view.expected || previous.note.protected) throw Error();
  const edit: NoteEdit = op.op === "preview_full" ? op.edit : { kind: "delete" };
  const choice = op.op === "preview_full" ? op.schedules ?? null : null;
  if (view.delete !== (edit.kind === "delete") || view.choice !== choice
    || (choice === null && view.schedules.length)) throw Error();
  return { ...previous, valid_ms: view.valid_ms, choice: undefined, review: { ...view, edit } };
}
