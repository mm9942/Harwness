// Browser changes use single-visit handles. The issuer's review tokens,
// source revisions and identity are never constructed by this client.
import { isToken } from "./assistant";
import type { Schedule } from "./assistantNotebook";
import {
  inspectControls, matchesSchedule, permittedControl,
  type Control, type Outreach, type ReminderSource, type Scheduling,
} from "./assistantControls";

export const rights = { read: "Lesen", inference: "Modellnutzung", outreach: "Kontaktaufnahme" };
export type Right = keyof typeof rights;
export type Change =
  | Control
  | { kind: "learn"; proposal: string; accept: boolean }
  | { kind: "select"; read: string[]; write: string | null }
  | { kind: "create"; source: string; fact: string; text: string }
  | { kind: "correct" | "edit_goal" | "edit_task"; handle: string; text: string }
  | { kind: "forget"; handle: string }
  | { kind: "block_goal" | "block_task"; handle: string }
  | { kind: "revoke"; handle: string; right: Right };

export type ManagementCommand =
  | { op: "learning" | "memory" | "planning" | "outreach" }
  | { op: "scheduling"; note: string | null }
  | { op: "search"; query: string }
  | { op: "fact"; handle: string }
  | { op: "more"; cursor: string }
  | { op: "preview"; change: Change }
  | { op: "apply"; review: string; change: Change };

export const fields = { communication_style: "Kommunikationsstil", interests: "Interessen" };
export const scopes = {
  instance: "Für diese UIA", converse: "Im Gespräch", explain: "Beim Erklären",
  explore_idea: "Beim Erkunden von Ideen", draft: "Beim Entwerfen", plan: "Beim Planen",
};
export const values = {
  concise: "Kurz", detailed: "Ausführlich", conversational: "Gesprächig", formal: "Formell",
  music: "Musik", science: "Wissenschaft", literature: "Literatur", art: "Kunst",
};
export const goalStates = {
  draft: "Entwurf", active: "Aktiv", blocked: "Gesperrt", achieved: "Erreicht",
  abandoned: "Aufgegeben", superseded: "Ersetzt",
};
export const taskStates = {
  draft: "Entwurf", ready: "Bereit", in_progress: "In Arbeit", blocked: "Gesperrt",
  completed: "Erledigt", superseded: "Ersetzt", invalidated: "Ungültig",
};

type Review = { handle: string; change: Change; device: boolean; fingerprint: string; message?: string };
type Lease = { valid_ms: number; writable: boolean; review?: Review };
type Access = { view: boolean; save: boolean; forget: boolean; select: boolean; revoke: boolean };
export type Proposal = {
  handle: string; field: keyof typeof fields; scope: keyof typeof scopes; value: keyof typeof values;
  prior: keyof typeof values | null; correction: boolean;
};
export type Source = {
  handle: string; space: string; project: boolean; writable: boolean; shared: boolean; online: boolean; read: boolean; write: boolean;
};
export type Fact = {
  handle: string; can_save: boolean; project: boolean; space: string; fact: string; revision: string; updated: string; read_revision: string;
  inference: boolean; inference_revision: string | null; outreach: boolean; outreach_revision: string | null;
};
type Item = { handle: string; id: string; can_edit: boolean; can_block: boolean };
type Goal = Item & { revision: string; statement: string; status: keyof typeof goalStates };
type Task = Item & { objective: string; status: keyof typeof taskStates };
type Plan = { id: string; revision: string; statement: string; total: number; completed: number };
export type Memory = Lease & { status: "memory"; partial: boolean; can_select: boolean; access: Access; sources: Source[]; revision: string };
export type Facts = Lease & { status: "facts"; partial: boolean; access: Access; rows: Fact[]; more: string | null };
export type OpenFact = Lease & { status: "fact"; access: Access; row: Fact; text: string };
export type Planning = Lease & { status: "planning"; goal: Goal | null; plan: Plan | null;
  tasks: Task[]; more: string | null; offset: number };
