import { useState } from "react";

import { permittedControl, type Contact, type Outreach, type ScheduleItem, type Scheduling } from "@/lib/assistantControls";
import type { Change, Current, ManagementCommand } from "@/lib/assistantManagement";
import { ScheduleRow } from "./NotebookPanel";

type Props = { busy: boolean; invoke: (operation: ManagementCommand) => void };

function time(value: string) {
  return new Date(value).toLocaleString("de-DE", { dateStyle: "medium", timeStyle: "long" });
}
function localZone() {
  return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
}
// Refuse a non-existent clock reading at a daylight-saving transition.
// The confirmation also shows the exact UTC instant for an ambiguous hour.
function toInstant(value: string) {
  const local = new Date(value);
  if (!Number.isFinite(local.getTime())) return "";
  const check = new Date(local.getTime() - local.getTimezoneOffset() * 60_000).toISOString();
  return check.slice(0, 16) === value ? local.toISOString() : "";
}
function minuteLabel(value: number) {
  return String(Math.floor(value / 60)).padStart(2, "0") + ":" + String(value % 60).padStart(2, "0");
}
function minutes(value: string) {
  return /^\d{2}:\d{2}$/.test(value) ? Number(value.slice(0, 2)) * 60 + Number(value.slice(3)) : -1;
}

function Preview({ label, view, change, busy, invoke }: Props & {
  label: string; view: Scheduling | Outreach; change: Change;
}) {
  return <button disabled={busy || !permittedControl(view, change)}
    onClick={() => invoke({ op: "preview", change })}>{label}</button>;
}

function Reminder({ view, ...controls }: Props & { view: Scheduling }) {
  const [id, setId] = useState("");
  const [due, setDue] = useState("");
  const [expiry, setExpiry] = useState("");
  return <article>
    <h3>Einmalige Erinnerung</h3>
    <p>Notiz <bdi>{view.note?.id}</bdi> · Revision {view.note?.revision}</p>
    <p>Der vollständige Text erscheint in der Vorschau. Die Erinnerung verwendet die Zeitzone {localZone()}.</p>
    <label>Neue Kennung
      <input maxLength={80} spellCheck={false} autoComplete="off" disabled={controls.busy} value={id}
        onChange={event => setId(event.currentTarget.value)} />
      <small>Beginne mit einem Buchstaben oder einer Ziffer. Bindestriche und Unterstriche sind erlaubt.</small>
    </label>
    <label>Termin
      <input type="datetime-local" value={due} disabled={controls.busy} onChange={event => setDue(event.currentTarget.value)} />
    </label>
    <label>Gültig bis
      <input type="datetime-local" value={expiry} disabled={controls.busy} onChange={event => setExpiry(event.currentTarget.value)} />
    </label>
    <p>Das Ende muss nach dem Termin liegen, spätestens in 366 Tagen und vor Ablauf der Freigabe am {time(view.expires_at)}.</p>
    <Preview {...controls} label="Erinnerung prüfen" view={view} change={{
      kind: "remind", id, due_at: toInstant(due), expires_at: toInstant(expiry), time_zone: localZone(),
    }} />
  </article>;
}

function Scheduled({ view, item, ...controls }: Props & { view: Scheduling; item: ScheduleItem }) {
  const [due, setDue] = useState("");
  const handle = item.handle;
  const active = Date.parse(item.expires_at) > Date.parse(view.checked_at);
  const planned = item.status === "scheduled";
  return <section>
    <ScheduleRow row={item} />
    {item.busy ? <p>Eine Ausführung oder Veröffentlichung steht aus. Änderungen sind gesperrt.</p>
      : active && (planned || item.status === "paused") && <>
        {planned && item.kind === "reminder" && item.next_due && <>
          <label>Späterer Termin in {localZone()}
            <input type="datetime-local" disabled={controls.busy} value={due} onChange={event => setDue(event.currentTarget.value)} />
          </label>
          <Preview {...controls} view={view} label="Verschiebung prüfen"
            change={{ kind: "snooze", handle, due_at: toInstant(due) }} />
        </>}
        <div className="assistant-bar">
          {planned && <Preview {...controls} label="Pause prüfen" view={view} change={{ kind: "pause_schedule", handle }} />}
          <Preview {...controls} label="Abbruch prüfen" view={view} change={{ kind: "cancel_schedule", handle }} />
        </div>
      </>}
  </section>;
}

export function Schedules({ view, ...controls }: Props & { view: Scheduling }) {
  return <>
    <h3>Zeitpläne verwalten</h3>
    <p>Termine in deiner Browser-Zeitzone {localZone()}. Die ursprüngliche Zeitzone steht bei jedem Zeitplan.</p>
    {view.note ? <Reminder key={view.checked_at} view={view} {...controls} />
      : <p>Für eine Erinnerung öffne im Notizbuch eine eigene, ungeschützte Notiz mit höchstens 4096 Bytes.</p>}
    {!view.rows.length && <p>Keine eingetragenen Zeitpläne.</p>}
    {view.rows.map(item => <Scheduled key={item.handle} item={item} view={view} {...controls} />)}
    {view.more && <button disabled={controls.busy} onClick={() => controls.invoke({ op: "more", cursor: view.more! })}>
      Weitere Zeitpläne
    </button>}
  </>;
}

