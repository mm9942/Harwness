// Schedule and contact grants are independent. The only browser references
// to existing contacts and schedule controls are short-lived row handles.
import { isToken } from "./assistant";
import type { Change, Management, ManagementCommand } from "./assistantManagement";
import { noteId, schedule, type Note, type Schedule } from "./assistantNotebook";

export type Control =
  | { kind: "remind"; id: string; due_at: string; time_zone: string; expires_at: string }
  | { kind: "snooze"; handle: string; due_at: string }
  | { kind: "pause_schedule"; handle: string }
  | { kind: "cancel_schedule"; handle: string }
  | { kind: "watch_inbox"; enabled: boolean }
  | { kind: "quiet_hours"; handle: string; from_minute: number; until_minute: number }
  | { kind: "withdraw_contact"; handle: string }
  | { kind: "pause_outreach"; until: string }
  | { kind: "stop_outreach" };

export type ScheduleItem = Schedule & { handle: string; busy: boolean };
export type Scheduling = {
  status: "scheduling"; checked_at: string; expires_at: string; rows: ScheduleItem[];
  note: { id: string; revision: string } | null; more: string | null; writable: boolean;
};
export type Contact = {
  handle: string; from_minute: number; until_minute: number; time_zone: string; expires_at: string;
};
export type Outreach = {
  status: "outreach"; revision: string; checked_at: string; enabled: boolean; paused_until: string | null;
  watching: boolean; can_watch: boolean; contacts: Contact[]; writable: boolean;
};
export type ReminderSource = Pick<Note, "id" | "revision" | "handle">;

const day = 86_400_000;
const date = (value: string) => typeof value === "string" && Number.isFinite(Date.parse(value));
const minute = (value: number) => Number.isInteger(value) && value >= 0 && value < 1440;
const span = (start: number, end: number) => (end + 1440 - start) % 1440;
const zone = (value: string, max: number) => typeof value === "string" && value.length <= max
  && value.split("/").every(part => /^[a-zA-Z0-9_+-]+$/.test(part));

export function extendsQuietHours(row: Contact, from: number, until: number) {
  const prior = span(row.from_minute, row.until_minute);
  const extended = span(from, until);
  return minute(from) && minute(until) && extended > prior && span(from, row.from_minute) + prior <= extended;
}

export function inspectControls(view: Scheduling | Outreach, command: ManagementCommand, previous?: Management, note?: ReminderSource) {
  if (!date(view.checked_at)) throw Error();
  const checked = Date.parse(view.checked_at);
  if (view.status === "outreach") {
    if (command.op !== "outreach" || typeof view.enabled !== "boolean" || typeof view.can_watch !== "boolean"
      || typeof view.watching !== "boolean" || (view.watching && !view.can_watch) || (view.can_watch && !view.writable)
      || (view.paused_until !== null && (!date(view.paused_until) || Date.parse(view.paused_until) < checked))
      || !Array.isArray(view.contacts) || view.contacts.length > 8 || (!view.enabled && view.contacts.length > 0)
      || new Set(view.contacts.map(row => row.handle)).size !== view.contacts.length
      || view.contacts.some(row => !isToken(row.handle) || "id" in row || !minute(row.from_minute)
        || !minute(row.until_minute) || row.from_minute === row.until_minute || !zone(row.time_zone, 96)
        || !date(row.expires_at) || Date.parse(row.expires_at) <= checked || Date.parse(row.expires_at) > checked + day)) throw Error();
    return;
  }
  if (!view.writable || !date(view.expires_at) || Date.parse(view.expires_at) <= checked
    || !Array.isArray(view.rows) || view.rows.length > 20 || (view.more !== null && (!isToken(view.more) || view.rows.length < 20))
    || view.rows.some(row => !schedule(row) || !isToken(row.handle) || typeof row.busy !== "boolean"
      || Date.parse(row.expires_at) > Date.parse(view.expires_at))
    || new Set(view.rows.map(row => row.handle)).size !== view.rows.length
    || new Set(view.rows.map(row => row.id)).size !== view.rows.length) throw Error();
  if (command.op === "scheduling") {
    if (command.note === null ? view.note !== null : !note || note.handle !== command.note
      || view.note?.id !== note.id || view.note?.revision !== note.revision) throw Error();
  } else if (command.op !== "more" || previous?.status !== "scheduling"
    || previous.note?.id !== view.note?.id || previous.note?.revision !== view.note?.revision) throw Error();
}

export function permittedControl(page: Scheduling | Outreach, change: Change) {
  const now = Date.parse(page.checked_at);
  if (!page.writable) return false;
  if (page.status === "outreach") {
    switch (change.kind) {
      case "watch_inbox": return page.can_watch && typeof change.enabled === "boolean" && change.enabled !== page.watching;
      case "pause_outreach":
        return page.enabled && date(change.until) && Date.parse(change.until) <= now + day
          && Date.parse(change.until) > (page.paused_until ? Date.parse(page.paused_until) : now);
      case "stop_outreach": return page.enabled;
      case "withdraw_contact":
      case "quiet_hours": {
        const row = page.contacts.find(item => item.handle === change.handle);
        return page.enabled && !!row && (change.kind === "withdraw_contact"
          || extendsQuietHours(row, change.from_minute, change.until_minute));
      }
      default: return false;
    }
  }
  if (change.kind === "remind") {
    const due = Date.parse(change.due_at), expiry = Date.parse(change.expires_at);
    return !!page.note && noteId(change.id) && !page.rows.some(row => row.id === change.id)
      && zone(change.time_zone, 80) && due > now && expiry > due
      && expiry <= Math.min(Date.parse(page.expires_at), now + 366 * day);
  }
  if (change.kind !== "pause_schedule" && change.kind !== "cancel_schedule" && change.kind !== "snooze") return false;
  const item = page.rows.find(row => row.handle === change.handle);
  if (!item || item.busy || Date.parse(item.expires_at) <= now) return false;
  if (item.status === "paused") return change.kind === "cancel_schedule";
  if (item.status !== "scheduled") return false;
  if (change.kind !== "snooze") return true;
  return item.kind === "reminder" && !!item.next_due && Date.parse(change.due_at) > Math.max(now, Date.parse(item.next_due))
    && Date.parse(change.due_at) < Date.parse(item.expires_at);
}

export function matchesSchedule(row: Schedule, change: Change, prior: Management | undefined) {
  if (!schedule(row) || prior?.status !== "scheduling") return false;
  if (change.kind === "remind") {
    return row.id === change.id && row.kind === "reminder" && row.status === "scheduled" && row.revision === "1"
      && row.runs === 0 && row.time_zone === change.time_zone && !!row.next_due
      && Date.parse(row.next_due) === Date.parse(change.due_at) && Date.parse(row.expires_at) === Date.parse(change.expires_at);
  }
  if (change.kind !== "pause_schedule" && change.kind !== "cancel_schedule" && change.kind !== "snooze") return false;
  const original = prior.rows.find(item => item.handle === change.handle);
  if (!original || original.id !== row.id || original.kind !== row.kind || BigInt(original.revision) + 1n !== BigInt(row.revision)) return false;
  if (change.kind === "pause_schedule") return row.status === "paused";
  if (change.kind === "cancel_schedule") return row.status === "cancelled" && row.next_due === null;
  return row.status === "scheduled" && !!row.next_due && Date.parse(change.due_at) === Date.parse(row.next_due);
}
