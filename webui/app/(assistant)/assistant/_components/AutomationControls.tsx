import { useState, type JSX } from "react";

import {
  automationKinds, automationStates, canRunNow, pageUrl, permittedAutomation, permittedControl, timingZone, weekdays,
  type Automation, type AutomationEntry, type AutomationItem, type AutomationRule, type AutomationTiming,
  type Contact, type Outreach, type ScheduleItem, type Scheduling, type Weekday,
} from "@/lib/assistantControls";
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
  label: string; view: Scheduling | Outreach | Automation; change: Change;
}) {
  const permitted = view.status === "automation" ? permittedAutomation(view, change) : permittedControl(view, change);
  return <button disabled={busy || !permitted}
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
    <p>Wiederkehrende Erinnerungen, Seitenprüfungen, Bearbeiten und Fortsetzen benötigen ein gesondertes Automatisierungsrecht.
      {view.note && " Die geöffnete Notiz bleibt ausgewählt."}</p>
    <button disabled={controls.busy} onClick={() => controls.invoke({ op: "automation" })}>Automatisierungen öffnen</button>
    {view.note ? <Reminder key={view.checked_at} view={view} {...controls} />
      : <p>Für eine Erinnerung öffne im Notizbuch eine eigene, ungeschützte Notiz mit höchstens 4096 Bytes.</p>}
    {!view.rows.length && <p>Keine eingetragenen Zeitpläne.</p>}
    {view.rows.map(item => <Scheduled key={item.handle} item={item} view={view} {...controls} />)}
    {view.more && <button disabled={controls.busy} onClick={() => controls.invoke({ op: "more", cursor: view.more! })}>
      Weitere Zeitpläne
    </button>}
  </>;
}

type Mode = "once" | "interval" | AutomationRule["kind"];
const modes: Record<Mode, string> = {
  once: "Einmalig", interval: "In festem Abstand", daily: "Täglich", weekdays: "An Wochentagen", month_day: "Monatlich",
};
const names = Object.keys(weekdays) as Weekday[];

// Reminders are exact. New checks may start up to five minutes late, so
// that several of them do not reach a page in the same second. A calendar
// rule starts with the shown page, and the host skips dates in the past.
function useTiming(research: boolean, jitter: number, starts_at: string, busy: boolean): [JSX.Element, AutomationTiming] {
  const [mode, setMode] = useState<Mode>(research ? "interval" : "once");
  const [first, setFirst] = useState("");
  const [gap, setGap] = useState("60");
  const [clock, setClock] = useState("08:00");
  const [days, setDays] = useState<Weekday[]>([]);
  const [monthDay, setMonthDay] = useState("1");
  const [limit, setLimit] = useState<"count" | "until">("count");
  const [runs, setRuns] = useState("10");
  const [last, setLast] = useState("");
  const [expiry, setExpiry] = useState("");
  const calendar = mode !== "once" && mode !== "interval";
  const counted = mode === "interval" || calendar && limit === "count";
  const time_zone = localZone();
  const expires_at = toInstant(expiry);
  let timing: AutomationTiming;
  if (mode === "once") timing = { kind: "once", due_at: toInstant(first), time_zone, expires_at };
  else if (mode === "interval") {
    timing = { kind: "interval", first_due: toInstant(first), time_zone, seconds: Number(gap) * 60, max_runs: Number(runs), expires_at };
  } else {
    const rule: AutomationRule = mode === "daily" ? { kind: "daily" }
      : mode === "weekdays" ? { kind: "weekdays", days: names.filter(day => days.includes(day)) }
        : { kind: "month_day", day: Number(monthDay) };
    timing = { kind: "calendar", starts_at, expires_at, recurrence: {
      time_zone, rule, wall_minute: minutes(clock), jitter_seconds: research ? jitter : 0,
      end: limit === "count" ? { kind: "count", runs: Number(runs) } : { kind: "until", date: last },
    } };
  }
  const offered = (Object.keys(modes) as Mode[]).filter(item => item !== (research ? "once" : "interval"));
  return [<fieldset key="timing" disabled={busy}>
    <legend>Zeitplan in {time_zone}</legend>
    <label>Art
      <select value={mode} onChange={event => setMode(event.currentTarget.value as Mode)}>
        {offered.map(item => <option key={item} value={item}>{modes[item]}</option>)}
      </select>
    </label>
    {!calendar && <label>{mode === "once" ? "Termin" : "Erster Termin"}
      <input type="datetime-local" value={first} onChange={event => setFirst(event.currentTarget.value)} />
    </label>}
    {mode === "interval" && <label>Abstand in Minuten
      <input type="number" min={5} max={129600} value={gap} onChange={event => setGap(event.currentTarget.value)} />
    </label>}
    {calendar && <label>Uhrzeit
      <input type="time" value={clock} onChange={event => setClock(event.currentTarget.value)} />
    </label>}
    {mode === "weekdays" && <div className="assistant-bar">
      {names.map(day => <label key={day} className="assistant-recovery">
        <input type="checkbox" checked={days.includes(day)} onChange={event => setDays(event.currentTarget.checked
          ? [...days, day] : days.filter(item => item !== day))} /> {weekdays[day]}
      </label>)}
    </div>}
    {mode === "month_day" && <label>Tag im Monat
      <input type="number" min={1} max={31} value={monthDay} onChange={event => setMonthDay(event.currentTarget.value)} />
      <small>Ein kürzerer Monat verwendet seinen letzten Tag.</small>
    </label>}
    {calendar && <label>Ende der Wiederholung
      <select value={limit} onChange={event => setLimit(event.currentTarget.value as "count" | "until")}>
        <option value="count">Nach einer Anzahl</option>
        <option value="until">An einem Tag</option>
      </select>
    </label>}
    {counted && <label>Ausführungen insgesamt
      <input type="number" min={2} max={research ? 64 : 366} value={runs} onChange={event => setRuns(event.currentTarget.value)} />
      <small>Bereits erfolgte Ausführungen zählen mit.</small>
    </label>}
    {calendar && limit === "until" && <label>Letzter Tag
      <input type="date" value={last} onChange={event => setLast(event.currentTarget.value)} />
    </label>}
    <label>Gültig bis
      <input type="datetime-local" value={expiry} onChange={event => setExpiry(event.currentTarget.value)} />
      <small>Das Ende muss nach dem letzten Termin liegen.</small>
    </label>
  </fieldset>, timing];
}

