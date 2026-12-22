import { useState, type JSX } from "react";

import {
  noteId, noteText, scheduleKinds, scheduleStates,
  type Notebook, type NotebookCommand, type Notes, type Opened, type Schedule,
} from "@/lib/assistantNotebook";
import type { Run } from "./useAssistant";
import { CodeForm } from "./CodeForm";

type Invoke = (operation: NotebookCommand, code?: string) => void;

function when(value: string) {
  return new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" });
}

export function ScheduleRow({ row }: { row: Schedule }) {
  return <article>
    <h3>{scheduleKinds[row.kind]} · <bdi>{row.id}</bdi></h3>
    <p>{scheduleStates[row.status]} · Revision {row.revision}</p>
    <dl className="assistant-facts">
      <div><dt>Geplante Zeitzone</dt><dd><bdi>{row.time_zone}</bdi></dd></div>
      <div><dt>Nächster Termin</dt><dd>{row.next_due ? when(row.next_due) : "Kein Termin"}</dd></div>
      <div><dt>Gültig bis</dt><dd>{when(row.expires_at)}</dd></div>
      <div><dt>Ausführungen</dt><dd>{row.runs}</dd></div>
      {row.last_run_at && <div><dt>Zuletzt ausgeführt</dt><dd>{when(row.last_run_at)}</dd></div>}
      <div><dt>Letzter Vergleich</dt><dd>{row.last_change === null ? "Kein vergleichbares Ergebnis"
        : row.last_change ? "Änderung erkannt" : "Unverändert"}</dd></div>
    </dl>
  </article>;
}

function Editor({ page, invoke, busy, cancel, host }: {
  host: string;
  page: Notes | Opened; invoke: Invoke; busy: boolean; cancel: () => void;
}): JSX.Element {
  const existing = page.status === "note" ? page : undefined;
  const [id, setId] = useState(existing?.note.id ?? "");
  const [text, setText] = useState(existing?.text ?? "");
  const approved = page.review;
  const unchanged = !!existing && existing.text === text;
  const bytes = new TextEncoder().encode(text).length;
  const valid = noteId(id) && noteText(text);
  if (approved) {
    return <article>
      <h3>{approved.delete ? "Löschung prüfen" : "Änderung prüfen"}</h3>
      <p><bdi>{approved.id}</bdi> · {approved.expected === "0" ? "Neue Notiz" : "Revision " + approved.expected}</p>
      <pre className="assistant-note-body">{approved.delete ? existing?.text : text}</pre>
      <p>{approved.delete ? "Die Kennung bleibt nach dem Löschen gesperrt." : "Prüfe den vollständigen Inhalt."}
        {" "}Diese Vorschau läuft nach spätestens 90 Sekunden ab.</p>
      <div className="assistant-bar">
        {approved.delete
          ? <CodeForm key={approved.review} host={host} label="Löschen bestätigen" review={approved.review}
              disabled={busy} onCode={code => invoke({ op: "delete", review: approved.review }, code)} />
          : <button disabled={busy} onClick={() => invoke({ op: "save", review: approved.review, text })}>
              Speichern bestätigen
            </button>}
        <button disabled={busy} onClick={() => invoke({ op: "renew" })}>Zurück zum Entwurf</button>
      </div>
    </article>;
  }
  return <article>
    <h3>{existing ? "Notiz bearbeiten" : "Neue Notiz"}</h3>
    {!existing && <label>Kennung
      <input value={id} disabled={busy} autoComplete="off" maxLength={80}
        onChange={event => setId(event.currentTarget.value)} />
      <small>Beginne mit einem Buchstaben oder einer Ziffer. Erlaubt sind A–Z, a–z, 0–9, Bindestrich und Unterstrich.</small>
    </label>}
    <label>Inhalt
      <textarea rows={7} value={text} disabled={busy} autoComplete="off" spellCheck={false}
        onChange={event => setText(event.currentTarget.value)} />
      <small>{bytes} von 16.384 Bytes</small>
    </label>
    {text && !noteText(text) && <p role="alert">Kürze den Text und entferne leere oder ungültige Zeichen.</p>}
    <p>Der Entwurf wird beim Verlassen oder bei einem Zugriffswechsel verworfen.</p>
    <div className="assistant-bar">
      <button disabled={!valid || unchanged || busy} onClick={() => invoke(existing
        ? { op: "preview_save", note: existing.note.handle, text }
        : { op: "preview_create", id, text })}>Speichern prüfen</button>
      {existing && <button disabled={busy || !unchanged}
        onClick={() => invoke({ op: "preview_delete", note: existing.note.handle })}>Löschen prüfen</button>}
      <button disabled={busy} onClick={cancel}>Entwurf verwerfen</button>
    </div>
  </article>;
}

function Result({ view }: { view: Notebook }) {
  switch (view.status) {
    case "saved": return <p role="status"><bdi>{view.id}</bdi>
      {view.deleted ? " gelöscht" : " gespeichert"} · Revision {view.revision}
      {view.replay && " · Bereits ausgeführt"}
      {view.revision !== view.current && " · Aktuelle Revision " + view.current}
      . Rufe die Notizen erneut ab.</p>;
    case "uncertain": return <p role="alert">Bestätigung ausstehend. Prüfe den aktuellen Stand vor jeder weiteren Änderung.</p>;
    case "conflict": return <p role="alert">Die Notiz <bdi>{view.id}</bdi> hat sich geändert.
      {view.current && " Aktuelle Revision " + view.current + "."} Rufe die Notizen erneut ab.</p>;
    case "protected": return <p role="alert"><bdi>{view.id}</bdi> ist geschützt. Änderungen sind nur lokal möglich.</p>;
    case "changed": return <p role="status">Die Ansicht ist nicht mehr aktuell. Rufe die Notizen oder Zeitpläne erneut ab.</p>;
    case "unavailable": return <p role="status">Das Notizbuch ist auf diesem Gerät nicht verfügbar.</p>;
    default: return null;
  }
}

