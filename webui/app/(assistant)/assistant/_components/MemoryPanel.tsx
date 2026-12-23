import { createContext, useContext, useState } from "react";

import {
  deviceRights, discloses, endsEarlier, grantableRights, learningModes, maxRecallFacts, maxSpaceDays, memoryKey, rights, safeText,
  sameRecallFact, spaceDays,
  type Change, type DeviceRight, type Fact, type Facts, type HeldRight, type LearningMode, type ManagementCommand, type Memory,
  type MemoryRights, type MemorySettings,
  type OpenFact, type RecallFact, type Right, type RightRow, type SharedDetail,
  type SharedGrant, type SharedMemory, type SharedPurpose, type SharedRecord, type SharedRight, type SharedState, type Source,
  type SpaceSettingsRow,
} from "@/lib/assistantManagement";

/** Entries for the next message. Without a provider the panel offers none. */
export const RecallChoice = createContext<{
  facts: readonly RecallFact[]; toggle: (fact: RecallFact) => void;
} | undefined>(undefined);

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

// Choosing changes nothing on the host, so `writable` does not matter here.
function RecallToggle({ view, row, busy }: { view: Facts | OpenFact; row: Fact; busy: boolean }) {
  const choice = useContext(RecallChoice);
  if (!choice) return null;
  const { handle, space, fact, revision, updated, read_revision, inference_revision } = row;
  const same = choice.facts.find(item => item.space === space && item.fact === fact);
  const chosen = !!same && sameRecallFact(same, row);
  const full = !same && choice.facts.length >= maxRecallFacts;
  const until = view.recall_until;
  return <>
    <button aria-pressed={chosen} disabled={busy || !chosen && (!row.inference || until === undefined || full)}
      onClick={() => choice.toggle({
        handle, space, fact, revision, updated, read_revision, inference_revision, until: until ?? 0,
      })}>
      {chosen ? "Aus der Nachricht entfernen" : "Im Gespräch verwenden"}
    </button>
    {!row.inference && <small>Nicht für den Assistenten freigegeben</small>}
    {row.inference && full && <small>Höchstens acht Einträge pro Nachricht</small>}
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
    {!row.project && <RecallToggle view={view} row={row} busy={busy} />}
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

const sharedRights: Record<SharedRight, string> = { read: "Lesen", write: "Schreiben" };
// Neither right implies the other. State the limit wherever one is chosen.
const sharedLimits: Record<SharedRight, string> = {
  read: "Lesen schließt Schreiben nicht ein. Spätere Einträge sind eingeschlossen.",
  write: "Schreiben schließt Lesen nicht ein. Neue Einträge tragen die Kennung des Assistenten.",
};
const sharedPurposes: Record<SharedPurpose, string> = { conversation: "Gespräche", lessons: "Lehren" };
const sharedStates: Record<SharedState, string> = {
  active: "Aktiv", expired: "Abgelaufen", paused: "Assistent pausiert", unavailable: "Assistent nicht verfügbar",
  model_changed: "Assistent nutzt ein anderes Modell",
};
const sharedDays = [1, 7, 30, 90];

function sharedTime(value: string) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE")}</time>;
}

function SharedTerms({ row }: { row: Omit<SharedGrant, "handle" | "revision" | "state"> }) {
  return <>
    <p>Assistent <bdi>{row.instance}</bdi></p>
    <p>{sharedRights[row.right]} · Zweck {sharedPurposes[row.purpose]}</p>
    {row.right === "read" && <p>Verarbeitet durch <bdi>{row.provider ?? "Unbekannt"}</bdi> / <bdi>{row.model ?? "Unbekannt"}</bdi></p>}
    <p>{row.expires_at ? <>Gültig bis {sharedTime(row.expires_at)}</> : "Gültig, bis du den Zugriff zurücknimmst"}</p>
  </>;
}

function SharedRecords({ rows }: { rows: SharedRecord[] }) {
  return !rows.length ? <p>Das geteilte Gedächtnis hat noch keine Einträge.</p> : <ul>
    {rows.map(row => <li key={row.fact}>
      <bdi>{row.fact}</bdi> · Revision {row.revision} · Verfasst von <bdi>{row.author}</bdi> · {sharedPurposes[row.purpose]} · {sharedTime(row.updated)}
    </li>)}
  </ul>;
}

