import { describe, expect, it } from "vitest";

import {
  type Change, type Facts, type GoalDraft, type GoalText, type Learning, type Management, type ManagementCommand, type Memory,
  type Planning, readManagement, safeText,
} from "../assistantManagement";

const first = "a".repeat(64), second = "b".repeat(64), third = "c".repeat(64);
const lease = { valid_ms: 60_000, writable: true };
const review = { status: "review", review: second, valid_ms: 20_000, fingerprint: third, device: true };
const checked = { view: true, save: true, select: true, forget: true, revoke: true };
const row = {
  handle: first, space: "ideas", project: false, fact: "blue", revision: "9007199254740995", can_save: true,
  updated: "2026-03-26T14:00:00Z", read_revision: "23", inference: true, inference_revision: "24",
  outreach: false, outreach_revision: null,
};
const records: Facts = { status: "facts", partial: false, rows: [row], more: null, access: checked, ...lease };
const page: Learning = { status: "learning", revision: "4", ...lease, rows: [
  { handle: first, field: "interests", scope: "instance", value: "music", correction: false, prior: null },
] };

describe("one-use owner management visits", () => {
  it("binds an exact learning proposal without exposing an issuer token", () => {
    const visit = readManagement(page, { op: "learning" });
    const row = page.rows[0]!;
    for (const corrupt of [{ ...row, review: third }, { ...row, value: "formal" },
      { ...row, scope: "plan" }, { ...row, scope: ["instance"] }, { ...row, correction: true }]) {
      expect(() => readManagement({ ...page, rows: [corrupt] }, { op: "learning" })).toThrow();
    }
    const change: Change = { kind: "learn", accept: true, proposal: first };
    const prepare = { op: "preview", change } as const;
    expect(() => readManagement(review, prepare, visit)).toThrow();
    const ready = readManagement({ ...review, device: false }, prepare, visit);
    const apply = { op: "apply", review: second, change } as const;
    const applied = { status: "applied", revision: "5" };
    expect(() => readManagement(applied, { ...apply, review: first }, ready)).toThrow();
    expect(() => readManagement(applied, { ...apply, change: { ...change, accept: false } }, ready)).toThrow();
    expect(() => readManagement(applied, apply, visit)).toThrow();
    expect(() => readManagement({ ...applied, status: "rejected" }, apply, ready)).toThrow();
    expect(readManagement(applied, apply, ready)).toMatchObject(applied);
  });

  it("matches exact observed authorizations and large integer revisions before opening a record", () => {
    const list = { op: "search", query: "" } as const;
    const visit = readManagement(records, list);
    expect(readManagement({ ...records, partial: true, rows: [] }, list)).toMatchObject({ partial: true, rows: [] });
    expect(() => readManagement({ ...records, partial: undefined }, list)).toThrow();
    for (const rows of [[row, row], [row, { ...row, handle: second }], [{ ...row, text: "content" }],
      [{ ...row, outreach: true }], [{ ...row, inference_revision: "23" }]]) {
      expect(() => readManagement({ ...records, rows }, list)).toThrow();
    }
    const open = { status: "fact", ...lease, access: checked, text: "Private", row: { ...row, handle: second } };
    const command = { op: "fact", handle: first } as const;
    expect(readManagement(open, command, visit)).toMatchObject({ row: { revision: row.revision } });
    for (const changed of [{ ...row, read_revision: "22" }, { ...row, fact: "red" }, { ...row, can_save: false },
      { ...row, revision: "9007199254740996" }]) {
      expect(() => readManagement({ ...open, row: changed }, command, visit)).toThrow();
    }
    expect(() => readManagement({ ...open, access: { ...checked, view: false } }, command, visit)).toThrow();
    expect(() => readManagement(open, command, { ...records, access: { ...checked, view: false } })).toThrow();
    expect(safeText("ß".repeat(1536), 3072)).toBe(true);
    expect(safeText("ß".repeat(1537), 3072)).toBe(false);
    expect(safeText("id\u202e changed", 512)).toBe(false);
  });

  it("requires the selected device and an exact right for metadata-only withdrawal", () => {
    const minimal: Facts = { ...records, access: { ...checked, view: false, forget: false } };
    const preview = (change: Change, data = review, visit: Management = minimal) =>
      readManagement(data, { op: "preview", change }, visit);
    const change = { kind: "revoke", right: "inference", handle: first } as const;
    expect(preview(change)).toMatchObject({ review: { change, device: true } });
    expect(() => preview(change, { ...review, device: false })).toThrow();
    expect(() => preview({ ...change, right: "outreach" })).toThrow();
    expect(() => preview({ kind: "forget", handle: first })).toThrow();
    expect(() => preview(change, review, records)).toThrow();
    expect(() => preview(change, { ...review, valid_ms: 60_001 })).toThrow();
    expect(() => preview(change, { ...review, valid_ms: 0 })).toThrow();
  });

  it("limits an approved project record to its exact visible text even under wider grants", () => {
    const project = { ...row, project: true, inference: false, inference_revision: null, can_save: false };
    const search = { op: "search", query: "" } as const;
    const listed = readManagement({ ...records, rows: [project] }, search);
    const original = readManagement({
      status: "fact", ...lease, access: checked, row: { ...project, handle: second }, text: "Approved",
    }, { op: "fact", handle: first }, listed);
    for (const change of [
      { kind: "forget", handle: second }, { kind: "correct", handle: second, text: "Change" },
      { kind: "revoke", handle: second, right: "read" },
    ] as const) {
      expect(() => readManagement(review, { op: "preview", change }, original)).toThrow();
    }
    expect(() => readManagement({ ...records, rows: [{ ...row, project: true }] }, search)).toThrow();
    expect(() => readManagement({ ...records, access: { ...checked, view: false }, rows: [project] }, search)).toThrow();
  });

  it("allows an offline read source, keeps selection independent and refuses hidden or stale write targets", () => {
    const source = { handle: first, space: "ideas", project: false, online: false, shared: true, writable: false, read: false, write: false };
    const view: Memory = { status: "memory", partial: false, ...lease, can_select: true, revision: "9", sources: [source], access: checked };
    const change = { kind: "select", read: [first], write: null } as const;
    const select = (read: string[], write: string | null, previous: Memory = view) =>
      readManagement(review, { op: "preview", change: { kind: "select", read, write } }, previous);
    expect(select([first], null)).toMatchObject({ review: { change } });
    expect(() => select([first], first)).toThrow();
    expect(() => select([first, first], null)).toThrow();
    expect(() => select([first], null, { ...view, can_select: false })).toThrow();
    expect(() => select([second], null)).toThrow();
    expect(() => readManagement(review, { op: "preview", change: {
      kind: "create", source: first, fact: "example", text: "No writer",
    } }, view)).toThrow();
  });

  it("does not splice plan pages after stale cursors or revision changes", () => {
    const plan = { id: "c".repeat(16), revision: "8", statement: "Recherche", total: 9, completed: 0 };
    const tasks = Array.from({ length: 9 }, (_, i) => ({
      id: i.toString(16).padStart(16, "0"), handle: i.toString(16).padStart(64, "0"), status: "draft" as const,
      objective: "Aufgabe " + i, can_edit: true, can_block: false,
    }));
    const current: Planning = { status: "planning", ...lease, plan, goal: null, tasks: tasks.slice(0, 8), offset: 0, more: third };
    const previous = readManagement(current, { op: "planning" });
    const more = { op: "more", cursor: third } as const;
    const last = { ...current, offset: 8, tasks: tasks.slice(-1), more: null };
    expect(readManagement(last, more, previous)).toMatchObject(last);
    expect(() => readManagement(last, { ...more, cursor: first }, previous)).toThrow();
    expect(() => readManagement({ ...last, plan: { ...plan, revision: "9" } }, more, previous)).toThrow();
    expect(() => readManagement({ ...last, offset: 7 }, more, previous)).toThrow();
    expect(() => readManagement({ ...current, writable: false }, { op: "planning" })).toThrow();
    expect(() => readManagement(review, { op: "preview", change: {
      kind: "block_task", handle: tasks[0]!.handle,
    } }, previous)).toThrow();
  });

  const details = { priority: null, due_at: "2030-01-01T00:00:00.123456789Z", criteria: ["Two beds"], criteria_total: 1,
    depends_on: ["g-soil"], can_edit: true, can_edit_criteria: true, can_edit_dependencies: false };
  const idea: GoalText = { id: "ab".repeat(8), revision: "3", statement: "Plant a garden", status: "draft",
    can_edit: true, can_block: false, details };
  const goal: GoalText = { ...idea, id: "cd".repeat(8), revision: "5", statement: "Clear the yard", status: "active", can_edit: false,
    details: { ...details, can_edit: false, can_edit_criteria: false } };
  const open: GoalDraft = { status: "goal_draft", ...lease, state: "open", draft: { ...idea, handle: first }, current: goal,
    can_create: false, can_activate: true };
  const none = { draft: null, current: null, can_create: false, can_activate: false };
  const ask = { op: "goal_draft" } as const;

  it("accepts each state of the draft goal only with its own parts", () => {
    for (const view of [open, { ...open, ...none, state: "not_released" }, { ...open, ...none, state: "unclear" },
      { ...open, ...none, state: "activated" }, { ...open, ...none, state: "empty", can_create: true, current: goal }]) {
      expect(readManagement(view, ask)).toEqual(view);
    }
    for (const wrong of [{ ...open, draft: null }, { ...open, can_create: true }, { ...open, state: "empty" }, { ...open, state: "other" },
      { ...open, writable: false }, { ...open, current: { ...goal, handle: second } }, { ...open, current: { ...goal, id: idea.id } },
      { ...open, draft: { ...idea, handle: first, details: null } }, { ...open, ...none, state: "empty" },
      { ...open, ...none, state: "unclear", can_create: true }]) {
      expect(() => readManagement(wrong, ask)).toThrow();
    }
    expect(() => readManagement(open, { op: "planning" })).toThrow();
    expect(readManagement({ status: "not_offered" }, ask)).toMatchObject({ status: "not_offered" });
    expect(() => readManagement({ status: "not_offered" }, { op: "planning" })).toThrow();
  });

  it("takes a missing function only from the draft goal and the review of an extra run", () => {
    const missing = { status: "not_offered" };
    const run: Change = { kind: "run_automation", handle: first };
    expect(readManagement(missing, ask)).toEqual(missing);
    expect(readManagement(missing, { op: "preview", change: run })).toEqual(missing);
    const pages = ["learning", "memory", "planning", "outreach", "shared", "rights", "space_settings", "automation"] as const;
    const others: ManagementCommand[] = [
      ...pages.map(op => ({ op })),
      { op: "scheduling", note: null }, { op: "search", query: "" }, { op: "fact", handle: first },
      { op: "shared_space", handle: first }, { op: "more", cursor: first },
      { op: "preview", change: { kind: "decide_website", handle: first, host: "example.org", allow: true } },
      { op: "preview", change: { kind: "resume_automation", handle: first, expires_at: null } },
      { op: "preview", change: { kind: "activate_goal", handle: first } },
    ];
    for (const command of others) {
      expect(() => readManagement(missing, command)).toThrow();
      // Another failure is a valid answer to the same command.
      expect(readManagement({ status: "unavailable" }, command)).toEqual({ status: "unavailable" });
    }
    const prepared: Management = {
      status: "automation", ...lease, checked_at: "2026-04-04T08:45:00Z", expires_at: "2026-04-07T08:00:00Z", rows: [],
      note: null, more: null, rights: { reminders: true, research: true, save_results: false },
      review: { handle: second, change: run, device: true, fingerprint: third },
    };
    const apply = { op: "apply", review: second, change: run } as const;
    expect(() => readManagement(missing, apply, prepared)).toThrow();
    expect(readManagement({ status: "uncertain" }, apply, prepared)).toEqual({ status: "uncertain" });
  });

  it("shows exactly both goals before an activation", () => {
    const visit = readManagement(open, ask);
    const command = { op: "preview", change: { kind: "activate_goal", handle: first } } as const;
    const goals = { goal: idea, replaces: goal };
    expect(readManagement({ ...review, goals }, command, visit)).toMatchObject({ review: { goals, device: true } });
    for (const wrong of [undefined, { ...goals, replaces: null }, { ...goals, goal: { ...idea, statement: "Other" } },
      { ...goals, replaces: { ...goal, details: { ...goal.details!, priority: "high" } } }]) {
      expect(() => readManagement({ ...review, goals: wrong }, command, visit)).toThrow();
    }
    expect(() => readManagement({ ...review, goals }, command, readManagement({ ...open, can_activate: false }, ask))).toThrow();
  });

  it("sends an edit only for a changed value that this device can change", () => {
    const visit = readManagement(open, ask);
    const change = { kind: "edit_goal_details", handle: first, text: null, priority: "high", due_at: details.due_at,
      criteria: null, depends_on: null } as const;
    const local = { ...review, device: false };
    const preview = (part: object) => () => readManagement(local, { op: "preview", change: { ...change, ...part } as Change }, visit);
    expect(preview({})).not.toThrow();
    expect(preview({ priority: null, due_at: null })).not.toThrow();
    for (const wrong of [{ priority: null }, { due_at: "" }, { priority: "urgent" }, { text: "" }, { depends_on: [] },
      { criteria: ["a", "a"] }, { handle: second }]) {
      expect(preview(wrong)).toThrow();
    }
    expect(() => readManagement({ ...local, goals: { goal: idea, replaces: null } }, { op: "preview", change }, visit)).toThrow();
    const empty = readManagement({ ...open, ...none, state: "empty", can_create: true }, ask);
    const create: Change = { kind: "create_goal", text: "Plant", priority: null, due_at: null, criteria: [], depends_on: [] };
    expect(readManagement(local, { op: "preview", change: create }, empty)).toMatchObject({ review: { device: false } });
    expect(() => readManagement(local, { op: "preview", change: create }, visit)).toThrow();
  });

  it("keeps goals without reported details readable", () => {
    const view: Planning = { status: "planning", ...lease, goal: { ...idea, handle: first, details: null }, plan: null,
      tasks: [], offset: 0, more: null };
    expect(readManagement(view, { op: "planning" })).toEqual(view);
    expect(readManagement({ ...view, goal: { ...idea, handle: first } }, { op: "planning" })).toBeTruthy();
    expect(() => readManagement({ ...view, goal: { ...idea, handle: first, details: { ...details, criteria_total: 2 } } },
      { op: "planning" })).toThrow();
  });
});
