import { useState, type ReactNode } from "react";

import {
  fields, scopes, values, goalStates, taskStates, rights, safeText,
  type Change, type Current, type Management, type ManagementCommand, type Planning, type Proposal,
} from "@/lib/assistantManagement";
import { AutomationRow, Automations, Contacts, ControlSummary, Schedules } from "./AutomationControls";
import { ScheduleRow } from "./NotebookPanel";
import { CodeForm } from "./CodeForm";
import { GoalDraftView, GoalEdit, GoalFacts, GoalSummary, noEffect, type GoalFormState } from "./GoalControls";
import { MemoryPanel, RightsSummary, SettingsSummary, SharedSummary } from "./MemoryPanel";
import type { Run } from "./useAssistant";

type Invoke = (op: ManagementCommand, code?: string) => void;

function ProposalDetails({ row }: { row: Proposal }) {
  return <>
    <h3>{fields[row.field]} · {scopes[row.scope]}</h3>
    <p>{row.correction ? "Korrektur" : "Vorschlag"} · {row.prior && <>Bisher {values[row.prior]} → </>}
      <strong>{values[row.value]}</strong></p>
  </>;
}

function Summary({ view, change }: { view: Current; change: Change }) {
  if (view.status === "shared" || view.status === "shared_space") return <SharedSummary view={view} change={change} />;
  if (view.status === "rights") return <RightsSummary view={view} change={change} />;
  if (view.status === "space_settings") return <SettingsSummary view={view} change={change} />;
  if (view.status === "scheduling" || view.status === "outreach" || view.status === "automation") {
    return <ControlSummary view={view} change={change} />;
  }
  if (change.kind === "create_goal" || change.kind === "edit_goal_details" || change.kind === "activate_goal") {
    return <GoalSummary view={view} change={change} />;
  }
  if (change.kind === "learn" && view.status === "learning") {
    const row = view.rows.find(item => item.handle === change.proposal);
    return row && <><ProposalDetails row={row} /><p>{change.accept ? "Vorschlag übernehmen" : "Vorschlag ablehnen"}</p></>;
  }
  if (change.kind === "select" && view.status === "memory") {
    const source = (key: string) => view.sources.find(item => item.handle === key)?.space;
    return <><h3>Speicherauswahl ersetzen · Revision {view.revision}</h3>
      <p>Lesen aus {change.read.map(source).join(", ") || "keiner Quelle"}</p>
      <p>{change.write ? "Speichern in " + source(change.write) : "Schreibziel entfernen"}</p></>;
  }
  if (change.kind === "create" && view.status === "memory") {
    const source = view.sources.find(item => item.handle === change.source);
    return <><h3>{source?.space} / {change.fact} anlegen</h3>
      {source?.shared && <p>Diese Quelle ist geteilt.</p>}
      <pre className="assistant-note-body">{change.text}</pre></>;
  }
  if (!("handle" in change)) return null;
  if (view.status === "fact" || view.status === "facts") {
    const row = view.status === "fact" ? view.row : view.rows.find(item => item.handle === change.handle);
    if (!row) return null;
    return <>
      <h3>{row.space} / {row.fact} · Revision {row.revision}</h3>
      {view.status === "fact" && <pre className="assistant-note-body">{view.text}</pre>}
      {change.kind === "revoke" && <p>Recht „{rights[change.right]}“ entziehen · Revision {row[({
        read: "read_revision", inference: "inference_revision", outreach: "outreach_revision",
      } as const)[change.right]]}</p>}
      {change.kind === "forget" && <p>Der Eintrag wird gelöscht.</p>}
      {change.kind === "correct" && <><p>Durch diesen Text ersetzen</p><pre className="assistant-note-body">{change.text}</pre></>}
    </>;
  }
  if (view.status === "planning") {
    const goal = view.goal?.handle === change.handle ? view.goal : null;
    const task = view.tasks.find(row => row.handle === change.handle);
    return <>
      <h3>{goal ? "Ziel" : "Aufgabe"} {goal?.id ?? task?.id} · Revision {goal?.revision ?? view.plan?.revision}</h3>
      <p>{goal?.statement ?? task?.objective}</p>
      {"text" in change ? <><p>Neuer Entwurf</p><p>{change.text}</p></>
        : <p>Status auf „Gesperrt“ setzen. Laufende Aufträge bleiben davon unberührt.</p>}
    </>;
  }
  return null;
}