export type Learning = Lease & { status: "learning"; rows: Proposal[]; revision: string };
export type Current = Memory | Facts | OpenFact | Planning | Learning | (Lease & (Scheduling | Outreach));
export type Management = Current | {
  status: "applied" | "unchanged" | "rejected" | "protected" | "conflict" | "expired" | "unavailable" | "uncertain";
  revision?: string | null; replay?: boolean; scheduled?: Schedule;
};

function revision(value: unknown, zero = false) {
  return typeof value === "string" && /^(?:0|[1-9]\d{0,19})$/.test(value)
    && (zero || value !== "0") && BigInt(value) <= 18446744073709551615n;
}
export function memoryKey(value: unknown): value is string {
  return typeof value === "string" && /^[a-z0-9][a-z0-9-]{0,59}$/.test(value);
}
export function safeText(value: unknown, max: number, multiline = false): value is string {
  return typeof value === "string" && !!value.trim() && new TextEncoder().encode(value).length <= max
    && !/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u206f]/u.test(value)
    && (multiline || !/[\t\n]/.test(value));
}
function alias(value: unknown) {
  return typeof value === "string" && /^[0-9a-f]{16}$/.test(value);
}
function flags(...args: unknown[]) {
  return args.every(flag => typeof flag === "boolean");
}
function lease(value: number) {
  return Number.isInteger(value) && value > 0 && value <= 90_000;
}
function access(value: Access) {
  return !!value && flags(value.view, value.save, value.select, value.forget, value.revoke);
}
function bounded<T extends { handle: string }>(rows: T[], count: number) {
  return Array.isArray(rows) && rows.length <= count && rows.every(item => isToken(item.handle))
    && new Set(rows.map(item => item.handle)).size === rows.length;
}
function fact(row: Fact) {
  return isToken(row.handle) && memoryKey(row.space) && memoryKey(row.fact) && revision(row.revision)
    && typeof row.updated === "string" && Number.isFinite(Date.parse(row.updated))
    && revision(row.read_revision) && flags(row.inference, row.outreach, row.can_save, row.project) && !(row.project && (row.can_save || row.inference || row.outreach))
    && (row.inference ? revision(row.inference_revision) && BigInt(row.inference_revision!) > BigInt(row.read_revision)
      : row.inference_revision === null)
    && (row.outreach ? revision(row.outreach_revision) && BigInt(row.outreach_revision!) > BigInt(row.read_revision)
      : row.outreach_revision === null);
}
function label(names: object, key: unknown) {
  return typeof key === "string" && Object.hasOwn(names, key);
}
function proposal(row: Proposal) {
  const interest = (key: string) => ["music", "science", "literature", "art"].includes(key);
  return label(fields, row.field) && label(scopes, row.scope) && label(values, row.value) && flags(row.correction)
    && interest(row.value) === (row.field === "interests") && (!interest(row.value) || row.scope === "instance")
    && (row.prior === null || label(values, row.prior) && interest(row.prior) === interest(row.value))
    && (!row.correction || !!row.prior) && !("review" in row);
}
function sameAccess(before: Access, after: Access) {
  return before.view === after.view && before.save === after.save && before.forget === after.forget
    && before.select === after.select && before.revoke === after.revoke;
}
function item(row: Item) {
  return isToken(row.handle) && alias(row.id) && flags(row.can_edit, row.can_block);
}

export function deviceRequired(action: Change) {
  if (action.kind === "watch_inbox") return action.enabled;
  return !["learn", "edit_goal", "edit_task", "snooze", "quiet_hours", "pause_outreach"].includes(action.kind);
}

