import { describe, expect, it } from "vitest";
import { readNotebook, noteId, noteText } from "../assistantNotebook";

const observed = "a".repeat(64);
const opened = "b".repeat(64);
const handle = "c".repeat(64);
const when = "2026-03-01T10:00:00Z";
const row = { id: "ticket", title: null, archived: false, pinned: false, protected: false,
  revision: "9007199254740993", author: "owner", updated_at: when, handle: observed, excerpt: "Text" };
const access = { writable: true, valid_ms: 60_000 };
const list = { op: "list" as const, query: "", archived: false };
const page = { status: "notes", rows: [row], more: null, ...access };
const get = { op: "get" as const, note: observed };
const note = { status: "note", note: { ...row, handle: opened }, text: "Text.", ...access };
const preview = { op: "preview_save" as const, note: opened, text: "Neu" };
const reviewed = { status: "review", id: row.id, expected: row.revision, delete: false, review: handle, ...access };
const save = { op: "save" as const, text: "Neu", review: handle };
const receipt = { status: "saved", id: row.id, revision: "9007199254740994", current: "9007199254740994",
  deleted: false, replay: false };

describe("Exact notebook projections", () => {
  it("accepts only a visible, unchanged turn and a dedicated create-only confirmation", () => {
    const original = { id: "turn2", text: "Visible", role: "assistant" as const, opening: false, truncated: false, more: null };
    const history = { head: observed, messages: [original], older: null };
    const request = { op: "suggest", head: observed, turn: original.id } as const;
    const id = "turn-" + "0".repeat(64);
    const suggestion = { ...access, status: "suggestion", turn: original.id, id, text: original.text, review: handle };
    const prepared = readNotebook(suggestion, request, undefined, history);
    for (const altered of [{ ...suggestion, id: "other" }, { ...suggestion, text: "Other" },
      { ...suggestion, writable: false }, { ...suggestion, turn: "b" }]) {
      expect(() => readNotebook(altered, request, undefined, history)).toThrow();
    }
    expect(() => readNotebook(suggestion, request, undefined, { ...history, head: opened })).toThrow();
    expect(() => readNotebook(suggestion, request, undefined, {
      ...history, messages: [{ ...original, truncated: true }],
    })).toThrow();
    const confirm = { op: "confirm_suggestion", review: handle } as const;
    const saved = { ...receipt, id, revision: "1", current: "1" };
    expect(readNotebook(saved, confirm, prepared)).toEqual(saved);
    expect(() => readNotebook({ ...saved, revision: "2", current: "2" }, confirm, prepared)).toThrow();
    expect(() => readNotebook(saved, save, prepared)).toThrow();
    expect(() => readNotebook({ ...access, status: "renewed" }, { op: "renew" }, prepared)).toThrow();
  });

  it("keeps revisions lossless and requires an unchanged note before confirming a save", () => {
    const read = readNotebook(page, list);
    const selection = readNotebook(note, get, read);
    const change = readNotebook(reviewed, preview, selection);
    expect(readNotebook(receipt, save, change)).toEqual(receipt);
    expect(() => readNotebook(receipt, save, selection)).toThrow();
    expect(() => readNotebook({ ...receipt, current: row.revision }, save, change)).toThrow();
    expect(() => readNotebook({ ...reviewed, delete: true }, preview, selection)).toThrow();
    expect(() => readNotebook({ ...reviewed, expected: "4" }, preview, selection)).toThrow();
    expect(() => readNotebook(note, { ...get, note: handle }, read)).toThrow();
    expect(() => readNotebook({ ...note, note: { ...note.note, revision: "1" } }, get, read)).toThrow();
    expect(() => readNotebook({ ...note, note: { ...note.note, protected: true } }, get, read)).toThrow();
    expect(() => readNotebook({ ...page, writable: true, valid_ms: 95_000 }, list)).toThrow();
  });

  it("does not allow protected rows, unrelated pages or automatic renewal to introduce a change", () => {
    const read = readNotebook({ ...page, rows: [{ ...row, protected: true }] }, list);
    const selection = readNotebook({ ...note, note: { ...note.note, protected: true } }, get, read);
    expect(() => readNotebook(reviewed, preview, selection)).toThrow();
    expect(() => readNotebook(page, { op: "more", cursor: observed }, read)).toThrow();
    expect(() => readNotebook(page, { op: "renew" }, selection)).toThrow();
    expect(() => readNotebook({ ...page, rows: [{ ...row, author: "assistant" }] }, list)).toThrow();
    expect(() => readNotebook({ ...page, rows: [{ ...row, revision: 1 }] }, list)).toThrow();
    expect(() => readNotebook({ ...page, review: reviewed }, list)).toThrow();
  });

  it("distinguishes no comparison from an unchanged research source", () => {
    const schedule = {
      id: "calendar", revision: "7", kind: "research", status: "scheduled", time_zone: "Europe/Berlin",
      runs: 0, last_run_at: null, last_change: null, next_due: null, expires_at: when,
    };
    const schedules = { ...access, status: "scheduled", more: null, rows: [schedule] };
    expect(readNotebook(schedules, { op: "scheduled" })).toEqual(schedules);
    expect(() => readNotebook({ ...schedules, rows: [{ ...schedule, last_change: false }] }, { op: "scheduled" })).toThrow();
    expect(() => readNotebook({ ...schedules, rows: [{ ...schedule, status: "custom" }] }, { op: "scheduled" })).toThrow();
  });

  it("validates the encoded byte limit and excludes directional controls", () => {
    expect(noteId("A-1_b")).toBe(true);
    expect(noteId("../path")).toBe(false);
    expect(noteText("ä".repeat(8192))).toBe(true);
    expect(noteText("ä".repeat(8193))).toBe(false);
    expect(noteText("Teil\n\t2")).toBe(true);
    expect(noteText("Teil\u202e2")).toBe(false);
  });
});
