import { useState, type JSX } from "react";

import {
  factName, linkedKinds, linkedStates, linking, linkKinds, linkMarks, noteContent, noteId, noteText, scheduleKinds,
  scheduleStates, taskLine, type ChecklistItem, type LinkedSchedule, type LinkKind, type Note, type Notebook,
  type NotebookCommand, type NoteContent, type NoteEdit, type NoteLink, type Notes, type Opened, type Schedule,
  type Targets, type TargetSource,
} from "@/lib/assistantNotebook";
import type { Run } from "./useAssistant";
import { CodeForm } from "./CodeForm";
import { ResearchHistory } from "./ResearchHistory";

type Invoke = (operation: NotebookCommand, code?: string) => void;

function when(value: string) {
  return new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" });
}

export function ScheduleRow({ row, onRuns, busy }: {
  row: Schedule; onRuns?: () => void; busy?: boolean;
}) {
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
    {onRuns && row.runs > 0 && <button disabled={busy} onClick={onRuns}>Verlauf anzeigen</button>}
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

function LinkedList({ rows }: { rows: LinkedSchedule[] }) {
  return <ul className="assistant-list">
    {rows.map(row => <li key={row.id}>
      <strong>{linkedKinds[row.kind]} · <bdi>{row.id}</bdi></strong>
      <small>{linkedStates[row.status]} · {row.next_due ? when(row.next_due) : "Kein Termin"}
        {row.busy && " · Ausführung läuft"}</small>
    </li>)}
  </ul>;
}

function linkText(link: NoteLink) {
  if (link.state === "withdrawn") return "Quelle entfernt";
  if (link.state === "needs_review") {
    return link.revision !== null && link.current_revision !== null
      ? "Quelle geändert, verknüpft mit Revision " + link.revision + ", jetzt " + link.current_revision
      : "Quelle geändert";
  }
  return link.current_revision === null ? "Derzeit nicht sichtbar oder nicht geprüft" : "Aktuell";
}

function linkMark(row: Note) {
  const state = (row as Note & { link_state?: unknown }).link_state;
  return typeof state === "string" && Object.hasOwn(linkMarks, state) ? linkMarks[state as keyof typeof linkMarks] : "";
}

type Editing = { page: Opened; invoke: Invoke; busy: boolean; editable: boolean };

function Unlink({ page, invoke, busy, editable, link, label = "Verknüpfung entfernen prüfen" }: Editing & {
  link: string | null; label?: string;
}) {
  if (!editable || link === null) return null;
  return <button disabled={busy} onClick={() => invoke({
    op: "preview_full", note: page.note.handle, edit: { kind: "unlink", link },
  })}>{label}</button>;
}

function NoteLinks(props: Editing) {
  const links = props.page.links;
  return <>
    <h4>Verknüpfungen</h4>
    {!links ? <p>Verknüpfungen nicht lesbar</p> : links.length ? <ul className="assistant-list">
      {links.map((link, index) => <li key={index}>
        <strong>{linkKinds[link.kind]}</strong><small>{linkText(link)}</small>
        <Unlink {...props} link={link.unlink} />
      </li>)}
    </ul> : <p>Keine Verknüpfungen mit Fakten, Jobs, Zielen, Aufgaben oder Belegen.</p>}
    <p>Verknüpfen kannst du nur, was dieses Gerät bereits sieht.</p>
  </>;
}

function Related(props: Editing) {
  const { page, invoke, busy } = props;
  const related = page.related;
  if (!related) {
    return <button disabled={busy} onClick={() => invoke({ op: "related", note: page.note.handle })}>Verweise anzeigen</button>;
  }
  if (!related.supported) return <p role="status">Dieser Server bietet Verweise zwischen Notizen nicht an.</p>;
  return <>
    <h4>Verweise</h4>
    {!related.rows.length && !related.removed && <p>Keine Verweise.</p>}
    {!!related.rows.length && <ul className="assistant-list">
      {related.rows.map(row => {
        const text = <>
          <strong>{row.incoming ? "Verweist hierher" : "Verweist auf"} · {row.kind === "note" ? "Notiz" : "Forschungsthema"}{" "}
            <bdi>{row.id}</bdi></strong>
          {row.state === "needs_review" && <small>Quelle geändert</small>}
        </>;
        return <li key={row.kind + row.id + row.incoming}>
          {row.kind === "note"
            ? <button disabled={busy} onClick={() => invoke({ op: "list", query: row.id, archived: true })}>{text}</button>
            : text}
          <Unlink {...props} link={row.unlink} />
        </li>;
      })}
    </ul>}
    {related.removed > 0 && <p>Verknüpfungen zu gelöschten Notizen: {related.removed}</p>}
    <Unlink {...props} link={related.unlink_removed} label="Verknüpfung zur gelöschten Notiz entfernen prüfen" />
    {related.more && <p>Es gibt weitere Verweise.</p>}
  </>;
}

const closed = "Dieser Bereich ist für dieses Gerät nicht freigegeben.";
const targetSources: [TargetSource, string][] = [
  ["plan", "Ziel und Aufgaben"], ["schedules", "Ergebnisse von Zeitplänen"],
];

function targetText(source: Targets, row: Targets["rows"][number]) {
  const label = source.from === "runs" && Number.isFinite(Date.parse(row.label)) ? when(row.label) : row.label;
  return [label, row.detail].filter(Boolean).join(" · ");
}

/** The words the person chose for a handle, taken only from the open page. */
function named(page: Opened, handle: string) {
  if (handle === page.note.handle) return "Notiz " + page.note.id;
  for (const source of [page.targets, page.topics]) {
    const row = source?.rows.find(item => item.handle === handle);
    if (source && row) return targetText(source, row);
  }
  const link = page.links?.find(item => item.unlink === handle);
  if (link) return linkKinds[link.kind] + " · " + linkText(link);
  const relation = page.related?.rows.find(item => item.unlink === handle);
  if (relation) return "Notiz " + relation.id;
  return page.related?.unlink_removed === handle ? "Gelöschte Notiz" : "Auswahl nicht mehr sichtbar";
}

function MoreTargets({ source, invoke, busy }: { source: Targets; invoke: Invoke; busy: boolean }) {
  return source.more === null ? null
    : <button disabled={busy} onClick={() => invoke({ op: "more", cursor: source.more! })}>Nächste Seite</button>;
}

function Linking({ page, invoke, busy }: Omit<Editing, "editable">) {
  const [query, setQuery] = useState("");
  const [choice, setChoice] = useState<string>();
  const [source, setSource] = useState(false);
  const note = page.note.handle;
  const preview = (edit: NoteEdit) => invoke({ op: "preview_full", note, edit });
  const read = (from: TargetSource, more: { query?: string; schedule?: string } = {}) =>
    invoke({ op: "targets", note, from, ...more });
  const { topics } = page;
  const topic = topics?.rows.find(row => row.handle === choice);
  const bound = topic ? { topic: topic.handle } : {};
  const targets = page.targets?.from === "spaces" ? undefined : page.targets;
  // A goal or a task is no source of a text, and a topic has none.
  const citable = !topic && !!targets && ["notes", "facts", "runs"].includes(targets.from);
  const long = new TextEncoder().encode(query).length > 256;
  return <>
    <h4>Verknüpfen</h4>
    <div className="assistant-bar">
      <button disabled={busy} onClick={() => read("topics")}>Forschungsthemen abrufen</button>
      {targetSources.map(([from, label]) => <button key={from} disabled={busy} onClick={() => read(from)}>{label}</button>)}
    </div>
    <label>Notizen oder Fakten suchen
      <input type="search" autoComplete="off" disabled={busy} value={query} maxLength={256}
        onChange={event => setQuery(event.currentTarget.value)} />
    </label>
    <div className="assistant-bar">
      <button disabled={busy || long} onClick={() => read("notes", { query })}>Notizen</button>
      <button disabled={busy || long} onClick={() => read("facts", { query })}>Fakten</button>
    </div>
    {topics && <>
      <h5>Forschungsthemen</h5>
      {!topics.supported ? <p role="status">{closed}</p> : !topics.rows.length ? <p>Keine offenen Forschungsthemen.</p>
        : <ul className="assistant-list">{topics.rows.map(row => <li key={row.handle}>
          <button disabled={busy} aria-pressed={row === topic}
            onClick={() => setChoice(row === topic ? undefined : row.handle)}>
            <strong><bdi>{row.label}</bdi></strong><small><bdi>{row.id}</bdi> · Revision {row.revision} · {row.detail}</small>
          </button>
        </li>)}</ul>}
      <MoreTargets source={topics} invoke={invoke} busy={busy} />
    </>}
    {topic && <>
      <p role="status">Die Auswahl gilt für das Forschungsthema <bdi>{topic.label}</bdi>.
        Seine vorhandenen Verknüpfungen kann diese Ansicht nicht auflisten.</p>
      <div className="assistant-bar">
        <button disabled={busy} onClick={() => preview({ kind: "link", target: note, ...bound })}>
          Diese Notiz mit dem Thema verknüpfen prüfen</button>
        <button disabled={busy} onClick={() => preview({ kind: "unlink", link: note, ...bound })}>
          Diese Notiz vom Thema lösen prüfen</button>
        <button disabled={busy} onClick={() => setChoice(undefined)}>Wieder diese Notiz verknüpfen</button>
      </div>
    </>}
    {targets && <>
      <h5>{topic ? "Ziele für das Thema" : "Ziele für diese Notiz"}</h5>
      {citable && <label className="assistant-recovery">
        <input type="checkbox" checked={source} disabled={busy} onChange={event => setSource(event.currentTarget.checked)} />
        Als Quelle verwenden. Termine dieser Notiz enden, sobald die Quelle vergessen wird.
      </label>}
      {!targets.supported ? <p role="status">{closed}</p> : !targets.rows.length ? <p>Keine passenden Einträge.</p>
        : <ul className="assistant-list">{targets.rows.map(row => <li key={row.handle}>
          <bdi>{targetText(targets, row)}</bdi>
          <div className="assistant-bar">
            {targets.from === "schedules"
              ? <button disabled={busy} onClick={() => read("runs", { schedule: row.handle })}>Ergebnisse anzeigen</button>
              : <>
                <button disabled={busy} onClick={() => preview({
                  kind: "link", target: row.handle, ...bound, ...(citable && source ? { source } : {}),
                })}>Verknüpfen prüfen</button>
                {topic && <button disabled={busy} onClick={() => preview({ kind: "unlink", link: row.handle, ...bound })}>
                  Verknüpfung entfernen prüfen</button>}
              </>}
          </div>
        </li>)}</ul>}
      <MoreTargets source={targets} invoke={invoke} busy={busy} />
    </>}
  </>;
}

function Derive({ page, invoke, busy }: Omit<Editing, "editable">) {
  const draft = page.note.title ?? page.text.trim();
  const [space, setSpace] = useState("");
  const [fact, setFact] = useState("");
  const [objective, setObjective] = useState(taskLine(draft) ? draft : "");
  const note = page.note.handle;
  const spaces = page.targets?.from === "spaces" ? page.targets : undefined;
  const chosen = spaces?.rows.find(row => row.handle === space) ?? spaces?.rows[0];
  return <>
    <h4>Als Fakt speichern</h4>
    <p>Benötigt die Speicherfreigabe dieses Geräts mit Schreibrecht für den Bereich und einen Code vom eingerichteten Gerät.</p>
    {!spaces ? <button disabled={busy} onClick={() => invoke({ op: "targets", note, from: "spaces" })}>Bereiche abrufen</button>
      : !spaces.supported ? <p role="status">{closed}</p>
      : !chosen ? <p>Dieses Gerät kann derzeit in keinem Bereich Fakten speichern.</p>
      : <>
        <label>Bereich
          <select disabled={busy} value={chosen.handle} onChange={event => setSpace(event.currentTarget.value)}>
            {spaces.rows.map(row => <option key={row.handle} value={row.handle}>{row.label}</option>)}
          </select>
        </label>
        <label>Name des Fakts
          <input value={fact} disabled={busy} autoComplete="off" spellCheck={false} maxLength={60}
            onChange={event => setFact(event.currentTarget.value)} />
          <small>Erlaubt sind a–z, 0–9 und Bindestrich.</small>
        </label>
        <button disabled={busy || !factName(fact)} onClick={() => invoke({
          op: "preview_full", note, edit: { kind: "remember", space: chosen.handle, fact },
        })}>Als Fakt speichern prüfen</button>
      </>}
    <h4>Als Aufgabe anlegen</h4>
    <p>Benötigt die Planungsfreigabe dieses Geräts mit Bearbeitung. Die Aufgabe ist ein Entwurf und startet nichts.</p>
    <label>Aufgabe
      <input value={objective} disabled={busy} autoComplete="off" maxLength={512}
        onChange={event => setObjective(event.currentTarget.value)} />
      <small>Eine Zeile, höchstens 512 Bytes.</small>
    </label>
    <button disabled={busy || !taskLine(objective)} onClick={() => invoke({
      op: "preview_full", note, edit: { kind: "task", objective },
    })}>Als Aufgabe anlegen prüfen</button>
  </>;
}

function Checklist({ items }: { items: ChecklistItem[] }) {
  return <ul className="assistant-list">
    {items.map((item, index) => <li key={index}>
      <span aria-hidden="true">{item.done ? "☑" : "☐"}</span>{" "}
      <bdi>{item.text}</bdi>{item.done && <small> · Erledigt</small>}
    </li>)}
  </ul>;
}

function Content({ content }: { content: NoteContent }) {
  return <>
    {content.title && <p><strong><bdi>{content.title}</bdi></strong></p>}
    {!!content.tags?.length && <p>Tags: <bdi>{content.tags.join(", ")}</bdi></p>}
    {!!content.checklist?.length && <Checklist items={content.checklist} />}
    <pre className="assistant-note-body">{content.text}</pre>
  </>;
}

const keepNotice = "Behaltene Termine verwenden den geprüften Text bis zu ihrem Ende, auch wenn die Notiz gelöscht wird.";

function editTitle(edit: NoteEdit, items: ChecklistItem[]) {
  switch (edit.kind) {
    case "save": return "Notiz speichern";
    case "check": return (edit.done ? "Abhaken: " : "Wieder öffnen: ") + (items[edit.index]?.text ?? "");
    case "archive": return edit.archived ? "Notiz archivieren" : "Notiz aus dem Archiv holen";
    case "pin": return edit.pinned ? "Notiz anheften" : "Notiz lösen";
    case "delete": return "Notiz löschen";
    case "link": return edit.topic === undefined ? "Notiz verknüpfen" : "Forschungsthema verknüpfen";
    case "unlink": return "Verknüpfung entfernen";
    case "remember": return "Notiz als Fakt speichern";
    case "task": return "Notiz als Aufgabe anlegen";
  }
}

/** Everything the person confirms, in the words of the open page. */
function LinkSummary({ page, edit }: { page: Opened; edit: Extract<NoteEdit, { kind: LinkKind }> }) {
  switch (edit.kind) {
    case "link": return <>
      <p>Ziel: <bdi>{named(page, edit.target)}</bdi></p>
      {edit.source && <p>Als Quelle verwendet. Termine dieser Notiz enden, sobald die Quelle vergessen wird.</p>}
    </>;
    case "unlink": return <p>Entfernt wird: <bdi>{named(page, edit.link)}</bdi></p>;
    case "remember": return <>
      <p>Neuer Fakt <bdi>{named(page, edit.space)}/{edit.fact}</bdi></p>
      <pre className="assistant-note-body">{page.text}</pre>
    </>;
    case "task": return <>
      <p>Aufgabe: <bdi>{edit.objective ?? page.note.title ?? page.text}</bdi></p>
      <p>Die Aufgabe ist ein Entwurf und startet nichts.</p>
    </>;
  }
}

function FullReview({ page, invoke, busy, host }: {
  page: Notes | Opened; invoke: Invoke; busy: boolean; host: string;
}): JSX.Element | null {
  const review = page.review;
  const change = review?.edit;
  if (!review || !change) return null;
  const items = page.status === "note" ? page.checklist ?? [] : [];
  const unconfirmed = page.status === "note" && page.unconfirmed === true;
  const topic = (change.kind === "link" || change.kind === "unlink") && change.topic !== undefined;
  return <article>
    <h3>{editTitle(change, items)} · Prüfung</h3>
    <p>{topic && "Forschungsthema "}<bdi>{review.id}</bdi> · {review.expected === "0" ? "Neue Notiz" : "Revision " + review.expected}</p>
    {change.kind === "save" && <Content content={change.content} />}
    {change.kind === "delete" && page.status === "note" && <>
      <pre className="assistant-note-body">{page.text}</pre>
      <p>Die Kennung bleibt nach dem Löschen gesperrt.</p>
    </>}
    {linking(change) && page.status === "note" && <LinkSummary page={page} edit={change} />}
    {!!review.schedules?.length && <>
      <p>{review.choice === "cancel" ? "Diese Termine werden mit der Änderung beendet."
        : "Diese Termine bleiben bestehen. " + keepNotice}</p>
      <LinkedList rows={review.schedules} />
    </>}
    <p>Diese Vorschau läuft nach spätestens 90 Sekunden ab.</p>
    {unconfirmed && <p role="alert">Nicht bestätigt. Sende nur genau diese Änderung erneut.</p>}
    <div className="assistant-bar">
      {review.delete
        ? <CodeForm key={review.review} host={host} label="Löschen bestätigen" review={review.review}
            disabled={busy} onCode={code => invoke({ op: "delete", review: review.review }, code)} />
        : change.kind === "remember"
        ? <CodeForm key={review.review} host={host} label="Als Fakt speichern" review={review.review}
            disabled={busy} onCode={code => invoke({ op: "remember", review: review.review }, code)} />
        : <button disabled={busy} onClick={() => invoke({ op: "apply_full", review: review.review, edit: change })}>
            {unconfirmed ? "Genau diese Änderung erneut senden" : "Änderung bestätigen"}
          </button>}
      {!unconfirmed && <button disabled={busy} onClick={() => invoke({ op: "renew" })}>Zurück</button>}
    </div>
  </article>;
}

function FullChoice({ page, invoke, busy, dismiss }: {
  page: Opened; invoke: Invoke; busy: boolean; dismiss: () => void;
}): JSX.Element | null {
  const choice = page.choice;
  if (!choice) return null;
  const decide = (schedules: "cancel" | "detach") => invoke({
    op: "preview_full", note: page.note.handle, edit: choice.edit, schedules,
  });
  return <article>
    <h3>{editTitle(choice.edit, page.checklist ?? [])} · Termine</h3>
    <p role="status">An dieser Notiz hängen laufende Termine. Bisher wurde nichts geändert.</p>
    <LinkedList rows={choice.schedules} />
    <p>{keepNotice}</p>
    <div className="assistant-bar">
      <button disabled={busy} onClick={() => decide("cancel")}>Termine beenden</button>
      <button disabled={busy} onClick={() => decide("detach")}>Termine behalten</button>
      <button disabled={busy} onClick={dismiss}>Änderung verwerfen</button>
    </div>
  </article>;
}

function FullEditor({ page, invoke, busy, cancel }: {
  page: Notes | Opened; invoke: Invoke; busy: boolean; cancel: () => void;
}): JSX.Element {
  const existing = page.status === "note" ? page : undefined;
  const [id, setId] = useState(existing?.note.id ?? "");
  const [title, setTitle] = useState(existing?.note.title ?? "");
  // One line per tag keeps tags with commas intact.
  const [tags, setTags] = useState((existing?.note.tags ?? []).join("\n"));
  const [items, setItems] = useState<ChecklistItem[]>(existing?.checklist ?? []);
  const [text, setText] = useState(existing?.text ?? "");
  const list = tags.split("\n").filter(tag => tag.trim());
  const content: NoteContent = {
    text, tags: list, checklist: items, ...(title.trim() ? { title } : {}),
  };
  const valid = noteId(id) && noteContent(content);
  const unchanged = !!existing && text === existing.text && title === (existing.note.title ?? "")
    && JSON.stringify(list) === JSON.stringify(existing.note.tags ?? [])
    && JSON.stringify(items.map(item => [item.text, item.done]))
      === JSON.stringify((existing.checklist ?? []).map(item => [item.text, item.done]));
  const change = (index: number, item: ChecklistItem) =>
    setItems(items.map((row, position) => position === index ? item : row));
  return <article>
    <h3>{existing ? "Notiz bearbeiten" : "Neue Notiz"}</h3>
    {!existing && <label>Kennung
      <input value={id} disabled={busy} autoComplete="off" maxLength={80}
        onChange={event => setId(event.currentTarget.value)} />
      <small>Beginne mit einem Buchstaben oder einer Ziffer. Erlaubt sind A–Z, a–z, 0–9, Bindestrich und Unterstrich.</small>
    </label>}
    <label>Titel
      <input value={title} disabled={busy} autoComplete="off" maxLength={256}
        onChange={event => setTitle(event.currentTarget.value)} />
    </label>
    <label>Tags
      <textarea rows={2} value={tags} disabled={busy} autoComplete="off" spellCheck={false}
        onChange={event => setTags(event.currentTarget.value)} />
      <small>Ein Tag je Zeile, höchstens 16 verschiedene.</small>
    </label>
    <fieldset disabled={busy}>
      <legend>Checkliste</legend>
      {items.map((item, index) => <div className="assistant-bar" key={index}>
        <input type="checkbox" checked={item.done} aria-label={"Eintrag " + (index + 1) + " erledigt"}
          onChange={event => change(index, { ...item, done: event.currentTarget.checked })} />
        <input value={item.text} autoComplete="off" maxLength={256} aria-label={"Eintrag " + (index + 1)}
          onChange={event => change(index, { ...item, text: event.currentTarget.value })} />
        <button type="button" aria-label={"Eintrag " + (index + 1) + " entfernen"}
          onClick={() => setItems(items.filter((_, position) => position !== index))}>Entfernen</button>
      </div>)}
      <button type="button" disabled={items.length >= 64}
        onClick={() => setItems([...items, { text: "", done: false }])}>Eintrag hinzufügen</button>
    </fieldset>
    <label>Inhalt
      <textarea rows={7} value={text} disabled={busy} autoComplete="off" spellCheck={false}
        onChange={event => setText(event.currentTarget.value)} />
      <small>{new TextEncoder().encode(text).length} von 16.384 Bytes</small>
    </label>
    {text && !noteContent(content)
      && <p role="alert">Prüfe Titel, Tags, Checkliste und Inhalt auf leere, doppelte, zu lange oder ungültige Eingaben.</p>}
    <p>Der Entwurf wird beim Verlassen oder bei einem Zugriffswechsel verworfen.</p>
    <div className="assistant-bar">
      <button disabled={!valid || unchanged || busy} onClick={() => invoke(existing
        ? { op: "preview_full", note: existing.note.handle, edit: { kind: "save", content } }
        : { op: "preview_full_create", id, content })}>Speichern prüfen</button>
      <button disabled={busy} onClick={cancel}>Entwurf verwerfen</button>
    </div>
  </article>;
}

function FullNote({ page, invoke, busy, editable }: {
  page: Opened; invoke: Invoke; busy: boolean; editable: boolean;
}): JSX.Element {
  const { note } = page;
  const items = page.checklist ?? [];
  const preview = (edit: NoteEdit) => invoke({ op: "preview_full", note: note.handle, edit });
  return <>
    {(note.pinned || note.archived) && <p>
      {[note.pinned && "Angeheftet", note.archived && "Archiviert"].filter(Boolean).join(" · ")}
    </p>}
    {!!note.tags?.length && <p>Tags: <bdi>{note.tags.join(", ")}</bdi></p>}
    {editable ? items.map((item, index) => <label className="assistant-recovery" key={index}>
      <input type="checkbox" checked={item.done} disabled={busy}
        onChange={() => preview({ kind: "check", index, done: !item.done })} />
      <bdi>{item.text}</bdi>
    </label>) : !!items.length && <Checklist items={items} />}
    <pre className="assistant-note-body">{page.text}</pre>
    {!!page.schedules?.length && <>
      <h4>Verknüpfte Termine</h4>
      <LinkedList rows={page.schedules} />
    </>}
    {page.not_offered && <p role="status">Dieser Server bietet diese Funktion noch nicht an.</p>}
    <NoteLinks page={page} busy={busy} invoke={invoke} editable={editable} />
    <Related page={page} busy={busy} invoke={invoke} editable={editable} />
    {editable && <Linking page={page} busy={busy} invoke={invoke} />}
    {editable && !note.archived && !note.id.startsWith("setup-") && <Derive page={page} busy={busy} invoke={invoke} />}
    {editable && <div className="assistant-bar">
      <button disabled={busy} onClick={() => preview({ kind: "pin", pinned: !note.pinned })}>
        {note.pinned ? "Lösen" : "Anheften"}</button>
      <button disabled={busy} onClick={() => preview({ kind: "archive", archived: !note.archived })}>
        {note.archived ? "Aus dem Archiv holen" : "Archivieren"}</button>
      <button disabled={busy} onClick={() => invoke({ op: "preview_delete", note: note.handle })}>Löschen prüfen</button>
    </div>}
  </>;
}

const made = {
  link: ": Verknüpfung hinzugefügt", unlink: ": Verknüpfung entfernt", remember: " als Fakt gespeichert",
  task: " als Aufgabenentwurf angelegt",
};

function Result({ view }: { view: Notebook }) {
  switch (view.status) {
    case "saved": return <p role="status">{view.topic && "Forschungsthema "}<bdi>{view.id}</bdi>
      {view.made ? made[view.made] : view.deleted ? " gelöscht" : " gespeichert"} · Revision {view.revision}
      {view.replay && " · Bereits ausgeführt"}
      {view.revision !== view.current && " · Aktuelle Revision " + view.current}
      . Rufe die Notizen erneut ab.</p>;
    case "uncertain": return <p role="alert">Bestätigung ausstehend. Prüfe den aktuellen Stand vor jeder weiteren Änderung.</p>;
    case "conflict": return <p role="alert">{view.topic ? "Das Forschungsthema " : "Die Notiz "}<bdi>{view.id}</bdi> hat sich geändert.
      {view.current && " Aktuelle Revision " + view.current + "."} Rufe die Notizen erneut ab.</p>;
    case "protected": return view.linking
      ? <p role="alert">Nicht möglich. Entweder steht das Ziel diesem Gerät nicht zur Verfügung oder eine nötige Freigabe fehlt.
        Rufe die Notizen erneut ab.</p>
      : <p role="alert"><bdi>{view.id}</bdi> ist geschützt. Änderungen sind nur lokal möglich.</p>;
    case "changed": return <p role="status">Die Ansicht ist nicht mehr aktuell. Rufe die Notizen oder Zeitpläne erneut ab.</p>;
    case "run_saved": return <p role="status">Ergebnis zum Zeitplan <bdi>{view.schedule}</bdi>
      {view.replay ? " war bereits gespeichert" : " gespeichert"} · Notiz <bdi>{view.note}</bdi> · Revision {view.revision}
      . Rufe die Notizen erneut ab.</p>;
    case "run_refused": return <p role="alert">Zum Zeitplan <bdi>{view.schedule}</bdi> wurde nichts gespeichert.
      Der Lauf oder seine Freigabe hat sich geändert. Rufe den Verlauf erneut ab.</p>;
    case "unavailable": return <p role="status">Notizbuch oder Verlauf ist auf diesem Gerät nicht verfügbar.</p>;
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
  const [dropped, setDropped] = useState<Opened["choice"]>();
  const invoke: Invoke = (operation, code) => { void run({ action: "notebook", operation }, code); };
  const page = view && (view.status === "notes" || view.status === "note") ? view : undefined;
  const editable = page?.writable && !pending && (page.status === "notes" || !page.note.protected);
  const editing = edit && editable;
  const blocked = busy || !!editing;
  const full = page?.full === true;
  const opened = page?.status === "note" ? page : undefined;
  // A complete note stays below its open review or choice, so a draft survives.
  const deciding = full && !!page?.review;
  const choosing = full && !page?.review && !!opened?.choice && opened.choice !== dropped;
  // Reminders still require a plain note without schedules.
  const plain = !opened?.full || (!opened.note.archived && !opened.note.title && !opened.note.tags?.length
    && !opened.checklist?.length && !opened.schedules?.length);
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
        {!editing && !full && <pre className="assistant-note-body">{page.text}</pre>}
        {!editing && full && !deciding && !choosing
          && <FullNote page={page} busy={busy} invoke={invoke} editable={!!editable} />}
        {!editing && !page.review && plain && !choosing && !page.note.protected && page.note.author === "owner"
          && !page.note.id.startsWith("setup-") && new TextEncoder().encode(page.text).length <= 4096
          && <button disabled={busy || pending} onClick={() => remind(page.note.handle)}>Als Erinnerung planen</button>}
      </>}
      {deciding && !pending && <FullReview page={page} busy={busy} invoke={invoke} host={host} />}
      {choosing && !pending && opened
        && <FullChoice page={opened} busy={busy} invoke={invoke} dismiss={() => setDropped(opened.choice)} />}
      {editing ? full ? <div hidden={deciding || choosing}>
          <FullEditor page={page} busy={busy} invoke={invoke} cancel={() => setEdit(false)} />
        </div>
        : <Editor host={host} page={page} busy={busy} invoke={invoke} cancel={() => setEdit(false)} />
        : editable && !deciding && !choosing && <button disabled={busy} onClick={() => setEdit(true)}>
          {page.status === "note" ? "Bearbeiten" : "Neue Notiz"}
        </button>}
      {page.status === "notes" && !editing && (page.rows.length ? <ul className="assistant-list">
        {page.rows.map(row => <li key={row.handle}>
          <button disabled={busy} onClick={() => invoke({ op: "get", note: row.handle })}>
            <strong><bdi>{row.title || row.id}</bdi></strong>
            <span>{row.author === "owner" ? "Eigene Notiz" : "UIA"}</span>
            <small><bdi>{row.id}</bdi> · Revision {row.revision} · {when(row.updated_at)}
              {row.pinned && " · Angeheftet"}{row.archived && " · Archiviert"}{row.protected && " · Geschützt"}
              {!!row.checklist_total && " · " + row.checklist_done + " von " + row.checklist_total + " erledigt"}
              {!!row.schedules && " · Termine: " + row.schedules}
              {linkMark(row) && " · " + linkMark(row)}</small>
            {!!row.tags?.length && <small>Tags: <bdi>{row.tags.join(", ")}</bdi></small>}
            <small>{row.excerpt}</small>
          </button>
        </li>)}
      </ul> : <p>Keine passenden Notizen.</p>)}
    </>}
    {view?.status === "scheduled" && <>
      <h3>Zeitpläne</h3>
      <p>Alle Termine erscheinen in der lokalen Zeitzone dieses Browsers.</p>
      {view.rows.length ? view.rows.map(row => <ScheduleRow key={row.id} row={row} busy={blocked}
        onRuns={() => { setEdit(false); invoke({ op: "runs", schedule: row.id }); }} />)
        : <p>Keine Zeitpläne freigegeben.</p>}
    </>}
    {view?.status === "runs" && <ResearchHistory view={view} busy={blocked} pending={pending} invoke={invoke} />}
    {view && "more" in view && view.more && <button disabled={blocked}
      onClick={() => { setEdit(false); invoke({ op: "more", cursor: view.more! }); }}>Nächste Seite</button>}
  </section>;
}