function CreateShared({ view, busy, invoke }: Controls & { view: SharedMemory }) {
  const [space, setSpace] = useState("");
  const taken = view.spaces.some(row => row.space === space);
  return <>
    <h3>Neues geteiltes Gedächtnis</h3>
    <label>Name
      <input value={space} onChange={event => setSpace(event.currentTarget.value)} autoCapitalize="none"
        autoComplete="off" disabled={busy} maxLength={60} spellCheck={false} />
      <small>1 bis 60 Kleinbuchstaben, Zahlen oder Bindestriche. Beginne mit einem Buchstaben oder einer Zahl.</small>
    </label>
    {taken && <p>Diesen Namen gibt es bereits.</p>}
    <p>Durch das Anlegen erhält kein Assistent Zugriff.</p>
    <button disabled={busy || taken || !memoryKey(space)} onClick={() => invoke({
      op: "preview", change: { kind: "share_create", space },
    })}>Anlegen prüfen</button>
  </>;
}

function GrantShared({ view, busy, invoke }: Controls & { view: SharedMemory }) {
  const [space, setSpace] = useState("");
  const [recipient, setRecipient] = useState("");
  const [right, setRight] = useState<SharedRight>();
  const [use, setUse] = useState<SharedPurpose>();
  const [term, setTerm] = useState("");
  // Reading always serves conversation. Only writing has a second purpose.
  const purpose = right === "read" ? "conversation" : use;
  // A read right names the exact model that processes the entries.
  const target = view.assistants.find(row => row.handle === recipient);
  const unrouted = !!target && (!target.provider || !target.model);
  return <fieldset className="assistant-sources" disabled={busy}>
    <legend>Zugriff geben</legend>
    <label>Geteiltes Gedächtnis
      <select value={space} onChange={event => setSpace(event.currentTarget.value)}>
        <option value="">Bitte wählen</option>
        {view.spaces.map(row => <option key={row.handle} value={row.handle}>{row.space}</option>)}
      </select>
    </label>
    <label>Assistent
      <select value={recipient} onChange={event => setRecipient(event.currentTarget.value)}>
        <option value="">Bitte wählen</option>
        {view.assistants.map(row => <option key={row.handle} value={row.handle} disabled={!row.active}>
          {row.instance}{!row.active && " · Derzeit nicht aktiv"}
        </option>)}
      </select>
    </label>
    {unrouted && <p>Verarbeitendes Modell unbekannt. Leserecht derzeit nicht möglich.</p>}
    {(["read", "write"] as const).map(item => <label key={item}>
      <input type="radio" name="shared-right" checked={right === item} disabled={item === "read" && unrouted} onChange={() => setRight(item)} />
      <span>{sharedRights[item]}. {sharedLimits[item]}</span>
    </label>)}
    {right === "read" && <p>Zweck {sharedPurposes.conversation}</p>}
    {right === "write" && (["conversation", "lessons"] as const).map(item => <label key={item}>
      <input type="radio" name="shared-purpose" checked={use === item} onChange={() => setUse(item)} />
      <span>Zweck {sharedPurposes[item]}</span>
    </label>)}
    <label>Dauer
      <select value={term} onChange={event => setTerm(event.currentTarget.value)}>
        <option value="">Bitte wählen</option>
        {sharedDays.map(days => <option key={days} value={days}>{days === 1 ? "1 Tag" : days + " Tage"}</option>)}
        <option value="open">Bis ich den Zugriff zurücknehme</option>
      </select>
    </label>
    <button disabled={busy || !space || !recipient || !right || !purpose || !term || right === "read" && unrouted} onClick={() => {
      if (right && purpose) invoke({ op: "preview", change: {
        kind: "share_grant", space, recipient, right, purpose, days: term === "open" ? null : Number(term),
      } });
    }}>Vorschau anfordern</button>
  </fieldset>;
}

