// Browser changes use single-visit handles. The issuer's review tokens,
// source revisions and identity are never constructed by this client.
import { isToken } from "./assistant";
import type { Schedule } from "./assistantNotebook";
import {
  inspectAutomation, inspectControls, inspectReview, matchesAutomation, matchesSchedule, permittedAutomation, permittedControl,
  type Automation, type AutomationDetails, type AutomationEntry, type Control, type Outreach, type ReminderSource, type Scheduling,
} from "./assistantControls";

export const rights = { read: "Lesen", inference: "Modellnutzung", outreach: "Kontaktaufnahme" };
export type Right = keyof typeof rights;
/** Rights of a device. Only writing covers a whole space. */
export const deviceRights = { ...rights, write: "Schreiben" };
export type DeviceRight = keyof typeof deviceRights;
/** How new entries reach a private memory. */
export const learningModes = {
  off: "Lernt nichts", manual: "Vorschläge warten auf dich", approved_automatic: "Übernimmt Vorschläge ohne Nachfrage",
};
export type LearningMode = keyof typeof learningModes;
export const goalPriorities = { low: "Niedrig", normal: "Normal", high: "Hoch" };
export type GoalPriority = keyof typeof goalPriorities;
/** Always complete. Null removes the value. */
type GoalTerms = { priority: GoalPriority | null; due_at: string | null };
export type Change =
  | Control
  | { kind: "learn"; proposal: string; accept: boolean }
  | { kind: "select"; read: string[]; write: string | null }
  | { kind: "create"; source: string; fact: string; text: string }
  | { kind: "correct" | "edit_goal" | "edit_task"; handle: string; text: string }
  | { kind: "forget"; handle: string }
  | { kind: "block_goal" | "block_task" | "activate_goal"; handle: string }
  // Null as text or list leaves it as it is.
  | GoalTerms & { kind: "edit_goal_details"; handle: string; text: string | null; criteria: string[] | null; depends_on: string[] | null }
  | GoalTerms & { kind: "create_goal"; text: string; criteria: string[]; depends_on: string[] }
  | { kind: "revoke"; handle: string; right: Right }
  | { kind: "share_create"; space: string }
  | { kind: "share_grant"; space: string; recipient: string; right: SharedRight; purpose: SharedPurpose; days: number | null }
  | { kind: "share_withdraw"; handle: string }
  | { kind: "grant_right"; handle: string; right: DeviceRight; device: string | null; days: number | null }
  | { kind: "withdraw_right"; handle: string }
  | { kind: "configure_space"; handle: string; learning: LearningMode; retain_days: number | null; review_days: number | null };

export type ManagementCommand =
  | { op: "learning" | "memory" | "planning" | "goal_draft" | "outreach" | "shared" | "rights" | "space_settings" | "automation" }
  | { op: "scheduling"; note: string | null }
  | { op: "search"; query: string }
  | { op: "fact"; handle: string }
  | { op: "shared_space"; handle: string }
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

type Review = { handle: string; change: Change; device: boolean; fingerprint: string; message?: string;
  details?: AutomationDetails; effect?: Effect; goals?: ReviewedGoals };
type Lease = { valid_ms: number; writable: boolean; review?: Review };
type Access = { view: boolean; save: boolean; forget: boolean; select: boolean; revoke: boolean; share?: boolean };
export type SharedRight = "read" | "write";
export type SharedPurpose = "conversation" | "lessons";
export type SharedState = "active" | "expired" | "paused" | "unavailable" | "model_changed";
export type SharedGrant = {
  handle: string; instance: string; right: SharedRight; purpose: SharedPurpose; revision: string;
  expires_at: string | null; state: SharedState; provider: string | null; model: string | null;
};
export type SharedRecord = { fact: string; revision: string; updated: string; author: string; purpose: SharedPurpose };
/** Exact grant and all present records, as the host previewed them. */
export type SharedEffect = Omit<SharedGrant, "handle" | "revision" | "state"> & {
  space: string; replaces: string | null; records: SharedRecord[];
};
type RightTarget = { space: string; fact: string | null };
type RightTerms = { right: DeviceRight; expires_at: string | null; provider: string | null; model: string | null };
export type HeldRight = RightTerms & { handle: string; revision: string; state: "active" | "expired" | "ended" | "model_changed" };
export type RightRow = RightTarget & {
  handle: string; revision: string | null; selected: boolean; held: HeldRight[]; available: DeviceRight[]; renew: DeviceRight[];
};
/** Exact right as the host proposed it. A device other than this one gets
 * nothing before the confirmation on the host. */