function allowed(page: Current, change: Change) {
  if (page.status === "scheduling" || page.status === "outreach") return permittedControl(page, change);
  switch (change.kind) {
    case "learn":
      return page.status === "learning" && page.rows.some(row => row.handle === change.proposal) && flags(change.accept);
    case "select":
      return page.status === "memory" && page.can_select && page.access.select
        && change.read.length <= 8 && new Set(change.read).size === change.read.length
        && change.read.every(id => page.sources.some(row => !row.project && row.handle === id))
        && (!change.write ? change.write === null : page.sources.some(row => row.handle === change.write && row.writable));
    case "create":
      return page.status === "memory" && page.access.save && memoryKey(change.fact) && safeText(change.text, 3072, true)
        && page.sources.some(row => !row.project && row.handle === change.source && row.online && row.writable && row.write);
    case "correct":
      return page.status === "fact" && !page.row.project && page.access.save && page.row.can_save && page.row.handle === change.handle
        && safeText(change.text, 3072, true) && page.text !== change.text;
    case "forget":
    case "revoke": {
      if (page.status !== "fact" && (page.status !== "facts" || page.access.view)) return false;
      const row = page.status === "fact" ? page.row : page.rows.find(item => item.handle === change.handle);
      if (row?.handle !== change.handle || row.project) return false;
      return change.kind === "forget" ? page.access.forget : page.access.revoke && label(rights, change.right)
        && (change.right === "read" || row[change.right]);
    }
    case "edit_task":
    case "edit_goal":
    case "block_task":
    case "block_goal": {
      if (page.status !== "planning") return false;
      const goal = change.kind === "edit_goal" || change.kind === "block_goal";
      const row = goal ? page.goal : page.tasks.find(task => task.handle === change.handle);
      return row?.handle === change.handle && ("text" in change
        ? row.can_edit && safeText(change.text, 512) : row.can_block);
    }
    default: return false;
  }
}