function Quiet({ view, row, index, ...controls }: Props & { view: Outreach; row: Contact; index: number }) {
  const [start, setStart] = useState(minuteLabel(row.from_minute));
  const [end, setEnd] = useState(minuteLabel(row.until_minute));
  return <article>
    <h3>Kontakt {index + 1} · {row.time_zone}</h3>
    <p>Gültig bis {time(row.expires_at)}</p>
    <p>Ruhezeit {minuteLabel(row.from_minute)}–{minuteLabel(row.until_minute)} Uhr</p>
    {view.writable && <>
      <div className="assistant-bar">
        <label>Ab
          <input type="time" value={start} disabled={controls.busy} onChange={event => setStart(event.currentTarget.value)} />
        </label>
        <label>Bis
          <input type="time" value={end} disabled={controls.busy} onChange={event => setEnd(event.currentTarget.value)} />
        </label>
      </div>
      <p>Die neue Ruhezeit muss alle bisherigen Minuten einschließen und länger sein.</p>
      <div className="assistant-bar">
        <Preview {...controls} label="Längere Ruhezeit prüfen" view={view}
          change={{ kind: "quiet_hours", handle: row.handle, from_minute: minutes(start), until_minute: minutes(end) }} />
        <Preview {...controls} label="Rücknahme prüfen" view={view} change={{ kind: "withdraw_contact", handle: row.handle }} />
      </div>
    </>}
  </article>;
}

export function Contacts({ view, ...controls }: Props & { view: Outreach }) {
  const [until, setUntil] = useState("");
  return <>
    <h3>Gesprächsanstöße · Revision {view.revision}</h3>
    <p>{view.enabled ? "Aktiviert" : "Beendet"}{view.paused_until && " · Pausiert bis " + time(view.paused_until)}</p>
    {view.can_watch && <>
      <h3>Hinweise im Vordergrund</h3>
      <p>Zeigt bei geöffnetem Gespräch auf diesem Gerät einen Hinweis auf neue ungelesene Nachrichten.
        Die Nachrichten bleiben ungelesen. Es werden keine Systembenachrichtigungen versendet.</p>
      <Preview {...controls} view={view} label={view.watching ? "Hinweise ausschalten…" : "Hinweise einschalten…"}
        change={{ kind: "watch_inbox", enabled: !view.watching }} />
    </>}
    {view.enabled && view.writable && <>
      <h3>Alle optionalen Kontakte</h3>
      <label>Pausieren bis · {localZone()}
        <input type="datetime-local" value={until} disabled={controls.busy} onChange={event => setUntil(event.currentTarget.value)} />
      </label>
      <p>Eine Pause darf höchstens 24 Stunden dauern. Eine bestehende Pause lässt sich hier nur verlängern.</p>
      <div className="assistant-bar">
        <Preview {...controls} view={view} label="Kontaktpause prüfen" change={{ kind: "pause_outreach", until: toInstant(until) }} />
        <Preview {...controls} view={view} label="Beenden prüfen" change={{ kind: "stop_outreach" }} />
      </div>
    </>}
    {!!view.contacts.length && <p>Die Uhrzeiten der Ruhefenster gelten in der jeweils angegebenen Zeitzone.</p>}
    {view.contacts.map((row, i) => <Quiet key={row.handle} row={row} index={i} view={view} {...controls} />)}
  </>;
}

export function ControlSummary({ view, change }: { view: Current; change: Change }) {
  if (view.status === "outreach") {
    const index = "handle" in change ? view.contacts.findIndex(row => row.handle === change.handle) : -1;
    const row = view.contacts[index];
    return <>
      <h3>Gesprächsanstöße · Revision {view.revision}</h3>
      {row && <p>Kontakt {index + 1} · {row.time_zone} · Gültig bis {time(row.expires_at)}</p>}
      {change.kind === "quiet_hours" && row && <p>Ruhezeit von {minuteLabel(row.from_minute)}–{minuteLabel(row.until_minute)}
        {" "}auf {minuteLabel(change.from_minute)}–{minuteLabel(change.until_minute)} Uhr verlängern</p>}
      {change.kind === "withdraw_contact" && <p>Diesen Kontakt zurückziehen.</p>}
      {change.kind === "stop_outreach" && <p>Alle optionalen Gesprächsanstöße beenden. Die erneute Einrichtung ist nur lokal möglich.</p>}
      {change.kind === "pause_outreach" && <p>Alle optionalen Kontakte bis {time(change.until)} pausieren · {change.until}</p>}
      {change.kind === "watch_inbox" && <p>Hinweise auf neue Nachrichten im Vordergrund auf diesem Gerät {change.enabled ? "aktivieren" : "deaktivieren"}.</p>}
    </>;
  }
  if (view.status !== "scheduling") return null;
  if (change.kind === "remind") return <>
    <h3>Erinnerung {change.id} aus {view.note?.id} · Revision {view.note?.revision}</h3>
    <pre className="assistant-note-body">{view.review?.message}</pre>
    <p>Termin {time(change.due_at)} · {change.time_zone} · {change.due_at}</p>
    <p>Gültig bis {time(change.expires_at)} · {change.expires_at}</p>
  </>;
  const item = "handle" in change && view.rows.find(row => row.handle === change.handle);
  return item ? <>
    <ScheduleRow row={item} />
    {change.kind === "snooze" && <p>Verschieben auf {time(change.due_at)} · {change.due_at}</p>}
    {change.kind === "pause_schedule" && <p>Diesen Zeitplan pausieren. Die Fortsetzung ist nur lokal möglich.</p>}
    {change.kind === "cancel_schedule" && <p>Diesen Zeitplan endgültig abbrechen.</p>}
  </> : null;
}
