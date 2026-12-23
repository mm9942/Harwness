import { describe, expect, it } from "vitest";
import { readManagement, deviceRequired } from "../assistantManagement";
import {
  extendsQuietHours, permittedAutomation, permittedControl,
  type Automation, type AutomationEntry, type Outreach, type Scheduling,
} from "../assistantControls";

const source = { handle: "1".repeat(64), id: "original", revision: "9007199254740997" };
const handle = "2".repeat(64);
const review = { status: "review", review: "3".repeat(64), device: true, fingerprint: "4".repeat(64), valid_ms: 10_000 };
const base = { writable: true, valid_ms: 80_000, checked_at: "2026-04-04T08:45:00Z" };
const item = {
  handle, busy: false, id: "reminder", kind: "reminder" as const, revision: "34", status: "scheduled" as const,
  time_zone: "Europe/Berlin", next_due: "2026-04-04T10:00:00Z", expires_at: "2026-04-05T08:00:00Z",
  last_change: null, runs: 0, last_run_at: null,
};
const schedules = {
  ...base, status: "scheduling", expires_at: "2026-04-07T08:00:00Z",
  rows: [item], more: null, note: { id: source.id, revision: source.revision },
} satisfies Scheduling & typeof base;
const contact = {
  handle, from_minute: 1320, until_minute: 420, time_zone: "Europe/Berlin", expires_at: "2026-04-04T17:00:00Z",
};
const policy = {
  ...base, status: "outreach", revision: "9007199254740997", enabled: true, paused_until: null,
  watching: false, can_watch: true, contacts: [contact],
} satisfies Outreach & typeof base;

describe("authorized schedules and existing contacts", () => {
  it("binds the exact opened note through review and rejects a different committed date", () => {
    const inspect = { op: "scheduling", note: source.handle } as const;
    expect(() => readManagement(schedules, inspect)).toThrow();
    expect(() => readManagement(schedules, inspect, undefined, { ...source, revision: "9" })).toThrow();
    const previous = readManagement(schedules, inspect, undefined, source);
    const change = {
      kind: "remind", id: "new", due_at: item.next_due, expires_at: item.expires_at, time_zone: item.time_zone,
    } as const;
    const prepare = { op: "preview", change } as const;
    expect(() => readManagement(review, prepare, previous)).toThrow();
    expect(() => readManagement({ ...review, message: "x".repeat(4097) }, prepare, previous)).toThrow();
    const ready = readManagement({ ...review, message: "Die genaue Nachricht" }, prepare, previous);
    const apply = { op: "apply", change, review: review.review } as const;
    const saved = { status: "applied", revision: "1", scheduled: { ...item, id: "new", revision: "1" } };
    expect(() => readManagement({ ...saved, scheduled: { ...saved.scheduled, next_due: "2026-04-04T11:00:00Z" } }, apply, ready)).toThrow();
    expect(readManagement(saved, apply, ready)).toMatchObject(saved);
  });

  it("rejects reserved schedules, stale and late snoozes, and arbitrary non-reminder targets", () => {
    const change = { kind: "snooze", handle, due_at: "2026-04-04T13:00:00Z" } as const;
    expect(permittedControl(schedules, change)).toBe(true);
    for (const due_at of [item.next_due, item.expires_at, "2026-04-04T09:00:00Z"]) {
      expect(permittedControl(schedules, { ...change, due_at })).toBe(false);
    }
    for (const row of [{ ...item, busy: true }, { ...item, status: "paused" as const }, { ...item, kind: "research" as const }]) {
      expect(permittedControl({ ...schedules, rows: [row] }, change)).toBe(false);
    }
    expect(deviceRequired({ kind: "cancel_schedule", handle })).toBe(true);
    expect(deviceRequired(change)).toBe(false);
    expect(permittedControl({ ...schedules, rows: [{ ...item, busy: true }] }, { kind: "pause_schedule", handle })).toBe(false);
  });

  it("only extends a quiet interval and retains all minutes around midnight", () => {
    expect(extendsQuietHours(contact, 1300, 420)).toBe(true);
    expect(extendsQuietHours(contact, 1320, 421)).toBe(true);
    for (const [from, to] of [[1320, 420], [1321, 560], [880, 300], [720, 720], [1440, 600], [-1, 400]] as const) {
      expect(extendsQuietHours(contact, from, to)).toBe(false);
    }
    const change = { kind: "quiet_hours", handle, from_minute: 1300, until_minute: 480 } as const;
    const command = { op: "preview", change } as const;
    const page = readManagement(policy, { op: "outreach" });
    expect(() => readManagement({ ...policy, contacts: [{ ...contact, id: handle }] }, { op: "outreach" })).toThrow();
    const prepared = readManagement({ ...review, device: false }, command, page);
    const apply = { op: "apply", change, review: review.review } as const;
    expect(() => readManagement({ status: "applied", revision: policy.revision }, apply, prepared)).toThrow();
    expect(readManagement({ status: "applied", revision: "9007199254740998" }, apply, prepared)).toMatchObject({ status: "applied" });
  });

  it("cannot enable a watch without its independent right or shorten an existing pause", () => {
    const watch = { kind: "watch_inbox", enabled: true } as const;
    expect(deviceRequired(watch)).toBe(true);
    expect(permittedControl({ ...policy, can_watch: false }, watch)).toBe(false);
    expect(permittedControl({ ...policy, watching: true }, watch)).toBe(false);
    expect(permittedControl({ ...policy, enabled: false, contacts: [] }, watch)).toBe(true);
    const paused = { ...policy, paused_until: "2026-04-04T10:00:00Z" };
    expect(permittedControl(paused, { kind: "pause_outreach", until: "2026-04-04T09:59:00Z" })).toBe(false);
    expect(permittedControl(paused, { kind: "pause_outreach", until: "2026-04-05T08:46:00Z" })).toBe(false);
    expect(permittedControl(paused, { kind: "pause_outreach", until: "2026-04-04T13:00:00Z" })).toBe(true);
  });
});