// `writable` covers private entries of this device. The host decides about
// shared memory on its own, so no button here depends on it.
function SharedSpaces({ view, busy, invoke }: Controls & { view: SharedMemory }) {
  return <>
    <p>Nur Assistenten, denen du hier Zugriff gibst, können ein geteiltes Gedächtnis nutzen.
      Private Gedächtnisse, Gespräche und Personas werden dadurch nie geteilt.</p>
    {!view.spaces.length && <p>Noch kein geteiltes Gedächtnis.</p>}
    {view.spaces.map(row => <article key={row.handle}>
      <h3><bdi>{row.space}</bdi></h3>
      <p>Einträge {row.records} · Aktive Leserechte {row.readers} · Aktive Schreibrechte {row.writers}</p>
      <button disabled={busy} onClick={() => invoke({ op: "shared_space", handle: row.handle })}>Einträge und Zugriffe öffnen</button>
    </article>)}
    {!!view.spaces.length && (view.assistants.length ? <GrantShared view={view} busy={busy} invoke={invoke} />
      : <p>Kein Assistent verfügbar.</p>)}
    <CreateShared view={view} busy={busy} invoke={invoke} />
  </>;
}

function SharedSpaceView({ view, busy, invoke }: Controls & { view: SharedDetail }) {
  return <>
    <h3><bdi>{view.space.space}</bdi></h3>
    <h4>Zugriffe</h4>
    {!view.grants.length && <p>Kein Assistent hat Zugriff.</p>}
    {view.grants.map(row => <article key={row.handle}>
      <SharedTerms row={row} />
      <p>{sharedStates[row.state]} · Revision {row.revision}</p>
      <button disabled={busy} onClick={() => invoke({
        op: "preview", change: { kind: "share_withdraw", handle: row.handle },
      })}>Zugriff zurücknehmen…</button>
    </article>)}
    <h4>Einträge</h4>
    <SharedRecords rows={view.records} />
    <button disabled={busy} onClick={() => invoke({ op: "shared" })}>Zurück zur Übersicht</button>
  </>;
}

/** Confirmation of one change. A grant shows only what the host returned. */
export function SharedSummary({ view, change }: { view: SharedMemory | SharedDetail; change: Change }) {
  if (change.kind === "share_create") return <>
    <h3>Geteiltes Gedächtnis <bdi>{change.space}</bdi> anlegen</h3>
    <p>Dadurch erhält kein Assistent Zugriff.</p>
  </>;
  if (change.kind === "share_withdraw") {
    const row = view.status === "shared_space" && view.grants.find(item => item.handle === change.handle);
    return row ? <>
      <h3>Zugriff auf <bdi>{view.space.space}</bdi> zurücknehmen</h3>
      <SharedTerms row={row} />
      <p>{sharedStates[row.state]} · Revision {row.revision}</p>
      <p>Der nächste Abruf und das nächste Schreiben sind dann gesperrt.</p>
    </> : null;
  }
  const effect = change.kind === "share_grant" && view.review?.effect;
  if (!effect || !("records" in effect)) return <p role="alert">Die Vorschau ist unvollständig. Bestätige sie nicht.</p>;
  return <>
    <h3>Zugriff auf <bdi>{effect.space}</bdi> geben</h3>
    <SharedTerms row={effect} />
    <p>{sharedLimits[effect.right]}</p>
    {effect.replaces && <p>Ersetzt den bisherigen Zugriff, Revision {effect.replaces}.</p>}
    <h4>{effect.right === "read" ? "Einträge, die dieser Assistent lesen kann"
      : "Vorhandene Einträge, die dieser Assistent dadurch nicht lesen kann"}</h4>
    <SharedRecords rows={effect.records} />
  </>;
}

const rightStates: Record<HeldRight["state"], string> = {
  active: "Aktiv", expired: "Abgelaufen", ended: "Beendet, weil sich der Eintrag oder ein Recht darunter geändert hat",
  model_changed: "Modell geändert. Gib das Recht bei Bedarf erneut.",
};
const readEnds = "Damit enden auch Modellnutzung, Kontaktaufnahme und abgeleitete Einträge dieses Eintrags.";

function rightName(row: { space: string; fact: string | null }) {
  return row.fact === null ? row.space : row.space + " / " + row.fact;
}

function RightEnd({ end }: { end: string | null }) {
  return end ? <>Gültig bis {sharedTime(end)}</> : <>Gültig, bis du es entziehst</>;
}