export type RightEffect = RightTarget & RightTerms & { device: string | null; shared: boolean; replaces: string | null };
type SpaceRules = { space: string; learning: LearningMode; retain_days: number | null; review_days: number | null; revision: string };
/** `review_due` counts every due entry, `review` names only some readable ones. */
export type SpaceSettingsRow = SpaceRules & { handle: string; shared: boolean; review_due: number; review: string[] };
/** Exact settings and the number of entries they remove at once, from the host. */
export type SettingsEffect = SpaceRules & { removes: number };
type Effect = SharedEffect | RightEffect | SettingsEffect;
type SharedCounts = { space: string; records: number; readers: number; writers: number };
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
/** Null means that the owner set none. */
export type GoalDetails = GoalTerms & {
  criteria: string[]; criteria_total: number; depends_on: string[];
  can_edit: boolean; can_edit_criteria: boolean; can_edit_dependencies: boolean;
};
/** Without `details` the host did not report them. */
export type GoalText = {
  id: string; revision: string; statement: string; status: keyof typeof goalStates;
  can_edit: boolean; can_block: boolean; details?: GoalDetails | null;
};
type Goal = GoalText & { handle: string };
/** Both goals of an activation, as the host returned them. */
type ReviewedGoals = { goal: GoalText; replaces: GoalText | null };
type Task = Item & { objective: string; status: keyof typeof taskStates };
type Plan = { id: string; revision: string; statement: string; total: number; completed: number };
export type Memory = Lease & { status: "memory"; partial: boolean; can_select: boolean; access: Access; sources: Source[]; revision: string };
// `recall_ms` comes from the bridge: how long the approved entries of this
// page can wait for a message. An older bridge omits it. `recall_until` is
// the same moment on the clock of this page and never comes from the bridge.
type Recall = { recall_ms?: number; recall_until?: number };
export type Facts = Lease & Recall & { status: "facts"; partial: boolean; access: Access; rows: Fact[]; more: string | null };
export type OpenFact = Lease & Recall & { status: "fact"; access: Access; row: Fact; text: string };
export type Planning = Lease & { status: "planning"; goal: Goal | null; plan: Plan | null;
  tasks: Task[]; more: string | null; offset: number };
export type GoalDraft = Lease & {
  status: "goal_draft"; state: "not_released" | "empty" | "open" | "activated" | "unclear";
  draft: Goal | null; current: GoalText | null; can_create: boolean; can_activate: boolean;
};
export type Learning = Lease & { status: "learning"; rows: Proposal[]; revision: string };
export type SharedMemory = Lease & {
  status: "shared"; revision: string; spaces: (SharedCounts & { handle: string })[];
  assistants: { handle: string; instance: string; active: boolean; provider: string | null; model: string | null }[];
};
export type SharedDetail = Lease & { status: "shared_space"; space: SharedCounts; grants: SharedGrant[]; records: SharedRecord[] };
export type MemoryRights = Lease & {
  status: "rights"; can_grant: boolean; can_revoke: boolean; rows: RightRow[]; devices: { handle: string; device: string }[];
  proposals: (RightTarget & { right: DeviceRight; device: string; expires_at: string | null; valid_until: string })[]; more: string | null;
};
export type MemorySettings = Lease & {
  status: "space_settings"; can_change: boolean; can_shorten: boolean; rows: SpaceSettingsRow[];
};
export type Current = Memory | Facts | OpenFact | SharedMemory | SharedDetail | MemoryRights | MemorySettings | Planning | GoalDraft | Learning | (Lease & (Scheduling | Outreach | Automation));
export type Management = Current | {
  status: "applied" | "unchanged" | "rejected" | "protected" | "conflict" | "expired" | "unavailable" | "uncertain" | "not_offered";
  revision?: string | null; replay?: boolean; scheduled?: Schedule; automation?: AutomationEntry;
};