const timing = {
  kind: "once", due_at: "2026-04-04T10:00:00Z", time_zone: "Europe/Berlin", expires_at: "2026-04-05T08:00:00Z",
} as const;
const hourly = {
  kind: "interval", first_due: "2026-04-04T10:00:00Z", time_zone: "Europe/Berlin", seconds: 3600, max_runs: 5,
  expires_at: "2026-04-05T08:00:00Z",
} as const;
const origin = { note: source.id, revision: source.revision };
const reminder = {
  id: "reminder", revision: "34", kind: "reminder", status: "scheduled", timing, next_due: timing.due_at, runs: 0,
  source: origin, busy: false, can_edit: true, can_resume: false,
} satisfies AutomationEntry;
const watch = {
  id: "watch", revision: "7", kind: "research", status: "scheduled", timing: hourly, next_due: hourly.first_due, runs: 0,
  source: origin, url: "https://example.org/news", term: "strike", notify_changes: true, busy: false, can_edit: true, can_resume: false,
} satisfies AutomationEntry;
const automations = {
  ...base, status: "automation", expires_at: "2026-04-07T08:00:00Z", rights: { reminders: true, research: true, save_results: false },
  rows: [{ ...reminder, handle }, { ...watch, handle: "5".repeat(64) }], more: null, note: { id: source.id, revision: source.revision },
} satisfies Automation & typeof base;
const opened = (view: unknown = automations) => readManagement(view, { op: "automation" },
  readManagement(schedules, { op: "scheduling", note: source.handle }, undefined, source));
const remind = { kind: "create_reminder", id: "new", timing } as const;
const research = {
  kind: "create_research", id: "new", url: watch.url, term: watch.term, timing: hourly, notify_changes: true,
} as const;
const network = {
  url: watch.url, method: "get", interval_seconds: 3600, daily_requests: 5, daily_limit: 24, ends_at: hourly.expires_at,
};
const details = { next: [hourly.first_due, "2026-04-04T11:00:00Z"], research: network };
const daily = {
  kind: "calendar", starts_at: "2026-04-04T10:00:00Z", expires_at: "2026-04-06T08:00:00Z",
  recurrence: {
    time_zone: "Europe/Berlin", rule: { kind: "daily" }, wall_minute: 720, jitter_seconds: 0, end: { kind: "count", runs: 2 },
  },
} as const;
const topic = {
  id: "topic", revision: "9", kind: "survey", status: "scheduled", timing: hourly, next_due: hourly.first_due, runs: 0,
  source: origin, busy: true, can_edit: false, can_resume: false, pending_domains: ["example.org", "news.example.org"],
} satisfies AutomationEntry;
const watchHandle = "5".repeat(64), topicHandle = "6".repeat(64);
const repeating = {
  ...automations,
  rows: [
    { ...reminder, timing: daily, next_due: daily.starts_at, handle }, { ...watch, handle: watchHandle },
    { ...topic, handle: topicHandle },
  ],
} satisfies Automation & typeof base;
const runReminder = { kind: "run_automation", handle } as const;
const runWatch = { kind: "run_automation", handle: watchHandle } as const;