function PlanRow({ row, text, label, goal, facts, form, busy, invoke }: {
  row: NonNullable<Planning["goal"]> | Planning["tasks"][number]; text: string; label: string;
  goal?: boolean; facts?: ReactNode; form?: ReactNode; busy: boolean; invoke: Invoke;
}) {
  const [draft, setDraft] = useState(text);
  return <article>
    {facts ?? <><p><bdi>{row.id}</bdi> · {label}</p><p>{text}</p></>}
    {form ?? (row.can_edit && <>
      <label>{goal ? "Zielentwurf" : "Aufgabenentwurf"}
        <input autoComplete="off" spellCheck={false} disabled={busy} maxLength={512} value={draft}
          onChange={event => setDraft(event.currentTarget.value)} />
        <small>{new TextEncoder().encode(draft).length} von 512 Bytes</small>
      </label>
      <button disabled={busy || text === draft || !safeText(draft, 512)} onClick={() => invoke({
        op: "preview", change: { kind: goal ? "edit_goal" : "edit_task", handle: row.handle, text: draft },
      })}>Änderung prüfen</button>
    </>)}
    {row.can_block && <button disabled={busy} onClick={() => invoke({
      op: "preview", change: { kind: goal ? "block_goal" : "block_task", handle: row.handle },
    })}>Sperre prüfen</button>}
  </article>;
}

type GoalForms = { form?: GoalFormState; setForm: (form: GoalFormState) => void };

function PlanView({ view, busy, invoke, ...forms }: GoalForms & { view: Planning; busy: boolean; invoke: Invoke }) {
  const { goal, plan } = view;
  return <>
    {goal && <>
      <h3>Ziel · Revision {goal.revision}</h3>
      <PlanRow key={goal.handle} row={goal} text={goal.statement} label={goalStates[goal.status]} goal
        facts={<GoalFacts goal={goal} />} form={goal.details?.can_edit
          ? <GoalEdit view={view} goal={goal} busy={busy || !view.writable} invoke={invoke} {...forms} /> : undefined}
        busy={busy || !view.writable} invoke={invoke} />
      <p>{noEffect}</p>
    </>}
    {plan && <>
      <h3>Plan · Revision {plan.revision}</h3>
      <p>{plan.statement}</p>
      <p>{plan.completed} von {plan.total} Aufgaben erledigt</p>
      {!!view.tasks.length && <p>Aufgaben {view.offset + 1}–{view.offset + view.tasks.length}</p>}
      {view.tasks.map(task => <PlanRow key={task.handle} row={task} text={task.objective}
        label={taskStates[task.status]} busy={busy || !view.writable} invoke={invoke} />)}
      {view.more && <button disabled={busy} onClick={() => invoke({ op: "more", cursor: view.more! })}>Weitere Aufgaben</button>}
    </>}
    {!goal && !plan && <p>Kein Ziel oder Plan freigegeben.</p>}
  </>;
}

const notices = {
  unavailable: "Dieser Bereich ist für dieses Gerät nicht verfügbar.",
  expired: "Die Ansicht ist abgelaufen. Rufe den aktuellen Stand erneut ab.",
  uncertain: "Die Änderung ist nicht bestätigt. Prüfe den aktuellen Stand, bevor du erneut entscheidest.",
  conflict: "Der Stand hat sich geändert. Rufe ihn erneut ab.",
  protected: "Dieser Eintrag ist geschützt.",
  applied: "Änderung gespeichert. Für weitere Änderungen kann eine neue Gerätefreigabe erforderlich sein.",
  rejected: "Vorschlag abgelehnt.",
  unchanged: "Der geprüfte Wert gilt bereits.",
  not_offered: "Diese Funktion ist auf diesem Server nicht verfügbar. Er braucht eine neuere harw-Version.",
};

