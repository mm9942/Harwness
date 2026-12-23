import {
  goalPriorities, goalStates, permittedGoal,
  type Change, type Current, type GoalDraft, type GoalPriority, type GoalText, type ManagementCommand,
} from "@/lib/assistantManagement";

type Handled = GoalText & { handle: string };
/** Typed values of one goal. A page ends before every form is finished, so
 * the panel keeps them. The key names the goal and its revision. */
export type GoalFormState = {
  key: string; text: string; priority: GoalPriority | "";
  /** Exactly what is sent. Null removes the date, an empty text is not a time. */
  due_at: string | null;
  /** The same time in the input, which knows no seconds. */
  local: string;
  criteria: string; goals: string;
};
type FormProps = {
  busy: boolean; form?: GoalFormState; setForm: (form: GoalFormState) => void;
};
type Props = FormProps & { invoke: (operation: ManagementCommand) => void };

export const noEffect = "Ein Ziel, eine Fälligkeit oder eine Abhängigkeit startet, sperrt und beendet nichts.";
const states: Record<GoalDraft["state"], string> = {
  not_released: "Diese Freigabe umfasst keine Ziele. Der Eigentümer muss die Planungsfreigabe am Server mit --new-plans neu bestätigen.",
  empty: "Es gibt noch keinen Zielentwurf.",
  open: "Der Entwurf ist offen. Er ist nicht das aktuelle Ziel.",
  activated: "Der letzte Entwurf wurde zum aktuellen Ziel. Die Planungsfreigabe muss danach eventuell neu bestätigt werden.",
  unclear: "Eine Änderung des Entwurfs wurde unterbrochen. Nur der Eigentümer kann das am Server klären. Wiederhole die Änderung nicht.",
};

function time(value: string) {
  return new Date(value).toLocaleString("de-DE", { dateStyle: "medium", timeStyle: "long" }) + " · " + value;
}
// Refuse a non-existent clock reading at a daylight-saving transition.
// The confirmation also shows the exact UTC instant for an ambiguous hour.
function toInstant(value: string) {
  const local = new Date(value);
  if (!Number.isFinite(local.getTime())) return "";
  const check = new Date(local.getTime() - local.getTimezoneOffset() * 60_000).toISOString();
  return check.slice(0, 16) === value ? local.toISOString() : "";
}
function toLocal(value: string) {
  const due = new Date(value);
  const local = new Date(due.getTime() - due.getTimezoneOffset() * 60_000);
  // The input knows only years with four digits.
  return Number.isFinite(local.getTime()) && /^\d{4}-/.test(local.toISOString()) ? local.toISOString().slice(0, 16) : "";
}
function rows(value: string) {
  return value.split("\n").filter(row => row.trim());
}
function same(a: string[], b: string[]) {
  return a.length === b.length && a.every((row, index) => row === b[index]);
}

function start(goal: GoalText | null): GoalFormState {
  const details = goal?.details;
  const due_at = details?.due_at ?? null;
  return {
    key: goal ? goal.id + "/" + goal.revision : "new", text: goal?.statement ?? "", priority: details?.priority ?? "",
    due_at, local: due_at === null ? "" : toLocal(due_at),
    criteria: details?.criteria.join("\n") ?? "", goals: details?.depends_on.join("\n") ?? "",
  };
}
function current(goal: GoalText | null, form?: GoalFormState) {
  const fresh = start(goal);
  return form?.key === fresh.key ? form : fresh;
}

// Priority and due date always name the complete new value. Null as text or
// list leaves it as it is, also where this device cannot change it.
function edited(goal: Handled, state: GoalFormState): Change {
  const details = goal.details;
  const criteria = rows(state.criteria);
  const depends_on = rows(state.goals).map(row => row.trim());
  return {
    kind: "edit_goal_details", handle: goal.handle, priority: state.priority || null, due_at: state.due_at,
    text: goal.can_edit && state.text !== goal.statement ? state.text : null,
    criteria: details?.can_edit_criteria && !same(criteria, details.criteria) ? criteria : null,
    depends_on: details?.can_edit_dependencies && !same(depends_on, details.depends_on) ? depends_on : null,
  };
}
function created(state: GoalFormState): Change {
  return {
    kind: "create_goal", text: state.text, priority: state.priority || null, due_at: state.due_at,
    criteria: rows(state.criteria), depends_on: rows(state.goals).map(row => row.trim()),
  };
}