function describe(timing: AutomationTiming) {
  if (timing.kind === "once") return "Einmalig";
  if (timing.kind === "interval") return "Alle " + timing.seconds + " Sekunden, insgesamt höchstens " + timing.max_runs + " Ausführungen";
  const { rule, wall_minute, end, jitter_seconds } = timing.recurrence;
  const dates = rule.kind === "daily" ? "Täglich"
    : rule.kind === "month_day" ? "Monatlich am " + rule.day + ". Tag" : rule.days.map(day => weekdays[day]).join(", ");
  return dates + " um " + minuteLabel(wall_minute) + " Uhr"
    + (end.kind === "count" ? ", insgesamt " + end.runs + " Ausführungen" : ", letzter Tag " + end.date)
    + (jitter_seconds ? ", bis zu " + jitter_seconds + " Sekunden später" : "");
}

// Zone names come from the host. An unknown one still leaves the exact instant.
function zoned(value: string, timeZone: string) {
  try {
    return new Date(value).toLocaleString("de-DE", { dateStyle: "medium", timeStyle: "short", timeZone }) + " · " + timeZone + " · " + value;
  } catch {
    return value;
  }
}

export function AutomationRow({ row }: { row: AutomationEntry }) {
  const zone = timingZone(row.timing);
  return <article>
    <h3>{automationKinds[row.kind]} · <bdi>{row.id}</bdi></h3>
    <p>{automationStates[row.status]} · Revision {row.revision}</p>
    {row.status === "expired" && row.can_resume && <p>Die Frist ist vorbei. Zum Fortsetzen ist ein neues Ende nötig.</p>}
    <dl className="assistant-facts">
      <div><dt>Zeitplan</dt><dd>{describe(row.timing)}</dd></div>
      <div><dt>Zeitzone</dt><dd><bdi>{zone}</bdi></dd></div>
      <div><dt>Nächster Termin</dt><dd>{row.next_due ? zoned(row.next_due, zone) : "Kein Termin"}</dd></div>
      <div><dt>Gültig bis</dt><dd>{zoned(row.timing.expires_at, zone)}</dd></div>
      <div><dt>Ausführungen</dt><dd>{row.runs}</dd></div>
      {row.last_run_at && <div><dt>Zuletzt ausgeführt</dt><dd>{zoned(row.last_run_at, zone)}</dd></div>}
      {row.skipped !== undefined && <div><dt>Dabei zusammengefasst</dt><dd>{row.skipped} versäumte Termine</dd></div>}
      {row.source && <div><dt>Notiz</dt><dd><bdi>{row.source.note}</bdi> · Revision {row.source.revision}</dd></div>}
      {row.url && <div><dt>Seite</dt><dd><bdi>{row.url}</bdi></dd></div>}
      {row.term && <div><dt>Suchbegriff</dt><dd><bdi>{row.term}</bdi></dd></div>}
      {row.kind === "research" && <div><dt>Letzter Vergleich</dt><dd>{row.last_change === undefined ? "Kein vergleichbares Ergebnis"
        : row.last_change ? "Änderung erkannt" : "Unverändert"}</dd></div>}
      {row.notify_changes !== undefined && <div><dt>Hinweis bei Änderung</dt><dd>{row.notify_changes ? "Ja" : "Nein"}</dd></div>}
      {row.pending_domains && <div><dt>Wartet auf deine Entscheidung</dt><dd><bdi>{row.pending_domains.join(", ")}</bdi></dd></div>}
    </dl>
  </article>;
}

