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
  | { kind: "stop_outreach" }
  | { kind: "create_reminder"; id: string; timing: AutomationTiming }
  | { kind: "create_research"; id: string; url: string; term: string; timing: AutomationTiming; notify_changes: boolean }
  | { kind: "edit_automation"; handle: string; timing: AutomationTiming | null; note: boolean;
      url: string | null; term: string | null; notify_changes: boolean | null }
  | { kind: "resume_automation"; handle: string; expires_at: string | null }
  | { kind: "decide_website"; handle: string; host: string; allow: boolean }
  | { kind: "run_automation"; handle: string };

export const weekdays = {
  monday: "Montag", tuesday: "Dienstag", wednesday: "Mittwoch", thursday: "Donnerstag",
  friday: "Freitag", saturday: "Samstag", sunday: "Sonntag",
};
export type Weekday = keyof typeof weekdays;
export type AutomationRule = { kind: "daily" } | { kind: "weekdays"; days: Weekday[] } | { kind: "month_day"; day: number };
export type AutomationTiming =
  | { kind: "once"; due_at: string; time_zone: string; expires_at: string }
  | { kind: "interval"; first_due: string; time_zone: string; seconds: number; max_runs: number; expires_at: string }
  | { kind: "calendar"; starts_at: string; expires_at: string; recurrence: {
      time_zone: string; rule: AutomationRule; wall_minute: number; jitter_seconds: number;
      end: { kind: "until"; date: string } | { kind: "count"; runs: number };
    } };
export const automationKinds = {
  reminder: "Erinnerung", research: "Seitenprüfung", setup_health: "Einrichtungsprüfung",
  persona_anniversary: "Jahrestag", briefing: "Überblick", reflect: "Reflexion", goal_revisit: "Zielprüfung",
  survey: "Themenrecherche",
};
export const automationStates = {
  scheduled: "Geplant", paused: "Pausiert", cancelled: "Abgebrochen", finished: "Abgeschlossen", expired: "Abgelaufen",
  source_changed: "Quelle geändert", source_forgotten: "Quelle gelöscht", revoked: "Widerrufen",
};
// The host leaves out values it does not know. Unknown is never zero.
export type AutomationEntry = {
  id: string; revision: string; kind: keyof typeof automationKinds; status: keyof typeof automationStates;
  timing: AutomationTiming; next_due?: string; runs: number; last_run_at?: string; last_change?: boolean; skipped?: number;
  source?: { note: string; revision: string }; url?: string; term?: string; notify_changes?: boolean;
  busy: boolean; can_edit: boolean; can_resume: boolean; pending_domains?: string[];
};
export type AutomationItem = AutomationEntry & { handle: string };
export type Automation = {
  status: "automation"; checked_at: string; expires_at: string; rows: AutomationItem[];
  note: { id: string; revision: string } | null; more: string | null; writable: boolean;
  rights: { reminders: boolean; research: boolean; save_results: boolean };
};
export type AutomationDetails = {
  next: string[];
  research: { url: string; method: "get"; interval_seconds?: number; daily_requests: number; daily_limit: number; ends_at: string } | null;
};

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

const whole = (value: unknown, min: number, max: number) => Number.isInteger(value) && (value as number) >= min && (value as number) <= max;
const known = (names: object, key: unknown) => typeof key === "string" && Object.hasOwn(names, key);
const counter = (value: unknown) => typeof value === "string" && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) <= 18446744073709551615n;
const optional = <T,>(value: T | undefined, valid: (value: T) => boolean) => value === undefined || valid(value);
const plain = (value: unknown, max: number, multiline = false) => typeof value === "string" && !!value.trim()
  && new TextEncoder().encode(value).length <= max && (multiline || !/[\t\n]/.test(value))
  && !/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u206f]/u.test(value);