function Values({ priority, due_at, criteria, depends_on, total }: {
  priority: GoalPriority | null; due_at: string | null; criteria: string[] | null; depends_on: string[] | null; total?: number;
}) {
  const list = (items: string[] | null) => items === null ? "Unverändert" : !items.length ? "Nicht gesetzt"
    : <ul>{items.map((item, index) => <li key={index}><bdi>{item}</bdi></li>)}</ul>;
  return <dl className="assistant-facts">
    <div><dt>Priorität</dt><dd>{priority === null ? "Nicht gesetzt" : goalPriorities[priority]}</dd></div>
    <div><dt>Fälligkeit</dt><dd>{due_at === null ? "Nicht gesetzt" : time(due_at)}</dd></div>
    <div><dt>Erfolgskriterien</dt><dd>{list(criteria)}
      {total !== undefined && criteria && total > criteria.length && <p>Die ersten {criteria.length} von {total} werden angezeigt.</p>}
    </dd></div>
    <div><dt>Abhängig von Zielen</dt><dd>{list(depends_on)}</dd></div>
  </dl>;
}

/** Everything the server reported about a goal. */
export function GoalFacts({ goal }: { goal: GoalText }) {
  const { details } = goal;
  return <>
    <p><bdi>{goal.id}</bdi> · Revision {goal.revision} · {goalStates[goal.status]}</p>
    <p>{goal.statement}</p>
    {details ? <Values priority={details.priority} due_at={details.due_at} criteria={details.criteria}
      depends_on={details.depends_on} total={details.criteria_total} />
      : <p>Dieser Server meldet Priorität, Fälligkeit, Erfolgskriterien und Abhängigkeiten nicht.</p>}
  </>;
}

/** Without a goal it is the form of a new one. */
export function GoalForm({ goal, state, busy, setForm }: {
  goal: GoalText | null; state: GoalFormState; busy: boolean; setForm: (form: GoalFormState) => void;
}) {
  const set = (part: Partial<GoalFormState>) => setForm({ ...state, ...part });
  return <fieldset disabled={busy}>
    <legend>{goal ? "Ziel bearbeiten" : "Neuer Zielentwurf"}</legend>
    {(!goal || goal.can_edit) && <label>Text
      <input autoComplete="off" spellCheck={false} maxLength={512} value={state.text}
        onChange={event => set({ text: event.currentTarget.value })} />
      <small>{new TextEncoder().encode(state.text).length} von 512 Bytes</small>
    </label>}
    <label>Priorität
      <select value={state.priority} onChange={event => set({ priority: event.currentTarget.value as GoalPriority | "" })}>
        <option value="">Nicht gesetzt</option>
        {Object.entries(goalPriorities).map(([key, name]) => <option key={key} value={key}>{name}</option>)}
      </select>
    </label>
    <label>Fälligkeit
      <input type="datetime-local" value={state.local} onChange={event => {
        const local = event.currentTarget.value;
        set({ local, due_at: toInstant(local) });
      }} />
      <small>{state.due_at === null ? "Nicht gesetzt" : state.due_at ? time(state.due_at)
        : "Diese Zeit ist unvollständig oder ungültig. Ergänze sie oder entferne die Fälligkeit."}</small>
    </label>
    {state.due_at !== null && <button type="button" onClick={() => set({ local: "", due_at: null })}>Fälligkeit entfernen</button>}
    {(!goal || goal.details?.can_edit_criteria) && <label>Erfolgskriterien
      <textarea rows={4} spellCheck={false} value={state.criteria} onChange={event => set({ criteria: event.currentTarget.value })} />
      <small>Eines je Zeile, höchstens 16 verschiedene mit je 512 Bytes. Leer bedeutet keine.</small>
    </label>}
    {(!goal || goal.details?.can_edit_dependencies) && <label>Abhängig von Zielen
      <textarea rows={2} spellCheck={false} value={state.goals} onChange={event => set({ goals: event.currentTarget.value })} />
      <small>Eine Ziel-ID je Zeile, höchstens 8 verschiedene. Leer bedeutet keine.</small>
    </label>}
  </fieldset>;
}