export function ManagementPanel({ view, host, busy, pending, run, dismiss, extra }: {
  view?: Management; host: string; busy: boolean; pending: boolean; run: Run; dismiss: () => void;
  extra?: ReactNode;
}) {
  // An expired page must not discard typed text. A sent change ends the form,
  // whatever its outcome.
  const [form, setForm] = useState<GoalFormState>();
  const invoke: Invoke = (operation, code) => {
    if (operation.op === "apply") setForm(undefined);
    void run({ action: "manage", operation }, code);
  };
  const page = view && "valid_ms" in view ? view : undefined;
  const request = page?.review;
  const disabled = pending || busy;
  return <section className="assistant-details">
    <h2>Verwaltung</h2>
    <p>Jeder Bereich erfordert eine eigene Freigabe am Eigentümergerät.</p>
    {pending && <p>Prüfe zuerst den offenen Nachrichtenempfang.</p>}
    <div className="assistant-bar">
      <button disabled={disabled} onClick={() => invoke({ op: "learning" })}>Lernvorschläge</button>
      <button disabled={disabled} onClick={() => invoke({ op: "memory" })}>Gedächtnis</button>
      <button disabled={disabled} onClick={() => invoke({ op: "planning" })}>Ziele und Plan</button>
      <button disabled={disabled} onClick={() => invoke({ op: "goal_draft" })}>Zielentwurf</button>
      <button disabled={disabled} onClick={() => invoke({ op: "scheduling", note: null })}>Zeitpläne</button>
      <button disabled={disabled} onClick={() => invoke({ op: "outreach" })}>Kontakte und Hinweise</button>
    </div>
    {view && !("valid_ms" in view) && <p role="status">{notices[view.status]}
      {view.revision && " · Revision " + view.revision}{view.replay && " · Bereits ausgeführt"}</p>}
    {view && !("valid_ms" in view) && view.scheduled && <ScheduleRow row={view.scheduled} />}
    {view && !("valid_ms" in view) && view.automation && <AutomationRow row={view.automation} />}
    {page && request ? <article>
      <h3>Änderung bestätigen</h3>
      <Summary view={page} change={request.change} />
      <p>Diese Vorschau läuft nach spätestens 90 Sekunden ab.</p>
      {request.device ? <>
        <p>Vergleiche die Prüfsumme auf beiden Geräten.</p><code>{request.fingerprint}</code>
        <CodeForm key={request.handle} host={host} label="Änderung bestätigen" review={request.handle}
          disabled={disabled} onCode={code => invoke({ op: "apply", review: request.handle, change: request.change }, code)} />
      </> : <button disabled={disabled} className="primary" onClick={() => invoke({
        op: "apply", review: request.handle, change: request.change,
      })}>Jetzt bestätigen</button>}
      <button disabled={busy} onClick={dismiss}>Vorschau verwerfen</button>
    </article> : <>
      {page?.status === "learning" && <>
        <h3>Lernvorschläge · Persona-Revision {page.revision}</h3>
        {!page.rows.length && <p>Keine offenen Vorschläge.</p>}
        {page.rows.map(row => <article key={row.handle}>
          <ProposalDetails row={row} />
          <div className="assistant-bar">
            {[true, false].map(accept => <button key={String(accept)} disabled={disabled || !page.writable}
              onClick={() => invoke({ op: "preview", change: { kind: "learn", accept, proposal: row.handle } })}>
              {accept ? "Übernahme prüfen" : "Ablehnung prüfen"}
            </button>)}
          </div>
        </article>)}
      </>}
      {page?.status === "scheduling" && <Schedules view={page} busy={disabled} invoke={invoke} />}
      {page?.status === "automation" && <Automations view={page} busy={disabled} invoke={invoke} />}
      {page?.status === "outreach" && <Contacts key={page.checked_at} view={page} busy={disabled} invoke={invoke} />}
      {page?.status === "planning" && <PlanView view={page} busy={disabled} invoke={invoke} form={form} setForm={setForm} />}
      {page?.status === "goal_draft" && <GoalDraftView view={page} busy={disabled} invoke={invoke} form={form} setForm={setForm} />}
      {(page?.status === "memory" || page?.status === "facts" || page?.status === "fact"
        || page?.status === "shared" || page?.status === "shared_space" || page?.status === "rights"
        || page?.status === "space_settings")
        && <MemoryPanel view={page} busy={disabled} invoke={invoke} />}
      {extra}
    </>}
  </section>;
}