function GrantDevice({ row, view, busy, invoke }: Controls & { row: RightRow; view: MemoryRights }) {
  const [device, setDevice] = useState("");
  const [right, setRight] = useState<DeviceRight | "">("");
  const [term, setTerm] = useState("");
  return <details>
    <summary>Recht für ein anderes Gerät vorschlagen</summary>
    <fieldset className="assistant-sources" disabled={busy}>
      <legend>Vorschlag für <bdi>{rightName(row)}</bdi></legend>
      <label>Gerät
        <select value={device} onChange={event => setDevice(event.currentTarget.value)}>
          <option value="">Bitte wählen</option>
          {view.devices.map(item => <option key={item.handle} value={item.handle}>{item.device}</option>)}
        </select>
      </label>
      <label>Recht
        <select value={right} onChange={event => setRight(event.currentTarget.value as DeviceRight | "")}>
          <option value="">Bitte wählen</option>
          {grantableRights(row).map(item => <option key={item} value={item}>{deviceRights[item]}</option>)}
        </select>
      </label>
      <label>Dauer
        <select value={term} onChange={event => setTerm(event.currentTarget.value)}>
          <option value="">Bitte wählen</option>
          {sharedDays.map(days => <option key={days} value={days}>{days === 1 ? "1 Tag" : days + " Tage"}</option>)}
          <option value="open">Bis ich es entziehe</option>
        </select>
      </label>
      <button disabled={busy || !device || !right || !term} onClick={() => {
        if (right) invoke({ op: "preview", change: {
          kind: "grant_right", handle: row.handle, right, device, days: term === "open" ? null : Number(term),
        } });
      }}>Vorschau anfordern</button>
    </fieldset>
  </details>;
}

// Like shared memory, rights do not depend on `writable`.
function RightsView({ view, busy, invoke }: Controls & { view: MemoryRights }) {
  return <>
    <h3>Rechte auf deine Gedächtnisse</h3>
    <p>Rechte für dieses Gerät gelten, bis du sie entziehst. Dein Assistent kann sich selbst keine Rechte geben.</p>
    {!view.can_grant && <p>Neue Rechte gibst du am Host.</p>}
    {!view.can_revoke && <p>Dieses Gerät kann keine Rechte entziehen. Das geht am Host.</p>}
    {view.proposals.map(row => <p key={[row.space, row.fact, row.right, row.device].join("/")}>
      <bdi>{rightName(row)}</bdi> · {deviceRights[row.right]} für Gerät <bdi>{row.device}</bdi> ·
      Wartet bis {sharedTime(row.valid_until)} auf die Bestätigung am Host
    </p>)}
    {!view.rows.length && <p>Keine Einträge.</p>}
    {view.rows.map(row => <article key={row.handle}>
      <h3><bdi>{rightName(row)}</bdi></h3>
      {!row.held.length && <p>Noch keine Rechte.</p>}
      {row.held.map(held => <div key={held.handle}>
        <p>{deviceRights[held.right]} · {rightStates[held.state]} · <RightEnd end={held.expires_at} /> · Revision {held.revision}
          {held.provider && <> · <bdi>{held.provider}</bdi> / <bdi>{held.model}</bdi></>}</p>
        {view.can_revoke && <button disabled={busy} onClick={() => invoke({
          op: "preview", change: { kind: "withdraw_right", handle: held.handle },
        })}>{deviceRights[held.right]} entziehen…</button>}
      </div>)}
      {!row.selected && row.held.some(held => held.state === "active")
        && <p>Dieses Gedächtnis ist auf diesem Gerät nicht ausgewählt. Das Recht wirkt erst danach.</p>}
      {!!row.available.length && <div className="assistant-bar">
        {row.available.map(right => <button key={right} disabled={busy} onClick={() => invoke({
          op: "preview", change: { kind: "grant_right", handle: row.handle, right, device: null, days: null },
        })}>{deviceRights[right]} {row.renew.includes(right) ? "erneut freigeben…" : "freigeben…"}</button>)}
      </div>}
      {!!view.devices.length && !!grantableRights(row).length
        && <GrantDevice row={row} view={view} busy={busy} invoke={invoke} />}
    </article>)}
    {view.more && <button disabled={busy} onClick={() => invoke({ op: "more", cursor: view.more! })}>Weitere Einträge</button>}
  </>;
}