function NewAutomation({ view, research, ...controls }: Props & { view: Automation; research: boolean }) {
  const [id, setId] = useState("");
  const [url, setUrl] = useState("");
  const [term, setTerm] = useState("");
  const [notify, setNotify] = useState(true);
  const [fields, timing] = useTiming(research, 300, view.checked_at, controls.busy);
  const change: Change = research
    ? { kind: "create_research", id, url: pageUrl(url), term: term.trim(), timing, notify_changes: notify }
    : { kind: "create_reminder", id, timing };
  return <article>
    <h3>{research ? "Neue Seitenprüfung" : "Neue Erinnerung"}</h3>
    <p>Notiz <bdi>{view.note?.id}</bdi> · Revision {view.note?.revision}</p>
    {research && <p>Ruft genau diese Seite ohne weitere Nachfrage regelmäßig ab. Der Suchbegriff verlässt den Koordinator nicht.</p>}
    <label>Neue Kennung
      <input maxLength={80} spellCheck={false} autoComplete="off" disabled={controls.busy} value={id}
        onChange={event => setId(event.currentTarget.value)} />
      <small>Beginne mit einem Buchstaben oder einer Ziffer. Bindestriche und Unterstriche sind erlaubt.</small>
    </label>
    {research && <>
      <label>Öffentliche HTTPS-Adresse
        <input maxLength={2048} spellCheck={false} autoComplete="off" disabled={controls.busy} value={url}
          onChange={event => setUrl(event.currentTarget.value)} />
        <small>Ohne Abfrage und Fragment.</small>
      </label>
      <label>Suchbegriff
        <input maxLength={128} spellCheck={false} autoComplete="off" disabled={controls.busy} value={term}
          onChange={event => setTerm(event.currentTarget.value)} />
      </label>
      <label className="assistant-recovery"><input type="checkbox" checked={notify} disabled={controls.busy}
        onChange={event => setNotify(event.currentTarget.checked)} /> Bei einer Änderung hinweisen</label>
    </>}
    {fields}
    <Preview {...controls} label={research ? "Seitenprüfung prüfen" : "Erinnerung prüfen"} view={view} change={change} />
  </article>;
}