export function NotebookPanel({ view, busy, pending, run, host, remind, dismiss }: {
  dismiss: () => void;
  host: string; remind: (handle: string) => void;
  view?: Notebook; busy: boolean; pending: boolean; run: Run;
}): JSX.Element {
  const [query, setQuery] = useState("");
  const [archived, setArchived] = useState(false);
  const [edit, setEdit] = useState(false);
  const invoke: Invoke = (operation, code) => { void run({ action: "notebook", operation }, code); };
  const page = view && (view.status === "notes" || view.status === "note") ? view : undefined;
  const editable = page?.writable && !pending && (page.status === "notes" || !page.note.protected);
  const editing = edit && editable;
  const blocked = busy || !!editing;
  return <section className="assistant-details">
    <h2>Notizbuch</h2>
    <p>Für dieses Gerät ist eine eigene Freigabe am Eigentümergerät erforderlich.</p>
    <form onSubmit={event => {
      event.preventDefault();
      if (blocked || new TextEncoder().encode(query).length > 256) return;
      setEdit(false);
      invoke({ op: "list", query, archived });
    }}>
      <label>Notizen durchsuchen
        <input type="search" autoComplete="off" disabled={blocked} value={query} maxLength={256}
          onChange={event => setQuery(event.currentTarget.value)} />
      </label>
      <label className="assistant-recovery">
        <input type="checkbox" checked={archived} disabled={blocked}
          onChange={event => setArchived(event.currentTarget.checked)} />
        Archiv einschließen
      </label>
      <div className="assistant-bar">
        <button type="submit" disabled={blocked || new TextEncoder().encode(query).length > 256}>Notizen abrufen</button>
        <button type="button" disabled={blocked}
          onClick={() => { setEdit(false); invoke({ op: "scheduled" }); }}>Zeitpläne abrufen</button>
      </div>
    </form>
    {view && <Result view={view} />}
    {view?.status === "suggestion" && <article>
      <h3>Gesprächsbeitrag als neue Notiz</h3>
      <p>Übernimm nur den geprüften Text. Eine vorhandene Notiz wird nicht überschrieben.</p>
      <bdi>{view.id}</bdi>
      <pre className="assistant-note-body">{view.text}</pre>
      <p>Diese Vorschau läuft nach spätestens 90 Sekunden ab.</p>
      <div className="assistant-bar">
        <button className="primary" disabled={busy || pending} onClick={() => invoke({
          op: "confirm_suggestion", review: view.review.review,
        })}>Als neue Notiz speichern</button>
        <button disabled={busy} onClick={dismiss}>Vorschlag verwerfen</button>
      </div>
    </article>}
    {page && <>
      {!page.writable && <p>Für dieses Gerät ist nur Lesen freigegeben.</p>}
      {pending && <p>Prüfe zuerst die offene Nachricht.</p>}
      {page.status === "note" && <>
        <h3><bdi>{page.note.title || page.note.id}</bdi></h3>
        <p><bdi>{page.note.id}</bdi> · Revision {page.note.revision} · {when(page.note.updated_at)}</p>
        {page.note.protected && <p>Geschützte Notiz · nur lokal bearbeitbar</p>}
        {!editing && <pre className="assistant-note-body">{page.text}</pre>}
        {!editing && !page.review && !page.note.protected && page.note.author === "owner"
          && !page.note.id.startsWith("setup-") && new TextEncoder().encode(page.text).length <= 4096
          && <button disabled={busy || pending} onClick={() => remind(page.note.handle)}>Als Erinnerung planen</button>}
      </>}
      {editing ? <Editor host={host} page={page} busy={busy} invoke={invoke} cancel={() => setEdit(false)} />
        : editable && <button disabled={busy} onClick={() => setEdit(true)}>
          {page.status === "note" ? "Bearbeiten" : "Neue Notiz"}
        </button>}
      {page.status === "notes" && !editing && (page.rows.length ? <ul className="assistant-list">
        {page.rows.map(row => <li key={row.handle}>
          <button disabled={busy} onClick={() => invoke({ op: "get", note: row.handle })}>
            <strong><bdi>{row.title || row.id}</bdi></strong>
            <span>{row.author === "owner" ? "Eigene Notiz" : "UIA"}</span>
            <small><bdi>{row.id}</bdi> · Revision {row.revision} · {when(row.updated_at)}
              {row.pinned && " · Angeheftet"}{row.archived && " · Archiviert"}{row.protected && " · Geschützt"}</small>
            <small>{row.excerpt}</small>
          </button>
        </li>)}
      </ul> : <p>Keine passenden Notizen.</p>)}
    </>}
    {view?.status === "scheduled" && <>
      <h3>Zeitpläne</h3>
      <p>Alle Termine erscheinen in der lokalen Zeitzone dieses Browsers.</p>
      {view.rows.length ? view.rows.map(row => <ScheduleRow key={row.id} row={row} />)
        : <p>Keine Zeitpläne freigegeben.</p>}
    </>}
    {view && "more" in view && view.more && <button disabled={blocked}
      onClick={() => { setEdit(false); invoke({ op: "more", cursor: view.more! }); }}>Nächste Seite</button>}
  </section>;
}