function revision(value: unknown, zero = false) {
  return typeof value === "string" && /^(?:0|[1-9]\d{0,19})$/.test(value)
    && (zero || value !== "0") && BigInt(value) <= 18446744073709551615n;
}
export function memoryKey(value: unknown): value is string {
  return typeof value === "string" && /^[a-z0-9][a-z0-9-]{0,59}$/.test(value);
}

/** One entry for the next message. Only its handle is sent. The bridge reads
 * the entry again and refuses every difference. */
export type RecallFact = Pick<Fact, "handle" | "space" | "fact" | "revision" | "updated" | "read_revision" | "inference_revision">
  & { until: number };
/** Whether both show the same version. A deleted and newly created entry can
 * have the same revision, so the times and grants count too. */
export function sameRecallFact(a: Omit<RecallFact, "handle" | "until">, b: Omit<RecallFact, "handle" | "until">) {
  return a.space === b.space && a.fact === b.fact && a.revision === b.revision && a.updated === b.updated
    && a.read_revision === b.read_revision && a.inference_revision === b.inference_revision;
}
export const maxRecallFacts = 8;
const recallDirective = "/recall-spaces ";

/** Bytes that the bridge puts in front of a message with these entries. */
export function recallPrefixBytes(facts: readonly { space: string; fact: string }[]) {
  if (!facts.length) return 0;
  return facts.reduce((sum, row) => sum + row.space.length + 1 + row.fact.length, recallDirective.length)
    + facts.length;
}
/** Splits a stored message of the owner into its entries and its text, with
 * the grammar of the host. For display only. */
