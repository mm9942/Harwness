import { useState } from "react";

import {
  memoryKey, rights, safeText,
  type Fact, type Facts, type ManagementCommand, type Memory, type OpenFact, type Right, type Source,
} from "@/lib/assistantManagement";

type Controls = { busy: boolean; invoke: (operation: ManagementCommand) => void };

function Profile({ view, busy, invoke }: Controls & { view: Memory }) {
  const { sources, access, revision, writable, can_select } = view;
  const [read, setRead] = useState(() => sources.filter(item => item.read).map(item => item.handle));
  const [write, setWrite] = useState(() => sources.find(item => item.write)?.handle ?? "");
  const editable = writable && access.select && can_select;
  const changed = sources.some(item => item.read !== read.includes(item.handle) || item.write !== (write === item.handle));
  const invalidWriter = !!write && !sources.some(item => item.handle === write && item.writable);
  return <>
    <h3>Speicherauswahl · Revision {revision}</h3>
    {!sources.length ? <p>Keine Quellen freigegeben.</p> : <>
      {!can_select && access.select && <p>Die Auswahl enthält weitere oder lokal verwaltete Quellen und lässt sich hier nicht ersetzen.</p>}
      <fieldset className="assistant-sources" disabled={busy || !editable}>
        <legend>Lesen aus bis zu acht Quellen</legend>
        {sources.map(item => {
          const checked = read.includes(item.handle);
          return <label key={item.handle}>
            <input type="checkbox" checked={checked} disabled={!checked && read.length >= 8}
              onChange={() => setRead(checked ? read.filter(id => id !== item.handle) : [...read, item.handle])} />
            <span><bdi>{item.space}</bdi> · {item.project ? "Projekt · nur Lesen" : item.shared ? "Geteilt" : "Persönlich"} · {item.online ? "Online" : "Offline"}</span>
          </label>;
        })}
        <label>Schreibziel
          <select value={write} onChange={event => setWrite(event.currentTarget.value)}>
            <option value="">Kein Schreibziel</option>
            {sources.filter(item => item.writable || item.write).map(item =>
              <option key={item.handle} value={item.handle} disabled={!item.writable}>
                {item.space}{item.shared && " · Geteilt"}{!item.writable && " · Nicht schreibbar"}
              </option>)}
          </select>
        </label>
      </fieldset>
      {editable && <button disabled={busy || !changed || invalidWriter} onClick={() => invoke({
        op: "preview", change: { kind: "select", read, write: write || null },
      })}>Auswahl prüfen</button>}
    </>}
  </>;
}

function WriteFact({ source, record, busy, invoke }: Controls & (
  { source: Source; record?: never } | { record: OpenFact; source?: never }
)) {
  const [id, setId] = useState("");
  const [text, setText] = useState(record?.text ?? "");
  const valid = safeText(text, 3072, true) && (record ? text !== record.text : memoryKey(id));
  return <>
    {source && <>
      <h3>Eintrag in {source.space} anlegen</h3>
      {source.shared && <p>Diese Quelle ist geteilt. Prüfe, wer den Eintrag lesen kann.</p>}
      <label>Name für den Eintrag
        <input value={id} onChange={event => setId(event.currentTarget.value)} autoCapitalize="none"
          autoComplete="off" disabled={busy} maxLength={60} spellCheck={false} />
        <small>1 bis 60 Kleinbuchstaben, Zahlen oder Bindestriche. Beginne mit einem Buchstaben oder einer Zahl.</small>
      </label>
    </>}
    <label>{source ? "Neuer Eintrag" : "Korrektur"}
      <textarea rows={5} value={text} onChange={event => setText(event.currentTarget.value)}
        spellCheck={false} autoComplete="off" maxLength={3072} disabled={busy} />
      <small>{new TextEncoder().encode(text).length} von 3072 Bytes</small>
    </label>
    <button disabled={busy || !valid} onClick={() => invoke({ op: "preview", change: source
      ? { kind: "create", source: source.handle, fact: id, text }
      : { kind: "correct", handle: record.row.handle, text } })}>
      {source ? "Eintrag prüfen" : "Korrektur prüfen"}
    </button>
  </>;
}