function Check({ label, view, change, busy, invoke }: {
  label: string; view: Current; change: Change; busy: boolean; invoke: Props["invoke"];
}) {
  return <button disabled={busy || !permittedGoal(view, change)}
    onClick={() => invoke({ op: "preview", change })}>{label}</button>;
}

/** Edits all parts of the shown goal that this device can change. */
export function GoalEdit({ view, goal, busy, invoke, form, setForm }: Props & { view: Current; goal: Handled }) {
  const state = current(goal, form);
  return <>
    <GoalForm goal={goal} state={state} busy={busy} setForm={setForm} />
    <Check label="Änderung prüfen" view={view} change={edited(goal, state)} busy={busy} invoke={invoke} />
  </>;
}

export function GoalDraftView({ view, invoke, form, setForm, ...rest }: Props & { view: GoalDraft }) {
  const { draft } = view;
  const busy = rest.busy || !view.writable;
  const state = current(null, form);
  return <>
    <h3>Zielentwurf</h3>
    <p>{states[view.state]}</p>
    {(view.state === "empty" || view.state === "open") && !view.current && !view.can_activate
      && <p>Für dieses Gerät ist kein aktuelles Ziel freigegeben.</p>}
    {draft && !view.can_activate && <p>{draft.can_edit
      ? "Der Entwurf kann jetzt nicht zum aktuellen Ziel werden. Möglicherweise hat das Projekt ein aktuelles Ziel, das für dieses Gerät nicht freigegeben ist. Dann muss der Eigentümer es mit --goal freigeben."
      : "Der Entwurf kann nicht zum aktuellen Ziel werden, weil sein Text nicht vollständig angezeigt werden kann. Der Eigentümer muss ihn am Server prüfen."}</p>}
    <p>{noEffect}</p>
    {draft && <article>
      <h4>Entwurf</h4>
      <GoalFacts goal={draft} />
      {view.can_activate && <Check label="Als aktuelles Ziel prüfen" view={view} busy={busy} invoke={invoke}
        change={{ kind: "activate_goal", handle: draft.handle }} />}
      {draft.details?.can_edit && <GoalEdit view={view} goal={draft} busy={busy} invoke={invoke} form={form} setForm={setForm} />}
    </article>}
    {view.current && <article><h4>Aktuelles Ziel</h4><GoalFacts goal={view.current} /></article>}
    {view.can_create && <article>
      <GoalForm goal={null} state={state} busy={busy} setForm={setForm} />
      <Check label="Entwurf prüfen" view={view} change={created(state)} busy={busy} invoke={invoke} />
    </article>}
  </>;
}

/** The confirmation. An activation shows both goals as the server returned them. */
export function GoalSummary({ view, change }: { view: Current; change: Change }) {
  if (change.kind === "activate_goal") {
    const goals = view.review?.goals;
    if (!goals) return <p role="alert">Die Vorschau ist unvollständig. Bestätige sie nicht.</p>;
    return <>
      <h3>Dieser Entwurf wird zum aktuellen Ziel</h3>
      <GoalFacts goal={goals.goal} />
      {goals.replaces ? <><h3>Er ersetzt dieses Ziel</h3><GoalFacts goal={goals.replaces} /></>
        : <p>Das Projekt hat kein aktuelles Ziel. Es wird kein Ziel ersetzt.</p>}
      <p>{noEffect}</p>
    </>;
  }
  if (change.kind !== "create_goal" && change.kind !== "edit_goal_details") return null;
  const goal = view.status === "planning" ? view.goal : view.status === "goal_draft" ? view.draft : null;
  return <>
    <h3>{change.kind === "create_goal" ? "Zielentwurf anlegen"
      : <>Ziel <bdi>{goal?.id}</bdi> ändern · Revision {goal?.revision}</>}</h3>
    <p>{change.text === null ? "Text unverändert" : change.text}</p>
    <Values priority={change.priority} due_at={change.due_at} criteria={change.criteria} depends_on={change.depends_on} />
    <p>{noEffect}</p>
  </>;
}