function EditAutomation({ view, item, ...controls }: Props & { view: Automation; item: AutomationItem }) {
  const research = item.kind === "research";
  const calendar = item.timing.kind === "calendar" ? item.timing.recurrence : undefined;
  const [retime, setRetime] = useState(false);
  const [note, setNote] = useState(false);
  const [url, setUrl] = useState(item.url ?? "");
  const [term, setTerm] = useState(item.term ?? "");
  const [notify, setNotify] = useState(item.notify_changes ?? false);
  const [fields, timing] = useTiming(research, calendar?.jitter_seconds ?? 300, view.checked_at, controls.busy);
  const change: Change = {
    kind: "edit_automation", handle: item.handle, timing: retime ? timing : null, note,
    url: research && url !== item.url ? pageUrl(url) : null,
    term: research && term !== item.term ? term.trim() : null,
    notify_changes: research && notify !== item.notify_changes ? notify : null,
  };
  return <details>
    <summary>Bearbeiten</summary>
    {research && <>
      <label>Öffentliche HTTPS-Adresse
        <input maxLength={2048} spellCheck={false} autoComplete="off" disabled={controls.busy} value={url}
          onChange={event => setUrl(event.currentTarget.value)} />
      </label>
      <label>Suchbegriff
        <input maxLength={128} spellCheck={false} autoComplete="off" disabled={controls.busy} value={term}
          onChange={event => setTerm(event.currentTarget.value)} />
      </label>
      <label className="assistant-recovery"><input type="checkbox" checked={notify} disabled={controls.busy}
        onChange={event => setNotify(event.currentTarget.checked)} /> Bei einer Änderung hinweisen</label>
    </>}
    {view.note && <label className="assistant-recovery"><input type="checkbox" checked={note} disabled={controls.busy}
      onChange={event => setNote(event.currentTarget.checked)} /> Notiz <bdi>{view.note.id}</bdi> Revision {view.note.revision} verwenden</label>}
    <label className="assistant-recovery"><input type="checkbox" checked={retime} disabled={controls.busy}
      onChange={event => setRetime(event.currentTarget.checked)} /> Zeitplan ersetzen</label>
    {retime && fields}
    <Preview {...controls} label="Änderung prüfen" view={view} change={change} />
  </details>;
}

const extraRun = "Der zusätzliche Lauf zählt zu den genehmigten Läufen. Der reguläre Termin bleibt.";

function Automated({ view, item, ...controls }: Props & { view: Automation; item: AutomationItem }) {
  const [expiry, setExpiry] = useState("");
  const handle = item.handle;
  // Other kinds keep the end of their own local approval.
  const extendable = item.kind === "reminder" || item.kind === "research";
  return <section>
    <AutomationRow row={item} />
    {item.busy && <p>Eine Ausführung oder Veröffentlichung steht aus. Änderungen sind gesperrt.
      {!!item.pending_domains?.length && " Über die Website kannst du trotzdem entscheiden."}</p>}
    {canRunNow(view, item) && <>
      <Preview {...controls} label="Jetzt ausführen prüfen" view={view} change={{ kind: "run_automation", handle }} />
      <p>{extraRun}</p>
    </>}
    {item.can_edit && <EditAutomation view={view} item={item} {...controls} />}
    {item.can_resume && item.status === "paused" && <Preview {...controls} label="Fortsetzung prüfen" view={view}
      change={{ kind: "resume_automation", handle, expires_at: null }} />}
    {item.can_resume && extendable && <>
      <label>Neues Ende in {localZone()}
        <input type="datetime-local" value={expiry} disabled={controls.busy} onChange={event => setExpiry(event.currentTarget.value)} />
      </label>
      <Preview {...controls} label="Fortsetzung mit neuem Ende prüfen" view={view}
        change={{ kind: "resume_automation", handle, expires_at: toInstant(expiry) }} />
    </>}
    {item.pending_domains?.map(host => <div key={host} className="assistant-bar">
      <Preview {...controls} label={host + " erlauben"} view={view} change={{ kind: "decide_website", handle, host, allow: true }} />
      <Preview {...controls} label={host + " verweigern"} view={view} change={{ kind: "decide_website", handle, host, allow: false }} />
    </div>)}
  </section>;
}

export function Automations({ view, ...controls }: Props & { view: Automation }) {
  const { reminders, research } = view.rights;
  return <>
    <h3>Automatisierungen</h3>
    <p>{reminders ? "Erinnerungen freigegeben" : "Erinnerungen nicht freigegeben"} · {" "}
      {research ? "Seitenprüfungen freigegeben" : "Seitenprüfungen nicht freigegeben"}</p>
    <p>Termine dürfen bis zum Ablauf der Freigabe am {time(view.expires_at)} reichen.</p>
    {view.note ? <>
      {reminders && <NewAutomation key={"reminder" + view.checked_at} research={false} view={view} {...controls} />}
      {research && <NewAutomation key={"research" + view.checked_at} research view={view} {...controls} />}
    </> : <p>Zum Anlegen öffne im Notizbuch eine eigene, ungeschützte Notiz und von dort die Zeitpläne.</p>}
    {!view.rows.length && <p>Keine eingetragenen Zeitpläne.</p>}
    {view.rows.map(item => <Automated key={item.handle} item={item} view={view} {...controls} />)}
    {view.more && <button disabled={controls.busy} onClick={() => controls.invoke({ op: "more", cursor: view.more! })}>
      Weitere Zeitpläne
    </button>}
  </>;
}

