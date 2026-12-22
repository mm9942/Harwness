import { describe, expect, it } from "vitest";
import { readManagement, deviceRequired } from "../assistantManagement";
import { extendsQuietHours, permittedControl, type Outreach, type Scheduling } from "../assistantControls";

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
