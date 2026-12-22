// Read and edit are negotiated separately on the enrolled owner device.
// Review handles are short-lived and scoped to the current selection.
import { isToken, type History } from "./assistant";

export type NotebookCommand =
  | { op: "list"; query: string; archived: boolean }
  | { op: "scheduled" | "renew" }
  | { op: "suggest"; turn: string; head: string }
  | { op: "confirm_suggestion"; review: string }
  | { op: "more"; cursor: string }
  | { op: "get" | "preview_delete"; note: string }
  | { op: "preview_create"; id: string; text: string }
  | { op: "preview_save"; note: string; text: string }
  | { op: "save"; review: string; text: string }
  | { op: "delete"; review: string };

export const scheduleKinds = {
  reminder: "Erinnerung", research: "Recherche", setup_health: "Einrichtungsprüfung",
  persona_anniversary: "Jahrestag",
};
export const scheduleStates = {
  scheduled: "Geplant", paused: "Pausiert", cancelled: "Abgebrochen", finished: "Abgeschlossen",
  expired: "Abgelaufen", source_changed: "Quelle geändert", revoked: "Freigabe entzogen",
};

export type Note = {
  handle: string; id: string; revision: string; author: "owner" | "assistant";
  title: string | null; excerpt: string; updated_at: string;
  pinned: boolean; archived: boolean; protected: boolean;
};

export type Schedule = {
  id: string; revision: string; kind: keyof typeof scheduleKinds; status: keyof typeof scheduleStates;
  next_due: string | null; expires_at: string; time_zone: string; runs: number;
  last_run_at: string | null; last_change: boolean | null;
};

type Review = {
  status: "review"; valid_ms: number; writable: boolean; review: string;
  id: string; expected: string; delete: boolean;
};

type Access = { valid_ms: number; writable: boolean; review?: Review };
export type Notes = Access & { status: "notes"; rows: Note[]; more: string | null };
export type Opened = Access & { status: "note"; note: Note; text: string };
type Suggested = Access & { status: "suggestion"; review: Review; text: string; turn: string; id: string };
export type Notebook = Notes | Opened | Suggested
  | (Access & { status: "scheduled"; rows: Schedule[]; more: string | null })
  | { status: "saved"; id: string; revision: string; current: string; replay: boolean; deleted: boolean }
  | { status: "conflict"; id: string; current: string | null }
  | { status: "protected"; id: string }
  | { status: "unavailable" | "changed" | "uncertain" };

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
function note(row: Note) {
  return isToken(row.handle) && noteId(row.id) && revision(row.revision)
    && (row.title === null || label(row.title, 256)) && label(row.excerpt, 320)
    && date(row.updated_at) && ["owner", "assistant"].includes(row.author)
    && typeof row.pinned === "boolean" && typeof row.archived === "boolean"
    && typeof row.protected === "boolean" && (row.protected || (!row.archived && row.author === "owner"));
}
export function schedule(row: Schedule) {
  return noteId(row.id) && revision(row.revision) && typeof row.kind === "string" && Object.hasOwn(scheduleKinds, row.kind)
    && typeof row.status === "string" && Object.hasOwn(scheduleStates, row.status) && date(row.expires_at)
    && (row.next_due === null || (date(row.next_due) && Date.parse(row.next_due) < Date.parse(row.expires_at)))
    && !!row.time_zone && label(row.time_zone, 80) && Number.isInteger(row.runs) && row.runs >= 0 && row.runs <= 65_535
    && (row.runs === 0 ? row.last_run_at === null : date(row.last_run_at))
    && (row.last_change === null || (row.runs > 0 && typeof row.last_change === "boolean"));
}

export function readNotebook(data: unknown, op: NotebookCommand, previous?: Notebook, history?: History): Notebook {
  const view = data as Exclude<Notebook, Suggested> | Review | { status: "renewed"; valid_ms: number; writable: boolean }
    | { status: "suggestion"; valid_ms: number; writable: boolean; turn: string; review: string; id: string; text: string };
  if (view.status === "unavailable" || view.status === "changed" || view.status === "uncertain") {
    return { status: view.status };
  }
  if (["note", "notes", "scheduled", "renewed", "review", "suggestion"].includes(view.status) && !("valid_ms" in view)) throw Error();
  if ("valid_ms" in view && (!Number.isInteger(view.valid_ms) || view.valid_ms < 0
    || view.valid_ms > 90_000 || typeof view.writable !== "boolean")) throw Error();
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
        if (!view.rows.every(note) || new Set(view.rows.map(row => row.handle)).size !== view.rows.length
          || (op.op === "list" && !op.archived && view.rows.some(row => row.archived))) throw Error();
      } else if (!view.rows.every(schedule)) throw Error();
      return view;
    }
    case "note": {
      if (op.op !== "get" || previous?.status !== "notes" || !note(view.note)
        || "review" in view || !noteText(view.text) || !view.text.startsWith(view.note.excerpt)
        || previous.writable !== view.writable) throw Error();
      const observed = previous.rows.find(row => row.handle === op.note);
      if (observed?.id !== view.note.id || observed.revision !== view.note.revision
        || observed.protected !== view.note.protected) throw Error();
      return view;
    }
    case "renewed":
      if (op.op !== "renew" || !previous || previous.status === "suggestion" || !("valid_ms" in previous) || previous.writable !== view.writable) throw Error();
      return { ...previous, valid_ms: view.valid_ms, review: undefined };
    case "review": {
      if (!view.writable || !isToken(view.review) || !noteId(view.id) || !previous
        || !("writable" in previous) || !previous.writable || view.delete !== (op.op === "preview_delete")) throw Error();
      if (op.op === "preview_create") {
        if (previous.status !== "notes" || op.id !== view.id || view.expected !== "0") throw Error();
      } else if ((op.op !== "preview_save" && op.op !== "preview_delete")
        || previous.status !== "note" || previous.note.handle !== op.note
        || previous.note.id !== view.id || previous.note.revision !== view.expected || previous.note.protected) {
        throw Error();
      }
      return { ...previous, valid_ms: view.valid_ms, review: view };
    }
    case "saved":
    case "protected":
    case "conflict": {
      if ((op.op !== "save" && op.op !== "delete" && op.op !== "confirm_suggestion")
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