describe("reminders and page checks with their own rights", () => {
  it("continues only with the opened note and keeps both rights apart", () => {
    const inspect = { op: "automation" } as const;
    expect(() => readManagement(automations, inspect)).toThrow();
    expect(opened()).toMatchObject({ status: "automation" });
    expect(() => readManagement({ ...automations, note: { ...automations.note, id: "foreign" } }, inspect, opened())).toThrow();
    const reminders = { ...automations, rights: { ...automations.rights, research: false } };
    expect(() => readManagement(reminders, inspect, opened())).toThrow();
    expect(permittedAutomation(reminders, research)).toBe(false);
    expect(permittedAutomation(reminders, remind)).toBe(true);
    const checks = { ...automations, rights: { ...automations.rights, reminders: false } };
    expect(permittedAutomation(checks, research)).toBe(true);
    expect(permittedAutomation(checks, remind)).toBe(false);
  });

  it("resumes an expired schedule only with a new end within the grant", () => {
    const expired = {
      ...automations,
      rows: [{ ...reminder, handle, status: "expired" as const, next_due: undefined, can_edit: false, can_resume: true }],
    };
    for (const expires_at of [null, "2026-04-04T08:45:00Z", "2026-04-08T08:00:00Z"]) {
      expect(permittedAutomation(expired, { kind: "resume_automation", handle, expires_at })).toBe(false);
    }
    expect(permittedAutomation(expired, { kind: "resume_automation", handle, expires_at: "2026-04-06T08:00:00Z" })).toBe(true);
  });

  it("shows the complete network use of a page check and accepts only that result", () => {
    const prepare = { op: "preview", change: research } as const;
    for (const answer of [
      {}, { details: { ...details, research: null } }, { details, message: "Text" },
      { details: { ...details, research: { ...network, url: "https://example.org/other" } } },
    ]) {
      expect(() => readManagement({ ...review, ...answer }, prepare, opened())).toThrow();
    }
    const ready = readManagement({ ...review, details }, prepare, opened());
    expect(ready).toMatchObject({ review: { details } });
    const apply = { op: "apply", change: research, review: review.review } as const;
    const created = { ...watch, id: "new", revision: "1" };
    const saved = { status: "applied", revision: "1", automation: created };
    expect(readManagement(saved, apply, ready)).toMatchObject(saved);
    for (const automation of [
      undefined, { ...created, revision: "2" }, { ...created, url: "https://example.org/other" },
      { ...created, timing: { ...hourly, seconds: 7200 } },
    ]) {
      expect(() => readManagement({ ...saved, automation }, apply, ready)).toThrow();
    }
  });

  it("shows the exact message of a reminder and no network use", () => {
    const prepare = { op: "preview", change: remind } as const;
    const local = { next: [timing.due_at], research: null };
    expect(() => readManagement({ ...review, details: local }, prepare, opened())).toThrow();
    expect(() => readManagement({ ...review, message: "Text", details: { ...local, research: network } }, prepare, opened())).toThrow();
    expect(readManagement({ ...review, message: "Text", details: local }, prepare, opened()))
      .toMatchObject({ review: { message: "Text", details: local } });
  });

  it("always requires the device", () => {
    for (const change of [
      remind, research,
      { kind: "edit_automation", handle, timing: null, note: false, url: null, term: "other", notify_changes: null },
      { kind: "resume_automation", handle, expires_at: null },
    ] as const) {
      expect(deviceRequired(change)).toBe(true);
    }
    expect(() => readManagement({ ...review, device: false, details }, { op: "preview", change: research }, opened())).toThrow();
  });
});