export function recallPrefix(message: string): { facts: { space: string; fact: string }[]; text: string } | undefined {
  const match = /^\/recall-spaces(?:\+persona)?\s+(\S+)\s([\s\S]*)$/u.exec(message);
  const [, selector, text] = match ?? [];
  if (!selector || !text?.trim()) return undefined;
  const names = selector.split(",");
  if (names.length > maxRecallFacts) return undefined;
  const facts: { space: string; fact: string }[] = [];
  for (const name of names) {
    const [space, fact, ...rest] = name.split(":");
    if (rest.length || !memoryKey(space) || !memoryKey(fact)) return undefined;
    if (!facts.some(row => row.space === space && row.fact === fact)) facts.push({ space, fact });
  }
  return { facts, text };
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
function recall(page: Recall) {
  return page.recall_until === undefined && (page.recall_ms === undefined
    || Number.isInteger(page.recall_ms) && page.recall_ms > 0 && page.recall_ms <= 86_400_000);
}
function access(value: Access) {
  return !!value && flags(value.view, value.save, value.select, value.forget, value.revoke)
    && (value.share === undefined || flags(value.share));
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
    && before.select === after.select && before.revoke === after.revoke
    && (before.share === true) === (after.share === true);
}
function item(row: Item) {
  return isToken(row.handle) && alias(row.id) && flags(row.can_edit, row.can_block);
}
function goalList(rows: unknown, count: number, valid: (row: string) => boolean) {
  return Array.isArray(rows) && rows.length <= count && new Set(rows).size === rows.length
    && rows.every(row => typeof row === "string" && valid(row));
}
function goalLine(value: string) {
  return safeText(value, 512);
}
function goalId(value: string) {
  return /^[A-Za-z0-9][A-Za-z0-9_-]{0,79}$/.test(value);
}
function goalTerms(row: GoalTerms) {
  return (row.priority === null || label(goalPriorities, row.priority)) && (row.due_at === null || date(row.due_at));
}
function goalDetails(row: GoalDetails, editable: boolean) {
  return goalTerms(row) && Number.isInteger(row.criteria_total) && row.criteria_total >= 0 && row.criteria_total <= 65535
    && Array.isArray(row.criteria) && row.criteria.length === Math.min(row.criteria_total, 16)
    && Array.isArray(row.depends_on) && row.depends_on.length <= 8
    && [...row.criteria, ...row.depends_on].every(goalLine)
    && flags(row.can_edit, row.can_edit_criteria, row.can_edit_dependencies)
    && (editable || !row.can_edit && !row.can_edit_criteria && !row.can_edit_dependencies);
}
/** `all` refuses a goal without its details. */
function goalRow(row: GoalText, writable: boolean, all: boolean) {
  const draft = writable && row.status === "draft";
  return alias(row.id) && revision(row.revision) && goalLine(row.statement) && label(goalStates, row.status)
    && flags(row.can_edit, row.can_block) && (!row.can_edit || draft)
    && (!row.can_block || writable && row.status === "active")
    && (row.details == null ? !all : goalDetails(row.details, draft));
}
function goalContent({ id, revision: version, statement, status, details }: GoalText) {
  return JSON.stringify([id, version, statement, status, details?.priority, details?.due_at, details?.criteria,
    details?.criteria_total, details?.depends_on]);
}
// The confirmation shows what the host returned. It must be exactly the shown
// draft and the shown current goal. No other change carries goals.
function matchesGoals(goals: ReviewedGoals | undefined, page: Current, change: Change) {
  if (change.kind !== "activate_goal") return goals === undefined;
  return !!goals && page.status === "goal_draft" && !!page.draft && goalRow(goals.goal, page.writable, true)
    && goalContent(goals.goal) === goalContent(page.draft)
    && (goals.replaces === null ? page.current === null
      : !!page.current && goalRow(goals.replaces, page.writable, true) && goalContent(goals.replaces) === goalContent(page.current));
}
function differs(next: string[] | null, shown: string[]) {
  return next !== null && JSON.stringify(next) !== JSON.stringify(shown);
}
/** Whether this page offers exactly this change of a goal. */
export function permittedGoal(page: Current, change: Change) {
  if (change.kind === "create_goal") {
    return page.status === "goal_draft" && page.can_create && goalLine(change.text) && goalTerms(change)
      && goalList(change.criteria, 16, goalLine) && goalList(change.depends_on, 8, goalId);
  }
  if (change.kind === "activate_goal") {
    return page.status === "goal_draft" && page.can_activate && page.draft?.handle === change.handle;
  }
  if (change.kind !== "edit_goal_details") return false;
  const goal = page.status === "planning" ? page.goal : page.status === "goal_draft" ? page.draft : null;
  const details = goal?.details;
  if (!goal || goal.handle !== change.handle || !details?.can_edit || !goalTerms(change)) return false;
  return (change.text === null || goal.can_edit && goalLine(change.text))
    && (change.criteria === null || details.can_edit_criteria && goalList(change.criteria, 16, goalLine))
    && (change.depends_on === null || details.can_edit_dependencies && goalList(change.depends_on, 8, goalId))
    && (change.priority !== details.priority || change.due_at !== details.due_at
      || change.text !== null && change.text !== goal.statement
      || differs(change.criteria, details.criteria) || differs(change.depends_on, details.depends_on));
}

function date(value: unknown) {
  return typeof value === "string" && Number.isFinite(Date.parse(value));
}
function identity(value: unknown) {
  return typeof value === "string" && /^[A-Za-z0-9_-]{1,96}$/.test(value);
}
function count(value: number) {
  return Number.isInteger(value) && value >= 0 && value <= 64;
}
function sharedCounts(row: SharedCounts) {
  return memoryKey(row.space) && count(row.records) && count(row.readers) && count(row.writers)
    && row.readers + row.writers <= 64;
}
function sharedPurpose(value: unknown) {
  return value === "conversation" || value === "lessons";
}
// A read right names its exact processor, a write right names none.
function sharedTerms(row: Omit<SharedGrant, "handle" | "revision" | "state">) {
  return identity(row.instance) && (row.expires_at === null || date(row.expires_at))
    && (row.right === "read" ? row.purpose === "conversation" && safeText(row.provider, 128) && safeText(row.model, 128)
      : row.right === "write" && sharedPurpose(row.purpose) && row.provider === null && row.model === null);
}
function sharedRecords(rows: SharedRecord[]) {
  return Array.isArray(rows) && rows.length <= 64 && new Set(rows.map(row => row.fact)).size === rows.length
    && rows.every(row => memoryKey(row.fact) && revision(row.revision) && date(row.updated) && identity(row.author)
      && sharedPurpose(row.purpose) && !("text" in row));
}
/** Whether text goes to a model, which the confirmation has to state. */
export function discloses(right: DeviceRight) {
  return right === "inference" || right === "outreach";
}
function rightTarget(row: RightTarget, right: DeviceRight) {
  return memoryKey(row.space) && label(deviceRights, right)
    && (right === "write" ? row.fact === null : memoryKey(row.fact));
}
function processor(row: RightTerms, named: boolean) {
  return named ? safeText(row.provider, 128) && safeText(row.model, 128) : row.provider === null && row.model === null;
}
function rightRow(row: RightRow, grants: boolean) {
  const lists = [row.available, row.renew];
  return memoryKey(row.space) && (row.fact === null ? row.revision === null : memoryKey(row.fact) && revision(row.revision))
    && flags(row.selected) && bounded(row.held, 4) && new Set(row.held.map(held => held.right)).size === row.held.length
    && row.held.every(held => rightTarget(row, held.right) && revision(held.revision)
      && ["active", "expired", "ended", "model_changed"].includes(held.state)
      && (held.expires_at === null ? held.state !== "expired" : date(held.expires_at))
      && processor(held, held.state === "active" && discloses(held.right)))
    && lists.every(list => Array.isArray(list) && list.length <= 4 && new Set(list).size === list.length
      && list.every(right => rightTarget(row, right)
        && !row.held.some(held => held.right === right && held.state === "active")))
    && (grants || lists.every(list => !list.length));
}
export const maxSpaceDays = 3650;
/** Null is an explicit choice: keep every entry, or never remind. */
export function spaceDays(value: unknown) {
  return value === null || typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= maxSpaceDays;
}
function total(value: unknown) {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 4_294_967_295;
}
function spaceRules(row: SpaceRules) {
  return memoryKey(row.space) && label(learningModes, row.learning) && spaceDays(row.retain_days) && spaceDays(row.review_days)
    && revision(row.revision, true);
}
function settingsRow(row: SpaceSettingsRow) {
  return spaceRules(row) && flags(row.shared) && total(row.review_due)
    && (row.review_due === 0 || row.review_days !== null)
    && (row.revision !== "0" || row.learning === "off" && row.retain_days === null && row.review_days === null)
    && Array.isArray(row.review) && row.review.length <= 16 && row.review.length <= row.review_due
    && row.review.every(memoryKey) && new Set(row.review).size === row.review.length;
}
/** Whether entries could end earlier than now, which needs the right to delete. */
export function endsEarlier(row: Pick<SpaceSettingsRow, "retain_days">, days: number | null) {
  return days !== null && (row.retain_days === null || days < row.retain_days);
}
// Only a page whose connection acknowledged shared memory leads to it.
function sharing(page?: Management) {
  if (!page || !("valid_ms" in page) || page.review) return false;
  return page.status === "shared" || page.status === "shared_space" || page.status === "rights"
    || page.status === "space_settings" || "access" in page && page.access.share === true;
}
function sharedChange(change: Change) {
  return change.kind === "share_create" || change.kind === "share_grant" || change.kind === "share_withdraw"
    || change.kind === "grant_right" || change.kind === "withdraw_right" || change.kind === "configure_space";
}
// The confirmation shows what the host returned. It must be complete and
// must name the chosen rows. No other change carries an effect.
function matchesEffect(effect: Effect | undefined, page: Current, change: Change) {
  if (change.kind === "grant_right") return matchesRight(effect, page, change);
  if (change.kind === "configure_space") return matchesSettings(effect, page, change);
  if (change.kind !== "share_grant") return effect === undefined;
  return !!effect && "records" in effect && page.status === "shared" && memoryKey(effect.space)
    && page.spaces.find(row => row.handle === change.space)?.space === effect.space
    && page.assistants.find(row => row.handle === change.recipient)?.instance === effect.instance
    && effect.right === change.right && effect.purpose === change.purpose
    && (effect.expires_at === null) === (change.days === null) && sharedTerms(effect)
    && (effect.replaces === null || revision(effect.replaces)) && sharedRecords(effect.records);
}

function matchesRight(
  effect: Effect | undefined, page: Current, change: Extract<Change, { kind: "grant_right" }>,
) {
  if (!effect || "records" in effect || "removes" in effect || page.status !== "rights") return false;
  const row = page.rows.find(item => item.handle === change.handle);
  const device = change.device === null ? null : page.devices.find(item => item.handle === change.device)?.device;
  return !!row && row.space === effect.space && row.fact === effect.fact && effect.right === change.right
    && effect.device === device && flags(effect.shared) && processor(effect, discloses(effect.right))
    && (effect.expires_at === null ? change.days === null : date(effect.expires_at))
    && (effect.replaces === null || revision(effect.replaces));
}

function matchesSettings(
  effect: Effect | undefined, page: Current, change: Extract<Change, { kind: "configure_space" }>,
) {
  if (!effect || !("removes" in effect) || page.status !== "space_settings") return false;
  const row = page.rows.find(item => item.handle === change.handle);
  return !!row && row.space === effect.space && row.revision === effect.revision && spaceRules(effect)
    && effect.learning === change.learning && effect.retain_days === change.retain_days
    && effect.review_days === change.review_days && total(effect.removes);
}

export function deviceRequired(action: Change) {
  if (action.kind === "watch_inbox") return action.enabled;
  return !["learn", "edit_goal", "edit_goal_details", "create_goal", "edit_task", "snooze", "quiet_hours", "pause_outreach"].includes(action.kind);
}

/** Another device can also get a right that this one already has. */
export function grantableRights(row: RightRow) {
  const active = row.held.filter(held => held.state === "active").map(held => held.right);
  return [...new Set([...row.available, ...active])];
}

function allowed(page: Current, change: Change) {
  if (page.status === "scheduling" || page.status === "outreach") return permittedControl(page, change);
  if (page.status === "automation") return permittedAutomation(page, change);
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
    case "edit_goal_details":
    case "create_goal":
    case "activate_goal":
      return permittedGoal(page, change);
    case "share_create":
      return page.status === "shared" && memoryKey(change.space) && !page.spaces.some(row => row.space === change.space);
    case "share_grant": {
      if (page.status !== "shared") return false;
      const target = page.assistants.find(row => row.handle === change.recipient);
      return !!target && target.active && page.spaces.some(row => row.handle === change.space)
        && (change.right === "read" ? change.purpose === "conversation" && target.provider !== null && target.model !== null
          : change.right === "write" && sharedPurpose(change.purpose))
        && (change.days === null || Number.isInteger(change.days) && change.days >= 1 && change.days <= 90);
    }
    case "share_withdraw":
      return page.status === "shared_space" && page.grants.some(row => row.handle === change.handle);
    case "grant_right": {
      if (page.status !== "rights" || !page.can_grant) return false;
      const row = page.rows.find(item => item.handle === change.handle);
      if (!row) return false;
      if (change.device === null) return row.available.includes(change.right) && change.days === null;
      return grantableRights(row).includes(change.right) && page.devices.some(item => item.handle === change.device)
        && (change.days === null || Number.isInteger(change.days) && change.days >= 1 && change.days <= 90);
    }
    case "withdraw_right":
      return page.status === "rights" && page.can_revoke && page.rows.some(row => row.held.some(held => held.handle === change.handle));
    case "configure_space": {
      if (page.status !== "space_settings" || !page.can_change) return false;
      const row = page.rows.find(item => item.handle === change.handle);
      return !!row && label(learningModes, change.learning) && spaceDays(change.retain_days) && spaceDays(change.review_days)
        && (row.learning !== change.learning || row.retain_days !== change.retain_days || row.review_days !== change.review_days)
        && (page.can_shorten || !endsEarlier(row, change.retain_days));
    }
    default: return false;
  }
}