export function readManagement(data: unknown, command: ManagementCommand, previous?: Management, note?: ReminderSource): Management {
  const view = data as Management | { status: "review"; valid_ms: number; review: string; device: boolean; fingerprint: string; message?: string };
  if (command.op === "apply" && (!previous || !("valid_ms" in previous)
    || !previous.review || previous.review.handle !== command.review
    || JSON.stringify(previous.review.change) !== JSON.stringify(command.change))) throw Error();
  if (view.status === "review") {
    if (command.op !== "preview" || !previous || !("valid_ms" in previous) || previous.review
      || !previous.writable || !allowed(previous, command.change) || !lease(view.valid_ms) || view.valid_ms > previous.valid_ms
      || (command.change.kind === "remind" ? !safeText(view.message, 4096, true) : view.message !== undefined)
      || !isToken(view.review) || !isToken(view.fingerprint) || view.device !== deviceRequired(command.change)) throw Error();
    return { ...previous, valid_ms: view.valid_ms, review: { handle: view.review, change: command.change,
      device: view.device, fingerprint: view.fingerprint, message: view.message } };
  }
  if (["conflict", "protected", "unavailable", "uncertain", "applied", "rejected", "unchanged"].includes(view.status)) {
    const terminal = view as Exclude<Management, Current>;
    if (terminal.revision != null && !revision(terminal.revision, true)) throw Error();
    if (terminal.replay !== undefined && !flags(terminal.replay)) throw Error();
    if (["applied", "rejected", "unchanged"].includes(terminal.status)) {
      if (command.op !== "apply" || terminal.revision == null
        || command.change.kind === "learn" && (command.change.accept === (terminal.status === "rejected"))
        || command.change.kind !== "learn" && terminal.status !== "applied") throw Error();
      if (previous?.status === "scheduling") {
        if (!terminal.scheduled || terminal.revision !== terminal.scheduled.revision
          || !matchesSchedule(terminal.scheduled, command.change, previous)) throw Error();
        return { status: terminal.status, scheduled: terminal.scheduled, revision: terminal.revision };
      }
      if (previous?.status === "outreach" && BigInt(terminal.revision) !== BigInt(previous.revision) + 1n) throw Error();
    }
    return { status: terminal.status, revision: terminal.revision, replay: terminal.replay };
  }
  if (!("valid_ms" in view) || !lease(view.valid_ms) || !flags(view.writable) || view.review !== undefined) throw Error();
  if (["memory", "facts", "fact"].includes(view.status)) {
    if (!("access" in view) || !access(view.access) || view.writable !==
      (view.access.save || view.access.select || view.access.revoke || view.access.forget)) throw Error();
    if ((command.op === "more" || command.op === "fact") && (!previous || previous.status !== "facts"
      || previous.review || !sameAccess(previous.access, view.access))) throw Error();
  }
  if (command.op === "more" && (!previous || !("more" in previous)
      || previous.review || previous.more !== command.cursor || previous.status !== view.status || previous.writable !== view.writable)) throw Error();
  if ((view.status === "facts" || view.status === "planning") && view.more !== null && !isToken(view.more)) throw Error();
  switch (view.status) {
    case "outreach":
      if (!revision(view.revision)) throw Error();
      inspectControls(view, command, previous);
      break;
    case "scheduling":
      if (view.note !== null && !revision(view.note.revision)) throw Error();
      inspectControls(view, command, previous, note);
      break;
    case "learning":
      if (command.op !== "learning" || !bounded(view.rows, 16) || !revision(view.revision, true)
        || view.rows.some(row => !proposal(row))) throw Error();
      break;
    case "memory":
      if (command.op !== "memory" || !flags(view.can_select, view.partial) || !bounded(view.sources, 32) || !revision(view.revision, true)
        || !view.sources.length || (view.can_select && !view.access.select)
        || view.sources.some(source => !memoryKey(source.space) || (source.writable && !source.online)
          || (view.revision === "0" && (source.read || source.write))
          || (source.project && (!view.access.view || view.can_select || source.shared || source.writable || source.write || !source.read))
          || !flags(source.writable, source.online, source.shared, source.write, source.read, source.project))
        || view.sources.filter(source => source.write).length > 1 || view.sources.filter(source => source.read).length > 8
        || new Set(view.sources.map(source => source.space)).size !== view.sources.length) throw Error();
      break;
    case "facts":
      if (!(command.op === "search" || command.op === "more") || !flags(view.partial) || !bounded(view.rows, 16)
        || view.rows.some(row => !fact(row) || "text" in row || row.can_save && !view.access.save || row.project && !view.access.view)
        || (view.more && view.rows.length !== 16)
        || new Set(view.rows.map(row => row.space + "/" + row.fact)).size !== view.rows.length) throw Error();
      break;
    case "fact": {
      if (command.op !== "fact" || previous?.status !== "facts" || !view.access.view
        || !fact(view.row) || !safeText(view.text, 3072, true)) throw Error();
      const prior = previous.rows.find(row => row.handle === command.handle);
      if (!prior || prior.fact !== view.row.fact || prior.space !== view.row.space || prior.revision !== view.row.revision
        || prior.project !== view.row.project || prior.updated !== view.row.updated || prior.can_save !== view.row.can_save
        || prior.read_revision !== view.row.read_revision || prior.inference_revision !== view.row.inference_revision
        || prior.outreach_revision !== view.row.outreach_revision) throw Error();
      break;
    }
    case "planning": {
      const { goal, plan, tasks, offset } = view;
      if (command.op === "more" && (previous?.status !== "planning" || !plan || previous.plan?.id !== plan.id
        || previous.plan.revision !== plan.revision || offset !== previous.offset + previous.tasks.length)) throw Error();
      if (!(command.op === "planning" && offset === 0 || command.op === "more") || !bounded(tasks, 8)
        || !Number.isInteger(offset) || offset < 0 || !plan && (tasks.length || offset || view.more)
        || (goal !== null && (!item(goal) || !safeText(goal.statement, 512) || !revision(goal.revision)
          || !label(goalStates, goal.status)
          || (goal.can_edit && (!view.writable || goal.status !== "draft"))
          || (goal.can_block && (!view.writable || goal.status !== "active"))))
        || (plan !== null && (!alias(plan.id) || !revision(plan.revision) || !safeText(plan.statement, 512)
          || !Number.isInteger(plan.total) || !Number.isInteger(plan.completed)
          || plan.completed < 0 || plan.completed > plan.total || plan.total > 65535
          || tasks.length !== Math.min(8, plan.total - offset) || !!view.more !== (offset + tasks.length < plan.total)))
        || new Set(tasks.map(row => row.id)).size !== tasks.length
        || tasks.some(task => !item(task) || !safeText(task.objective, 512)
          || !label(taskStates, task.status) || task.handle === goal?.handle
          || (task.can_edit && (!view.writable || task.status !== "draft"))
          || (task.can_block && (!view.writable || !["draft", "ready"].includes(task.status))))) throw Error();
      break;
    }
    default: throw Error();
  }
  return view;
}