const term = (value: unknown) => plain(value, 128) && value === (value as string).trim();
const page = (value: unknown) => typeof value === "string" && value.length <= 2048
  && /^https:\/\/[!-~]+$/.test(value) && /^https:\/\/[^/@?#\\]+(?:\/[^?#\\]*)?$/.test(value);

/** The exact address the host compares, or an empty string if it can never be approved. */
export function pageUrl(value: string) {
  try {
    const url = new URL(value.trim());
    const exact = !url.username && !url.password && !/[?#\\]/.test(value) && !url.port;
    return exact && page(url.href) ? url.href : "";
  } catch {
    return "";
  }
}

export function timingZone(timing: AutomationTiming) {
  return timing.kind === "calendar" ? timing.recurrence.time_zone : timing.time_zone;
}

function rule(value: AutomationRule) {
  if (value?.kind === "daily") return true;
  if (value?.kind === "month_day") return whole(value.day, 1, 31);
  if (value?.kind !== "weekdays" || !Array.isArray(value.days) || !value.days.length) return false;
  const order = Object.keys(weekdays);
  const days = value.days.map(name => order.indexOf(name));
  return days.every((day, index) => day > (days[index - 1] ?? -1));
}

function validTiming(timing: AutomationTiming) {
  if (!timing || !date(timing.expires_at)) return false;
  const end = Date.parse(timing.expires_at);
  switch (timing.kind) {
    case "once": return date(timing.due_at) && Date.parse(timing.due_at) < end && zone(timing.time_zone, 80);
    case "interval":
      return date(timing.first_due) && Date.parse(timing.first_due) < end && zone(timing.time_zone, 80)
        && whole(timing.seconds, 300, 7_776_000) && whole(timing.max_runs, 2, 64);
    case "calendar": {
      const calendar = timing.recurrence;
      return date(timing.starts_at) && Date.parse(timing.starts_at) < end && !!calendar && zone(calendar.time_zone, 80)
        && rule(calendar.rule) && minute(calendar.wall_minute) && whole(calendar.jitter_seconds, 0, 3600)
        && (calendar.end?.kind === "count" ? whole(calendar.end.runs, 2, 366)
          : calendar.end?.kind === "until" && /^\d{4}-\d{2}-\d{2}$/.test(calendar.end.date) && date(calendar.end.date));
    }
    default: return false;
  }
}

// A reminder is exact and never has a fixed interval. A check always repeats.
function suits(timing: AutomationTiming, research: boolean) {
  return research ? timing.kind !== "once"
    : timing.kind === "once" || timing.kind === "calendar" && timing.recurrence.jitter_seconds === 0;
}

function sameRule(left: AutomationRule, right: AutomationRule) {
  return left.kind === right.kind
    && (left.kind !== "month_day" || right.kind === "month_day" && left.day === right.day)
    && (left.kind !== "weekdays" || right.kind === "weekdays" && left.days.join() === right.days.join());
}

const instant = (left: string, right: string) => Date.parse(left) === Date.parse(right);

/** The host may answer a calendar rule with its first occurrence as the start. */
function fulfils(stored: AutomationTiming, wanted: AutomationTiming) {
  if (!instant(stored.expires_at, wanted.expires_at) || timingZone(stored) !== timingZone(wanted)) return false;
  if (stored.kind === "once") return wanted.kind === "once" && instant(stored.due_at, wanted.due_at);
  if (stored.kind === "interval") {
    return wanted.kind === "interval" && instant(stored.first_due, wanted.first_due)
      && stored.seconds === wanted.seconds && stored.max_runs === wanted.max_runs;
  }
  if (wanted.kind !== "calendar" || Date.parse(stored.starts_at) < Date.parse(wanted.starts_at)) return false;
  const left = stored.recurrence, right = wanted.recurrence;
  return left.wall_minute === right.wall_minute && left.jitter_seconds === right.jitter_seconds && sameRule(left.rule, right.rule)
    && (left.end.kind === "count" ? right.end.kind === "count" && left.end.runs === right.end.runs
      : right.end.kind === "until" && left.end.date === right.end.date);
}

function validEntry(row: AutomationEntry) {
  if (!row || !noteId(row.id) || !counter(row.revision) || !known(automationKinds, row.kind) || !known(automationStates, row.status)
    || !validTiming(row.timing)) return false;
  const active = row.status === "scheduled" || row.status === "paused";
  const research = row.kind === "research";
  return (row.kind !== "reminder" || suits(row.timing, false)) && whole(row.runs, 0, 65535)
    && optional(row.next_due, due => active && date(due) && Date.parse(due) < Date.parse(row.timing.expires_at))
    && (row.runs > 0) === (row.last_run_at !== undefined) && optional(row.last_run_at, date)
    && optional(row.last_change, changed => typeof changed === "boolean" && row.runs > 0)
    && optional(row.skipped, skipped => whole(skipped, 0, 4294967295))
    && optional(row.source, source => noteId(source.note) && counter(source.revision))
    && (row.url !== undefined) === research && optional(row.url, page)
    && (row.term !== undefined) === research && optional(row.term, term)
    && optional(row.notify_changes, notify => typeof notify === "boolean")
    && [row.busy, row.can_edit, row.can_resume].every(flag => typeof flag === "boolean")
    && (!row.can_edit || active && !row.busy)
    && (!row.can_resume || !row.busy && (row.status === "paused" || row.status === "expired"))
    && optional(row.pending_domains, hosts => row.kind === "survey" && row.status === "scheduled"
      && Array.isArray(hosts) && whole(hosts.length, 1, 4) && new Set(hosts).size === hosts.length
      && hosts.every(host => typeof host === "string" && host.length <= 253 && /^[a-z0-9-]+(\.[a-z0-9-]+)+$/.test(host)));
}

function manages(view: Automation, kind: AutomationEntry["kind"]) {
  return kind === "research" || kind === "survey" ? view.rights.research : view.rights.reminders;
}

/** One more run beside the regular dates. Only the host knows whether an approved run would remain. */
export function canRunNow(view: Automation, row: AutomationEntry) {
  return row.status === "scheduled" && !row.busy && row.timing.kind !== "once" && manages(view, row.kind);
}

export function inspectAutomation(view: Automation, command: ManagementCommand, previous?: Management) {
  const rights = view.rights;
  if (!rights || [rights.reminders, rights.research, rights.save_results].some(right => typeof right !== "boolean")
    || view.writable !== (rights.reminders || rights.research) || !date(view.checked_at) || !date(view.expires_at)
    || Date.parse(view.expires_at) <= Date.parse(view.checked_at)
    || !Array.isArray(view.rows) || view.rows.length > 10 || (view.more !== null && (!isToken(view.more) || view.rows.length < 10))
    || view.rows.some(row => !validEntry(row) || !isToken(row.handle)
      || (row.status === "scheduled" || row.status === "paused") && Date.parse(row.timing.expires_at) > Date.parse(view.expires_at)
      || (row.can_edit || row.can_resume) && !manages(view, row.kind))
    || new Set(view.rows.map(row => row.handle)).size !== view.rows.length
    || new Set(view.rows.map(row => row.id)).size !== view.rows.length
    || view.note !== null && (!noteId(view.note.id) || !counter(view.note.revision))) throw Error();
  const prior = previous?.status === "automation" || previous?.status === "scheduling" ? previous.note : null;
  const same = view.note !== null && prior?.id === view.note.id && prior.revision === view.note.revision;
  // Opening this page keeps the opened note at most as long as its lease.
  if (command.op === "automation" ? view.note !== null && !same
    : command.op !== "more" || previous?.status !== "automation" || !(same || view.note === null && prior === null)) throw Error();
}

export function permittedAutomation(view: Automation, change: Change) {
  const now = Date.parse(view.checked_at);
  const ends = (value: string) => date(value) && Date.parse(value) > now && Date.parse(value) <= Date.parse(view.expires_at);
  const timed = (timing: AutomationTiming, research: boolean) => validTiming(timing) && suits(timing, research) && ends(timing.expires_at);
  if (!view.writable) return false;
  if (change.kind === "create_reminder" || change.kind === "create_research") {
    const research = change.kind === "create_research";
    if (!view.note || !noteId(change.id) || view.rows.some(row => row.id === change.id) || !timed(change.timing, research)) return false;
    if (change.timing.kind === "once" && Date.parse(change.timing.due_at) <= now
      || change.timing.kind === "interval" && Date.parse(change.timing.first_due) <= now) return false;
    return change.kind === "create_research"
      ? view.rights.research && page(change.url) && term(change.term) && typeof change.notify_changes === "boolean"
      : view.rights.reminders;
  }
  if (change.kind === "decide_website") {
    const row = view.rows.find(item => item.handle === change.handle);
    // A requested run keeps the schedule busy until this answer.
    return !!row && manages(view, row.kind) && typeof change.allow === "boolean"
      && !!row.pending_domains?.includes(change.host);
  }
  if (change.kind === "run_automation") {
    const row = view.rows.find(item => item.handle === change.handle);
    return !!row && canRunNow(view, row);
  }
  if (change.kind !== "edit_automation" && change.kind !== "resume_automation") return false;
  const row = view.rows.find(item => item.handle === change.handle);
  if (!row || !manages(view, row.kind)) return false;
  if (change.kind === "resume_automation") {
    return row.can_resume && (change.expires_at === null ? row.status === "paused" : ends(change.expires_at));
  }
  const research = row.kind === "research";
  return row.can_edit && typeof change.note === "boolean" && (!change.note || !!view.note)
    && (change.note || change.timing !== null || change.url !== null || change.term !== null || change.notify_changes !== null)
    && (change.timing === null || timed(change.timing, research))
    && (research || change.url === null && change.term === null && change.notify_changes === null)
    && (change.url === null || page(change.url)) && (change.term === null || term(change.term))
    && (change.notify_changes === null || typeof change.notify_changes === "boolean");
}

/** Exact use of one page by a page check, and none for every other kind. */
function egress(use: AutomationDetails["research"], kind: AutomationEntry["kind"], url: string | undefined,
  timing: AutomationTiming, end: string) {
  if (kind !== "research") return use === null;
  return !!use && page(use.url) && use.url === url && use.method === "get"
    && use.interval_seconds === (timing.kind === "interval" ? timing.seconds : undefined)
    && whole(use.daily_limit, 1, 65535) && whole(use.daily_requests, 1, use.daily_limit) && date(use.ends_at) && instant(use.ends_at, end);
}

/** The confirmation shows either the exact message or the complete network use, never a part of it. */
export function inspectReview(details: AutomationDetails | undefined, message: string | undefined, view: Automation, change: Change) {
  if (change.kind === "decide_website") {
    return permittedAutomation(view, change) && !!details && Array.isArray(details.next)
      && !details.next.length && details.research === null && message === undefined;
  }
  if (change.kind === "run_automation") {
    // The regular dates stay, so the host names no new one.
    const row = view.rows.find(item => item.handle === change.handle);
    return !!row && permittedAutomation(view, change) && !!details && Array.isArray(details.next) && !details.next.length
      && (row.kind === "reminder" ? plain(message, 4096, true) : message === undefined)
      && egress(details.research, row.kind, row.url, row.timing, row.timing.expires_at);
  }
  if (change.kind !== "create_reminder" && change.kind !== "create_research"
    && change.kind !== "edit_automation" && change.kind !== "resume_automation") return false;
  const row = "handle" in change ? view.rows.find(item => item.handle === change.handle) : undefined;
  const kind = change.kind === "create_reminder" ? "reminder" : change.kind === "create_research" ? "research" : row?.kind;
  const timing = "timing" in change && change.timing ? change.timing : row?.timing;
  if (!details || !kind || !timing || !Array.isArray(details.next) || !whole(details.next.length, 1, 3)) return false;
  const end = change.kind === "resume_automation" && change.expires_at || timing.expires_at;
  if (details.next.some((next, index) => !date(next) || Date.parse(next) >= Date.parse(end)
    || Date.parse(next) <= Date.parse(details.next[index - 1] ?? view.checked_at))) return false;
  if (kind === "reminder" ? !plain(message, 4096, true) : message !== undefined) return false;
  const url = "url" in change && change.url ? change.url : row?.url;
  return egress(details.research, kind, url, timing, end);
}

export function matchesAutomation(row: AutomationEntry, change: Change, prior: Management | undefined) {
  if (!validEntry(row) || prior?.status !== "automation") return false;
  if (change.kind === "create_reminder" || change.kind === "create_research") {
    return row.id === change.id && row.revision === "1" && row.status === "scheduled" && row.runs === 0
      && row.source?.note === prior.note?.id && row.source?.revision === prior.note?.revision && fulfils(row.timing, change.timing)
      && (change.kind === "create_reminder" ? row.kind === "reminder"
        : row.kind === "research" && row.url === change.url && row.term === change.term && row.notify_changes === change.notify_changes);
  }
  if (change.kind === "decide_website") {
    const shown = prior.rows.find(item => item.handle === change.handle);
    return !!shown && shown.id === row.id && row.kind === "survey" && shown.revision === row.revision
      && !row.pending_domains?.includes(change.host);
  }
  if (change.kind === "run_automation") {
    const shown = prior.rows.find(item => item.handle === change.handle);
    return !!shown && shown.id === row.id && shown.kind === row.kind && BigInt(shown.revision) + 1n === BigInt(row.revision)
      && row.status === "scheduled" && row.busy && row.next_due === shown.next_due && row.runs === shown.runs
      && row.url === shown.url && row.term === shown.term;
  }
  if (change.kind !== "edit_automation" && change.kind !== "resume_automation") return false;
  const original = prior.rows.find(item => item.handle === change.handle);
  if (!original || original.id !== row.id || original.kind !== row.kind || BigInt(original.revision) + 1n !== BigInt(row.revision)) return false;
  if (change.kind === "resume_automation") {
    return row.status === "scheduled" && row.url === original.url && row.term === original.term
      && instant(row.timing.expires_at, change.expires_at ?? original.timing.expires_at);
  }
  const source = change.note ? prior.note && { note: prior.note.id, revision: prior.note.revision } : original.source;
  return row.status === original.status && fulfils(row.timing, change.timing ?? original.timing)
    && row.source?.note === source?.note && row.source?.revision === source?.revision
    && row.url === (change.url ?? original.url) && row.term === (change.term ?? original.term)
    && row.notify_changes === (change.notify_changes ?? original.notify_changes);
}