/** Confirmation of one right. A new one shows only what the host returned. */
export function RightsSummary({ view, change }: { view: MemoryRights; change: Change }) {
  if (change.kind === "withdraw_right") {
    const row = view.rows.find(item => item.held.some(held => held.handle === change.handle));
    const held = row?.held.find(item => item.handle === change.handle);
    return row && held ? <>
      <h3>{deviceRights[held.right]} für <bdi>{rightName(row)}</bdi> entziehen</h3>
      <p>{rightStates[held.state]} · Revision {held.revision}</p>
      {held.right === "read" && <p>{readEnds}</p>}
    </> : null;
  }
  const effect = change.kind === "grant_right" && view.review?.effect;
  if (!effect || "records" in effect || "removes" in effect) return <p role="alert">Die Vorschau ist unvollständig. Bestätige sie nicht.</p>;
  return <>
    <h3>{deviceRights[effect.right]} für <bdi>{rightName(effect)}</bdi> freigeben</h3>
    <p>{effect.device === null ? "Für dieses Gerät" : <>Für Gerät <bdi>{effect.device}</bdi></>} · <RightEnd end={effect.expires_at} /></p>
    {effect.shared && <p>Diese Quelle ist geteilt.</p>}
    {discloses(effect.right) && <p>Der Text geht an <bdi>{effect.provider}</bdi> / <bdi>{effect.model}</bdi> und
      bleibt im Hauptgespräch lesbar.</p>}
    {effect.right === "outreach" && <p>Er wird auch im Hintergrund genutzt, um dich zu kontaktieren.</p>}
    {effect.device !== null && <p>Das ist nur ein Vorschlag. Er gilt erst, wenn du ihn innerhalb von 7 Tagen am Host bestätigst.</p>}
    {effect.replaces && <p>Ersetzt das bisherige Recht, Revision {effect.replaces}.
      {effect.right === "read" && effect.device === null && " " + readEnds}</p>}
  </>;
}

function dayCount(days: number) {
  return days === 1 ? "1 Tag" : days + " Tage";
}
/** Empty is the explicit choice without a limit. Other text is no choice. */
function chosenDays(text: string) {
  if (!text) return null;
  return /^[1-9]\d{0,3}$/.test(text) ? Number(text) : undefined;
}

function SpaceTerms({ row }: { row: Pick<SpaceSettingsRow, "learning" | "retain_days" | "review_days"> }) {
  return <ul>
    <li>Lernen: {learningModes[row.learning]}</li>
    <li>{row.retain_days === null ? "Einträge bleiben, bis du sie löschst"
      : "Einträge werden " + dayCount(row.retain_days) + " nach der letzten Änderung entfernt"}</li>
    <li>{row.review_days === null ? "Keine Erinnerung zur Prüfung"
      : "Erinnerung zur Prüfung " + dayCount(row.review_days) + " nach der letzten Änderung"}</li>
  </ul>;
}

function SpaceForm({ row, view, busy, invoke }: Controls & { row: SpaceSettingsRow; view: MemorySettings }) {
  const [learning, setLearning] = useState(row.learning);
  const [retain, setRetain] = useState(row.retain_days?.toString() ?? "");
  const [review, setReview] = useState(row.review_days?.toString() ?? "");
  const retain_days = chosenDays(retain);
  const review_days = chosenDays(review);
  const valid = retain_days !== undefined && review_days !== undefined && spaceDays(retain_days) && spaceDays(review_days);
  const changed = learning !== row.learning || retain_days !== row.retain_days || review_days !== row.review_days;
  const denied = retain_days !== undefined && endsEarlier(row, retain_days) && !view.can_shorten;
  return <fieldset className="assistant-sources" disabled={busy}>
    <legend>Einstellungen ändern</legend>
    <label>Lernen
      <select value={learning} onChange={event => setLearning(event.currentTarget.value as LearningMode)}>
        {(Object.keys(learningModes) as LearningMode[]).map(mode => <option key={mode} value={mode}>{learningModes[mode]}</option>)}
      </select>
    </label>
    <label>Tage bis zum Entfernen
      <input inputMode="numeric" autoComplete="off" maxLength={4} value={retain}
        onChange={event => setRetain(event.currentTarget.value)} />
      <small>Leer lassen, damit Einträge bleiben, bis du sie löschst.</small>
    </label>
    <label>Tage bis zur Erinnerung
      <input inputMode="numeric" autoComplete="off" maxLength={4} value={review}
        onChange={event => setReview(event.currentTarget.value)} />
      <small>Leer lassen für keine Erinnerung.</small>
    </label>
    {!valid && <p>Gib ganze Tage von 1 bis {maxSpaceDays} an oder lass das Feld leer.</p>}
    {denied && <p>Früher entfernen darf nur ein Gerät mit dem Recht zum Löschen.</p>}
    <button disabled={busy || !valid || !changed || denied} onClick={() => {
      if (retain_days !== undefined && review_days !== undefined) invoke({ op: "preview", change: {
        kind: "configure_space", handle: row.handle, learning, retain_days, review_days,
      } });
    }}>Prüfen</button>
  </fieldset>;
}