export function readManagement(data: unknown, command: ManagementCommand, previous?: Management, note?: ReminderSource): Management {
  const view = data as Management | { status: "review"; valid_ms: number; review: string; device: boolean; fingerprint: string; message?: string;
    details?: AutomationDetails; effect?: Effect; goals?: ReviewedGoals };
  if (command.op === "apply" && (!previous || !("valid_ms" in previous)
    || !previous.review || previous.review.handle !== command.review
    || JSON.stringify(previous.review.change) !== JSON.stringify(command.change))) throw Error();
  if (view.status === "review") {
    if (command.op !== "preview" || !previous || !("valid_ms" in previous) || previous.review
      // `writable` covers only private entries. The host decides about shared memory.
      || !previous.writable && !sharedChange(command.change) || !allowed(previous, command.change) || !lease(view.valid_ms) || view.valid_ms > previous.valid_ms
      || (previous.status === "automation" ? !inspectReview(view.details, view.message, previous, command.change)
        : view.details !== undefined || (command.change.kind === "remind" ? !safeText(view.message, 4096, true) : view.message !== undefined))
      || !matchesEffect(view.effect, previous, command.change) || !matchesGoals(view.goals, previous, command.change)
      || !isToken(view.review) || !isToken(view.fingerprint) || view.device !== deviceRequired(command.change)) throw Error();
    return { ...previous, valid_ms: view.valid_ms, review: { handle: view.review, change: command.change,
      device: view.device, fingerprint: view.fingerprint, message: view.message, details: view.details, effect: view.effect,
      goals: view.goals } };
  }
  if (["conflict", "protected", "unavailable", "uncertain", "applied", "rejected", "unchanged", "not_offered"].includes(view.status)) {
    const terminal = view as Exclude<Management, Current>;
    // Only an older host lacks this page or the extra run. No other failure means that.
    if (terminal.status === "not_offered" && command.op !== "goal_draft" &&
      !(command.op === "preview" && command.change.kind === "run_automation")) throw Error();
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
      if (previous?.status === "automation") {
        if (!terminal.automation || terminal.revision !== terminal.automation.revision
          || !matchesAutomation(terminal.automation, command.change, previous)) throw Error();
        return { status: terminal.status, automation: terminal.automation, revision: terminal.revision };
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
  if ((view.status === "facts" || view.status === "planning" || view.status === "rights") && view.more !== null && !isToken(view.more)) throw Error();
  switch (view.status) {
    case "outreach":
      if (!revision(view.revision)) throw Error();
      inspectControls(view, command, previous);
      break;
    case "scheduling":
      if (view.note !== null && !revision(view.note.revision)) throw Error();
      inspectControls(view, command, previous, note);
      break;
    case "automation":
      inspectAutomation(view, command, previous);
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
      if (!(command.op === "search" || command.op === "more") || !flags(view.partial) || !bounded(view.rows, 16) || !recall(view)
        || view.rows.some(row => !fact(row) || "text" in row || row.can_save && !view.access.save || row.project && !view.access.view)
        || (view.more && view.rows.length !== 16)
        || new Set(view.rows.map(row => row.space + "/" + row.fact)).size !== view.rows.length) throw Error();
      break;
    case "fact": {
      if (command.op !== "fact" || previous?.status !== "facts" || !view.access.view
        || !fact(view.row) || !safeText(view.text, 3072, true) || !recall(view)) throw Error();
      const prior = previous.rows.find(row => row.handle === command.handle);
      if (!prior || prior.fact !== view.row.fact || prior.space !== view.row.space || prior.revision !== view.row.revision
        || prior.project !== view.row.project || prior.updated !== view.row.updated || prior.can_save !== view.row.can_save
        || prior.read_revision !== view.row.read_revision || prior.inference_revision !== view.row.inference_revision
        || prior.outreach_revision !== view.row.outreach_revision) throw Error();
      break;
    }
    case "shared":
      if (command.op !== "shared" || !sharing(previous) || !revision(view.revision, true)
        || !bounded(view.spaces, 32) || !bounded(view.assistants, 64) || (view.revision === "0" && view.spaces.length > 0)
        || view.spaces.some(row => !sharedCounts(row))
        || new Set(view.spaces.map(row => row.space)).size !== view.spaces.length
        || view.assistants.some(row => !identity(row.instance) || !flags(row.active)
          || (row.provider !== null && !safeText(row.provider, 128)) || (row.model !== null && !safeText(row.model, 128)))
        || new Set(view.assistants.map(row => row.instance)).size !== view.assistants.length) throw Error();
      break;
    case "shared_space": {
      if (command.op !== "shared_space" || previous?.status !== "shared" || previous.review) throw Error();
      const { space, grants, records } = view;
      const opened = previous.spaces.find(row => row.handle === command.handle);
      if (!opened || opened.space !== space.space || !sharedCounts(space) || !bounded(grants, 64)
        || grants.some(row => !sharedTerms(row) || !revision(row.revision)
          || !["active", "expired", "paused", "unavailable", "model_changed"].includes(row.state)
          || (row.state === "expired" && row.expires_at === null) || (row.state === "model_changed" && row.right !== "read"))
        || new Set(grants.map(row => [row.instance, row.right, row.purpose].join("/"))).size !== grants.length
        || !sharedRecords(records) || records.length !== space.records) throw Error();
      break;
    }
    case "rights":
      if (!(command.op === "rights" && sharing(previous) || command.op === "more") || !flags(view.can_grant, view.can_revoke)
        || !bounded(view.rows, 16) || !bounded(view.rows.flatMap(row => row.held), 64) || !bounded(view.devices, 32)
        || view.rows.some(row => !rightRow(row, view.can_grant)) || view.more && view.rows.length !== 16
        || new Set(view.rows.map(row => row.space + "/" + (row.fact ?? ""))).size !== view.rows.length
        || view.devices.some(row => !safeText(row.device, 256))
        || new Set(view.devices.map(row => row.device)).size !== view.devices.length
        || !Array.isArray(view.proposals) || view.proposals.length > 8
        || view.proposals.some(row => !rightTarget(row, row.right) || !safeText(row.device, 256) || !date(row.valid_until)
          || row.expires_at !== null && !date(row.expires_at))
        || !view.can_grant && (view.devices.length > 0 || view.proposals.length > 0)) throw Error();
      break;
    case "space_settings":
      if (command.op !== "space_settings" || !sharing(previous) || !flags(view.can_change, view.can_shorten)
        || !bounded(view.rows, 32) || view.rows.some(row => !settingsRow(row))
        || new Set(view.rows.map(row => row.space)).size !== view.rows.length) throw Error();
      break;
    case "planning": {
      const { goal, plan, tasks, offset } = view;
      if (command.op === "more" && (previous?.status !== "planning" || !plan || previous.plan?.id !== plan.id
        || previous.plan.revision !== plan.revision || offset !== previous.offset + previous.tasks.length)) throw Error();
      if (!(command.op === "planning" && offset === 0 || command.op === "more") || !bounded(tasks, 8)
        || !Number.isInteger(offset) || offset < 0 || !plan && (tasks.length || offset || view.more)
        || (goal !== null && (!item(goal) || !goalRow(goal, view.writable, false)))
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
    case "goal_draft": {
      const { state, draft, current } = view;
      const open = state === "open";
      const usable = open || state === "empty" || state === "activated";
      if (command.op !== "goal_draft" || !usable && state !== "not_released" && state !== "unclear"
        || !flags(view.can_create, view.can_activate) || usable && !view.writable
        || (draft !== null) !== open || view.can_activate && !open
        || (draft !== null && (!item(draft) || !goalRow(draft, view.writable, true) || draft.status !== "draft"))
        || (current !== null && (!open && state !== "empty" || "handle" in current
          || !goalRow(current, view.writable, true) || current.id === draft?.id))
        || view.can_create && state !== "empty" && state !== "activated" || state === "empty" && !view.can_create) throw Error();
      break;
    }
    default: throw Error();
  }
  if ((view.status === "facts" || view.status === "fact") && view.recall_ms !== undefined) {
    return { ...view, recall_until: performance.now() + view.recall_ms };
  }
  return view;
}