function Entry({ view, row, busy, invoke }: Controls & { view: Facts | OpenFact; row: Fact }) {
  const { access, writable } = view;
  const handle = row.handle;
  const allowed: Right[] = ["read"];
  if (row.inference) allowed.push("inference");
  if (row.outreach) allowed.push("outreach");
  const actions = writable && !row.project && (view.status === "fact" || !access.view);
  return <article>
    <h3>{row.space} / {row.fact}</h3>
    <p>Revision {row.revision} · <time dateTime={row.updated}>{new Date(row.updated).toLocaleString("de-DE")}</time></p>
    {row.project && <p>Freigegebener Projekteintrag · nur Lesen</p>}
    <p>Freigegeben für {allowed.map(right => rights[right]).join(", ")}</p>
    {view.status === "fact" ? <>
      <pre className="assistant-note-body">{view.text}</pre>
      {!row.project && access.save && row.can_save && writable && <WriteFact record={view} busy={busy} invoke={invoke} />}
    </> : access.view && <button disabled={busy} onClick={() => invoke({ op: "fact", handle })}>Eintrag öffnen</button>}
    {actions && <div className="assistant-bar">
      {access.revoke && allowed.map(right =>
        <button key={right} disabled={busy} onClick={() => invoke({
          op: "preview", change: { kind: "revoke", handle, right },
        })}>{rights[right]} entziehen…</button>)}
      {access.forget && <button disabled={busy} onClick={() => invoke({
        op: "preview", change: { kind: "forget", handle },
      })}>Löschung prüfen</button>}
    </div>}
  </article>;
}

export function MemoryPanel({ view, busy, invoke }: Controls & { view: Memory | Facts | OpenFact }) {
  const [query, setQuery] = useState("");
  const writer = view.status === "memory" && view.sources.find(item => !item.project && item.write && item.online && item.writable);
  const search = !query || safeText(query, 256);
  return <>
    <h3>Gedächtnis</h3>
    {view.status !== "fact" && view.partial && <p role="status">
      Die Ansicht ist unvollständig. Einige freigegebene Quellen sind derzeit nicht erreichbar.
    </p>}
    {!view.access.view && <p>Nur Metadaten freigegeben. Inhalte bleiben verborgen.</p>}
    <form className="assistant-bar" onSubmit={event => {
      event.preventDefault();
      if (search && !busy) invoke({ op: "search", query });
    }}>
      <label>Einträge suchen
        <input type="search" autoComplete="off" spellCheck={false} disabled={busy} value={query} maxLength={256}
          placeholder="Alle Einträge" onChange={event => setQuery(event.currentTarget.value)} />
      </label>
      <button type="submit" disabled={busy || !search}>Suchen</button>
    </form>
    {view.status === "memory" && <Profile key={view.sources[0]?.handle} view={view} busy={busy} invoke={invoke} />}
    {view.status === "memory" && view.writable && view.access.save && writer
      && <WriteFact key={writer.handle} source={writer} busy={busy} invoke={invoke} />}
    {view.status === "facts" && <>
      {!view.rows.length && <p>{view.partial ? "Keine Treffer in den erreichbaren Quellen." : "Keine Einträge gefunden."}</p>}
      {view.rows.map(row => <Entry key={row.handle} row={row} view={view} busy={busy} invoke={invoke} />)}
      {view.more && <button disabled={busy} onClick={() => invoke({ op: "more", cursor: view.more! })}>Weitere Einträge</button>}
    </>}
    {view.status === "fact" && <Entry key={view.row.handle} row={view.row} view={view} busy={busy} invoke={invoke} />}
  </>;
}