describe("an extra run and a waiting website decision", () => {
  it("runs only a free repeating schedule with its own right", () => {
    expect(permittedAutomation(repeating, runReminder)).toBe(true);
    expect(permittedAutomation(repeating, runWatch)).toBe(true);
    for (const row of [
      reminder, { ...watch, busy: true, can_edit: false }, { ...watch, status: "paused" as const },
    ]) {
      expect(permittedAutomation({ ...automations, rows: [{ ...row, handle }] }, runReminder)).toBe(false);
    }
    const reminders = { ...repeating, rights: { ...repeating.rights, research: false } };
    expect(permittedAutomation(reminders, runWatch)).toBe(false);
    expect(permittedAutomation(reminders, runReminder)).toBe(true);
    const checks = { ...repeating, rights: { ...repeating.rights, reminders: false } };
    expect(permittedAutomation(checks, runReminder)).toBe(false);
    expect(permittedAutomation(checks, runWatch)).toBe(true);
    expect(permittedAutomation(repeating, { ...runWatch, handle: "7".repeat(64) })).toBe(false);
  });

  it("reviews an extra run without next dates and with the exact message or network use", () => {
    const spoken = { next: [], research: null }, used = { next: [], research: network };
    const message = { op: "preview", change: runReminder } as const;
    expect(readManagement({ ...review, message: "Text", details: spoken }, message, opened(repeating)))
      .toMatchObject({ review: { message: "Text", details: spoken } });
    for (const answer of [
      { message: "Text" }, { details: spoken }, { message: "Text", details: used },
      { message: "Text", details: { ...spoken, next: [daily.starts_at] } },
    ]) {
      expect(() => readManagement({ ...review, ...answer }, message, opened(repeating))).toThrow();
    }
    const check = { op: "preview", change: runWatch } as const;
    expect(readManagement({ ...review, details: used }, check, opened(repeating))).toMatchObject({ review: { details: used } });
    for (const answer of [
      {}, { details: spoken }, { details: used, message: "Text" }, { details: { ...used, next: [hourly.first_due] } },
      { details: { ...used, research: { ...network, url: "https://example.org/other" } } },
      { details: { ...used, research: { ...network, ends_at: "2026-04-05T07:00:00Z" } } },
    ]) {
      expect(() => readManagement({ ...review, ...answer }, check, opened(repeating))).toThrow();
    }
  });

  it("accepts an extra run only as the busy next revision of the shown row", () => {
    const ready = readManagement({ ...review, details: { next: [], research: network } },
      { op: "preview", change: runWatch }, opened(repeating));
    const apply = { op: "apply", change: runWatch, review: review.review } as const;
    const started = { ...watch, revision: "8", busy: true, can_edit: false };
    const applied = (automation: AutomationEntry) =>
      readManagement({ status: "applied", revision: automation.revision, automation }, apply, ready);
    expect(applied(started)).toMatchObject({ status: "applied", revision: "8", automation: started });
    for (const wrong of [
      { ...started, busy: false }, { ...started, revision: "7" }, { ...started, revision: "9" }, { ...started, id: "other" },
      { ...started, status: "paused" as const }, { ...started, next_due: "2026-04-04T11:00:00Z" },
      { ...started, runs: 1, last_run_at: "2026-04-04T08:45:00Z" },
    ]) {
      expect(() => applied(wrong)).toThrow();
    }
  });

  it("decides a pending website while the topic research is busy", () => {
    const change = { kind: "decide_website", handle: topicHandle, host: "example.org", allow: true } as const;
    expect(permittedAutomation(repeating, change)).toBe(true);
    expect(permittedAutomation(repeating, { ...change, allow: false })).toBe(true);
    // The same busy row takes no extra run.
    expect(permittedAutomation(repeating, { kind: "run_automation", handle: topicHandle })).toBe(false);
    expect(permittedAutomation(repeating, { ...change, host: "other.example" })).toBe(false);
    expect(permittedAutomation(repeating, { ...change, handle: watchHandle })).toBe(false);
    expect(permittedAutomation({ ...repeating, rights: { ...repeating.rights, research: false } }, change)).toBe(false);
    const details = { next: [], research: null };
    expect(readManagement({ ...review, details }, { op: "preview", change }, opened(repeating)))
      .toMatchObject({ review: { change, details } });
  });
});