function AutomationSummary({ view, change }: { view: Automation & Pick<Current, "review">; change: Change }) {
  const item = "handle" in change ? view.rows.find(row => row.handle === change.handle) : undefined;
  const timing = "timing" in change && change.timing ? change.timing : item?.timing;
  const details = view.review?.details;
  if (!timing || !details) return null;
  const zone = timingZone(timing);
  const use = details.research;
  return <>
    {(change.kind === "create_reminder" || change.kind === "create_research") && <>
      <h3>{change.kind === "create_research" ? "Seitenprüfung" : "Erinnerung"} {change.id} aus {view.note?.id} · Revision {view.note?.revision}</h3>
      {change.kind === "create_research" && <p>Suchbegriff <bdi>{change.term}</bdi> ·
        {" "}{change.notify_changes ? "Hinweis bei Änderung" : "Kein Hinweis bei Änderung"}</p>}
      <p>{describe(change.timing)}</p>
      <p>Gültig bis {zoned(change.timing.expires_at, zone)}</p>
    </>}
    {item && <AutomationRow row={item} />}
    {change.kind === "edit_automation" && <>
      <h3>Neue Werte</h3>
      {change.timing && <><p>{describe(change.timing)}</p><p>Gültig bis {zoned(change.timing.expires_at, zone)}</p></>}
      {change.note && <p>Notiz <bdi>{view.note?.id}</bdi> · Revision {view.note?.revision}</p>}
      {change.url !== null && <p>Seite <bdi>{change.url}</bdi></p>}
      {change.term !== null && <p>Suchbegriff <bdi>{change.term}</bdi></p>}
      {change.notify_changes !== null && <p>{change.notify_changes ? "Bei einer Änderung hinweisen" : "Bei einer Änderung nicht hinweisen"}</p>}
    </>}
    {change.kind === "resume_automation" && <p>{change.expires_at === null ? "Unverändert fortsetzen. Versäumte Termine werden nicht nachgeholt."
      : "Fortsetzen mit neuem Ende " + zoned(change.expires_at, zone)}</p>}
    {change.kind === "decide_website" && <p>Website <bdi>{change.host}</bdi> für diese Recherche {change.allow ? "erlauben" : "verweigern"}</p>}
    {change.kind === "run_automation" && <p>Jetzt einmal zusätzlich ausführen. {extraRun}
      {view.review?.message === undefined && !use && " Läuft unter der gespeicherten Freigabe."}</p>}
    {details.next.length > 0 && <>
      <h3>Nächste Termine</h3>
      <ul>{details.next.map(next => <li key={next}>{zoned(next, zone)}</li>)}</ul>
    </>}
    {view.review?.message !== undefined && <pre className="assistant-note-body">{view.review.message}</pre>}
    {use && <>
      <h3>Netzwerknutzung</h3>
      <p>{use.method.toUpperCase()} <bdi>{use.url}</bdi></p>
      {use.interval_seconds !== undefined && <p>Alle {use.interval_seconds} Sekunden</p>}
      <p>Höchstens {use.daily_requests} Abrufe pro Tag. Alle Seitenprüfungen zusammen dürfen {use.daily_limit} pro Tag nutzen.</p>
      <p>Endet {zoned(use.ends_at, zone)}</p>
    </>}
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
  if (view.status === "automation") return <AutomationSummary view={view} change={change} />;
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
    {change.kind === "pause_schedule" && <p>Diesen Zeitplan pausieren. Die Fortsetzung benötigt hier das gesonderte Automatisierungsrecht.</p>}
    {change.kind === "cancel_schedule" && <p>Diesen Zeitplan endgültig abbrechen.</p>}
  </> : null;
}