// Like the rights, settings do not depend on `writable`.
function SpaceSettingsView({ view, busy, invoke }: Controls & { view: MemorySettings }) {
  return <>
    <h3>Einstellungen der Gedächtnisse</h3>
    {!view.rows.length && <p>Keine Gedächtnisse freigegeben.</p>}
    {view.rows.map(row => <article key={row.handle}>
      <h3><bdi>{row.space}</bdi></h3>
      {row.shared && <p>Diese Quelle ist geteilt.</p>}
      <SpaceTerms row={row} />
      {row.review_due > 0 && <p>Zur Prüfung fällig: {row.review_due}
        {!!row.review.length && <> · <bdi>{row.review.join(", ")}</bdi></>}</p>}
      {view.can_change && <SpaceForm row={row} view={view} busy={busy} invoke={invoke} />}
    </article>)}
    <button disabled={busy} onClick={() => invoke({ op: "memory" })}>Zurück zum Gedächtnis</button>
  </>;
}

/** Confirmation of new settings. It shows only what the host returned. */
export function SettingsSummary({ view, change }: { view: MemorySettings; change: Change }) {
  const effect = change.kind === "configure_space" && view.review?.effect;
  if (!effect || !("removes" in effect)) return <p role="alert">Die Vorschau ist unvollständig. Bestätige sie nicht.</p>;
  return <>
    <h3>Einstellungen für <bdi>{effect.space}</bdi> übernehmen</h3>
    <SpaceTerms row={effect} />
    <p>{effect.removes === 0 ? "Dabei wird kein Eintrag entfernt."
      : effect.removes === 1 ? "Dabei wird 1 Eintrag entfernt."
        : "Dabei werden " + effect.removes + " Einträge entfernt. Dazu zählen auch daraus abgeleitete Einträge."}</p>
  </>;
}

export function MemoryPanel({ view, busy, invoke }: Controls & {
  view: Memory | Facts | OpenFact | SharedMemory | SharedDetail | MemoryRights | MemorySettings;
}) {
  const [query, setQuery] = useState("");
  const writer = view.status === "memory" && view.sources.find(item => !item.project && item.write && item.online && item.writable);
  const search = !query || safeText(query, 256);
  if (view.status === "shared" || view.status === "shared_space") return <>
    <h3>Geteiltes Gedächtnis für ausgewählte Assistenten</h3>
    {view.status === "shared" ? <SharedSpaces key={view.spaces[0]?.handle ?? view.revision} view={view} busy={busy} invoke={invoke} />
      : <SharedSpaceView view={view} busy={busy} invoke={invoke} />}
  </>;
  if (view.status === "rights") return <RightsView view={view} busy={busy} invoke={invoke} />;
  if (view.status === "space_settings") return <SpaceSettingsView view={view} busy={busy} invoke={invoke} />;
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
    {view.status === "memory" && view.access.share === true
      && <button disabled={busy} onClick={() => invoke({ op: "shared" })}>Geteiltes Gedächtnis verwalten</button>}
    {view.status === "memory" && view.access.share === true
      && <button disabled={busy} onClick={() => invoke({ op: "rights" })}>Rechte verwalten</button>}
    {view.status === "memory" && view.access.share === true && view.access.select
      && <button disabled={busy} onClick={() => invoke({ op: "space_settings" })}>Einstellungen der Gedächtnisse</button>}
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
