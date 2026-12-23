"use client";

import { useState, type JSX, type ReactNode } from "react";

import {
  approvals, comparable, inspectable, reasons, features, findings, owners, presences, providers, reachable, recoveries, sessionStates, sourceStates,
  stages, verifications,
  type Bundle, type Comparison, type Counts, type Diagnostics, type Inspection, type Observed, type Operation, type Recovery,
  type SessionDetail, type Target,
} from "@/lib/diagnostics";
import { CodeForm } from "./CodeForm";
import type { Run } from "./useAssistant";

type Props = { host: string; busy: boolean; run: Run };

const kinds = { server: "Server", android: "Android" } as const;
const domains = { stream: "Übertragung", chat: "Gespräch", onion: "Onion-Verbindung", ui: "Anzeige" } as const;
const states = {
  busy: "Der Endpunkt ist ausgelastet. Bitte später erneut versuchen.",
  unavailable: "Die Aktion ist abgelaufen oder nicht mehr freigegeben.",
  conflict: "Die Kennung bezeichnet bereits eine andere Aktion.",
} as const;
const impacts = {
  nothing_stops: "Es wird nichts beendet.", turn_ends: "Die laufende Runde endet.", job_ends: "Der Auftrag endet.",
} as const;
const deciders = {
  owner_opens_session: "Du öffnest die Sitzung selbst.", owner_stops_turn: "Du stoppst die Runde selbst in der Sitzung.",
  work_control_review: "Du prüfst und bestätigst es bei den Aufträgen.",
} as const;
const captures = { active: "aktiv", expired: "abgelaufen", stopped: "beendet", exhausted: "Limit erreicht" } as const;

export function DiagnosticPanel({ data, ...props }: Props & { data: Diagnostics }): JSX.Element {
  const { run, busy } = props;
  const { endpoints, invitation, inspection } = data;
  const row = endpoints.find(e => e.key === inspection?.key);
  return (
    <section aria-label="Gerätediagnose">
      <div className="assistant-bar">
        <h2>Gerätediagnose</h2>
        <button disabled={busy} onClick={() => void run({ action: "close_endpoints" })}>Diagnose schließen</button>
      </div>
      {row && inspection ? <Observation key={row.key} {...props} row={row} view={inspection} /> : <>
        <p>Wähle ein freigegebenes Gerät. Du siehst Ereignisse wie Verbindungen und Unterbrechungen.
          Nachrichten und Protokolltexte bleiben auf dem Gerät.</p>
        <ul className="assistant-list">
          {endpoints.map(endpoint => <li key={endpoint.key}>
            <button disabled={busy || !reachable(endpoint) || data.compare?.running} onClick={() => void run({
              action: "endpoint", target: endpoint.key, operation: { op: "select" },
            })}>
              <strong><bdi>{endpoint.node}</bdi></strong>
              <span>{endpoint.seconds} s</span>
              <small>{kinds[endpoint.kind]} · {domains[endpoint.domain]} · {!reachable(endpoint) ? "Nur Status, derzeit nicht abrufbar"
                : endpoint.capture ? "Erfassung möglich" : "Nur Ansicht"}</small>
            </button>
            <Verified row={endpoint} />
          </li>)}
        </ul>
        {data.truncated && <p>Es gibt weitere Geräte, die hier nicht angezeigt werden können.</p>}
        {!endpoints.length && <p>Derzeit ist kein Gerät freigegeben.</p>}
        {data.compare !== undefined && <Compare {...props} endpoints={endpoints} compare={data.compare} />}
        {invitation ? <aside>
          <p>Auf Android die Diagnose öffnen, diesen Code eingeben und das Gerät prüfen.</p>
          <code className="diagnostic-invitation">{invitation.code}</code>
          <p>Noch {invitation.seconds} Sekunden. Halte die Ansicht bis zur Freigabe offen.</p>
        </aside> : <button disabled={busy} onClick={() => void run({ action: "invite_endpoint" })}>Android einladen</button>}
      </>}
    </section>
  );
}

function Verified({ row }: { row: Target }): JSX.Element | null {
  const { presence, observed, identity } = row;
  if (presence == null || observed == null || identity == null) return null;
  const time = new Date(Number(observed));
  return (
    <p>
      {presences[presence]} · Zuletzt bestätigt{" "}
      <time dateTime={time.toISOString()}>{time.toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" })}</time>
      {identity.device !== null && <> · Gerät <bdi>{identity.device}</bdi></>}
      {" "}· Mandant <bdi>{identity.tenant}</bdi> · Inhaber <bdi>{identity.owner}</bdi> · Aussteller <bdi>{identity.issuer}</bdi>
      {" "}· Protokoll {identity.protocol}{!!identity.features.length && <> · Unterstützt {identity.features.map(name => features[name]).join(", ")}</>}
    </p>
  );
}

const certainties = { known: "", unknown: "", partial: " (unvollständig)", stale: " (veraltet)" } as const;

function ago(age: string): string {
  return "vor " + (BigInt(age) / BigInt(1000)).toString() + " s";
}

function counted(value: Counts): string {
  return `${value.running} laufen, ${value.waiting} warten, ${value.done} fertig, ${value.failed} fehlgeschlagen`;
}

function Fact<T>({ name, fact, none, show }: {
  name: string; fact: Observed<T>; none?: string; show: (value: T) => ReactNode;
}): JSX.Element {
  const value = fact.value === null ? none ?? "Unbekannt" : show(fact.value);
  return (
    <div>
      <dt>{name}</dt>
      <dd>{fact.certainty === "unknown" ? "Unbekannt" : <>
        {value}{certainties[fact.certainty]}
        {fact.age !== null && fact.age !== "0" && <> · {ago(fact.age)}</>}
      </>}</dd>
    </div>
  );
}

function Compare({ host, busy, run, endpoints, compare }: Props & {
  endpoints: Target[]; compare: Comparison | null;
}): JSX.Element | null {
  const [chosen, choose] = useState<{ phone?: string; server?: string }>({});
  const [seconds, change] = useState(20);
  const phones = endpoints.filter(e => comparable(e, "android"));
  const servers = endpoints.filter(e => comparable(e, "server"));
  const phone = phones.find(e => e.key === chosen.phone) ?? phones[0];
  const server = servers.find(e => e.key === chosen.server) ?? servers[0];
  const send = (target: string, operation: Operation, code?: string) =>
    void run({ action: "endpoint", target, operation }, code);
  if (!compare && !(phone && server)) return null;
  const review = compare?.proposal;
  return (
    <section aria-label="Handy und Server vergleichen">
      <h3>Handy und Server vergleichen</h3>
      <p>Steht ein Gespräch, siehst du hier, ob es am Handy, an der Verbindung oder am Server hängt.
        Erfasst werden nur Schritte und Zeiten, keine Inhalte.</p>
      {phone && server && !compare?.running && <>
        <label>Handy
          <select disabled={busy} value={phone.key} onChange={e => choose({ ...chosen, phone: e.target.value })}>
            {phones.map(e => <option key={e.key} value={e.key}>{e.node}</option>)}
          </select>
        </label>
        <label>Server
          <select disabled={busy} value={server.key} onChange={e => choose({ ...chosen, server: e.target.value })}>
            {servers.map(e => <option key={e.key} value={e.key}>{e.node}</option>)}
          </select>
        </label>
        <label>Dauer in Sekunden
          <input type="number" min={5} max={Math.min(phone.seconds, server.seconds)} step={1}
            value={Number.isNaN(seconds) ? "" : seconds}
            onChange={event => change(event.currentTarget.valueAsNumber)} />
        </label>
        <button disabled={busy || !Number.isInteger(seconds) || seconds < 5
          || seconds > Math.min(phone.seconds, server.seconds)}
          onClick={() => send(phone.key, { op: "preview_compare", server: server.key, seconds })}>Vergleich vorbereiten</button>
      </>}
      {compare && review && <CodeForm review={review} host={host} label={"Für " + compare.seconds + " s vergleichen"}
        disabled={busy} onCode={code => send(compare.phone, { op: "start_compare", review }, code)} />}
      {compare?.finding && <Compared compare={compare} finding={compare.finding} />}
      {compare && <button disabled={busy} onClick={() => send(compare.phone, { op: "stop_compare" })}>
        {compare.running ? "Vergleich beenden" : review ? "Vergleich verwerfen" : "Ergebnis schließen"}</button>}
    </section>
  );
}

function span(milliseconds: string): string {
  return (Number(milliseconds) / 1_000).toLocaleString("de-DE", { minimumFractionDigits: 1, maximumFractionDigits: 1 });
}

function Compared({ compare, finding }: { compare: Comparison; finding: keyof typeof findings }): JSX.Element {
  const names = { android: "Handy", server: "Server" } as const;
  return (
    <>
      <p role="status"><strong>{findings[finding]}</strong>{compare.running && " Der Vergleich läuft noch."}</p>
      <dl className="assistant-facts">
        <Fact name="Anzeige" fact={compare.ui} show={value => stages[value]} />
        <Fact name="Auf dem Handy empfangen" fact={compare.stream} show={value => stages[value]} />
        <Fact name="Server" fact={compare.work} show={value => stages[value]} />
      </dl>
      {compare.same === null && <p>Es ist nicht belegt, dass beide dasselbe Gespräch meinen.</p>}
      {compare.sources.map(({ kind, state, gap }) => <p key={kind} hidden={!sourceStates[state] && !gap}>
        {sourceStates[state] && <>{names[kind]}: Die Erfassung {sourceStates[state]}. </>}
        {gap && <>{names[kind]}: Es fehlen Ereignisse.</>}
      </p>)}
      {!!compare.events.length && <>
        <div className="diagnostic-events">
          <table>
            <thead><tr><th>Gerät</th><th>Sekunden ab Start</th><th>Runde</th><th>Ereignis</th></tr></thead>
            <tbody>{compare.events.map((e, index) => <tr key={index}>
              <td>{names[e.source]}</td>
              <td>{!e.certain && "≈ "}{e.from === null ? "?" : span(e.from)} bis {span(e.to)}</td>
              <td>{e.round ?? "Unbekannt"}</td><td>{stages[e.stage]}</td>
            </tr>)}</tbody>
          </table>
        </div>
        <p>≈ bedeutet, dass die Reihenfolge gegenüber dem anderen Gerät nicht belegt ist.
          Gleiche Zahlen unter „Runde“ meinen dasselbe Gespräch oder dieselbe Runde.</p>
      </>}
    </>
  );
}

function SessionFacts({ id, age, detail }: { id: string; age: string | null; detail: SessionDetail }): JSX.Element {
  const time = new Date(Number(detail.observed));
  return (
    <dl className="assistant-facts">
      <div><dt>{owners[detail.owner]}</dt><dd><bdi>{id}</bdi></dd></div>
      {detail.reason !== undefined && <div><dt>Grund</dt>
        <dd>{detail.reason ? reasons[detail.reason] : detail.state.value ? "Kein Grund bekannt" : "Unbekannt"}</dd></div>}
      <Fact name="Zustand" fact={detail.state} show={value =>
        sessionStates[value.state] + (value.depth === undefined ? "" : ` (${value.depth})`)} />
      <Fact name="Schritt" fact={detail.stage} show={value => stages[value]} />
      <Fact name="Freigabe" fact={detail.approval} none="Keine"
        show={value => <>{approvals[value.kind]} · <bdi>{value.id}</bdi></>} />
      <Fact name="Modellanfrage" fact={detail.request} show={value => stages[value]} />
      <Fact name="Modelldienst" fact={detail.provider} show={value => providers[value]} />
      <Fact name="Agenten" fact={detail.workers} show={counted} />
      <Fact name="Aufträge" fact={detail.jobs} show={counted} />
      <Fact name="Verbindung" fact={detail.attached}
        show={value => value ? "Ein Client ist verbunden" : "Kein Client ist verbunden"} />
      <div>
        <dt>Gelesen</dt>
        <dd><time dateTime={time.toISOString()}>{time.toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" })}</time>
          {" "}· Letztes Ereignis {age === null ? "unbekannt" : ago(age)}</dd>
      </div>
    </dl>
  );
}

function RecoveryAdvice({ recovery, verification }: {
  recovery: Recovery | null; verification: keyof typeof verifications | null;
}): JSX.Element {
  return (
    <>
      {verification && <p role="status">{verifications[verification]}</p>}
      {recovery && <section aria-label="Vorschlag">
        <h3>Vorschlag</h3>
        <p>{recoveries[recovery.action]}</p>
        <dl className="assistant-facts">
          <div><dt>Folge</dt><dd>{impacts[recovery.impact]}</dd></div>
          <div><dt>Rückgängig machen</dt><dd>{recovery.reversible ? "möglich" : "nicht möglich"}</dd></div>
          <div><dt>Freigabe</dt><dd>{deciders[recovery.approval]}</dd></div>
        </dl>
        <p>Hier wird nichts von selbst ausgeführt.</p>
      </section>}
    </>
  );
}

function save(text: string) {
  const url = URL.createObjectURL(new Blob([text], { type: "application/json" }));
  const link = window.document.createElement("a");
  link.href = url;
  link.download = "harw-diagnose.json";
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 1_000);
}

function BundleReview({ row, bundle, seconds, busy, send }: {
  row: Target; bundle: Bundle | null; seconds: number; busy: boolean; send: (operation: Operation) => void;
}): JSX.Element {
  const lost = bundle && (bundle.dropped !== "0" || bundle.omitted !== "0");
  return (
    <section aria-label="Diagnosedatei">
      <h3>Diagnosedatei</h3>
      <p>Du siehst zuerst den ganzen Inhalt. Gespeichert wird genau dieser Text und erst nach deiner Bestätigung.
        Er enthält keine Gesprächsinhalte und keine Kennungen von Geräten oder Sitzungen.</p>
      <button disabled={busy} onClick={() => send({ op: "preview_bundle", seconds })}>Diagnosedatei prüfen</button>
      {bundle && <>
        <p>Quelle (steht nicht in der Datei): <bdi>{row.node}</bdi>
          {row.identity && <> · Aussteller <bdi>{row.identity.issuer}</bdi></>}</p>
        <p>{bundle.size} Byte · Noch {bundle.seconds} s verfügbar</p>
        {lost ? <p>Es fehlen Ereignisse: {bundle.dropped} hatte die Quelle nicht mehr, {bundle.omitted} passten nicht in die Datei.</p>
          : bundle.gap && <p>Es fehlen Ereignisse.</p>}
        <pre className="assistant-note-body">{bundle.document}</pre>
        <div className="assistant-bar">
          {bundle.exported
            ? <button className="primary" disabled={busy} onClick={() => save(bundle.document)}>Datei speichern</button>
            : <button className="primary" disabled={busy}
              onClick={() => send({ op: "export_bundle", digest: bundle.digest })}>Export bestätigen</button>}
          <button disabled={busy} onClick={() => send({ op: "discard_bundle" })}>Verwerfen</button>
        </div>
      </>}
    </section>
  );
}

function Observation({ host, row, view, run, busy }: Props & { row: Target; view: Inspection }): JSX.Element {
  const [seconds, change] = useState(Math.min(30, Math.max(1, row.seconds - 2)));
  const [session, edit] = useState("");
  const send = (operation: Operation, code?: string) =>
    void run({ action: "endpoint", target: row.key, operation }, code);
  const blocked = busy || !Number.isInteger(seconds) || seconds < 1 || seconds > row.seconds;
  const { status, receipt, proposal } = view;
  return (
    <>
      <div className="assistant-bar">
        <strong><bdi>{row.node}</bdi></strong>
        <span>{kinds[row.kind]} · {domains[row.domain]} · Noch {row.seconds} s</span>
        <button disabled={busy} onClick={() => send({ op: "status" })}>Status lesen</button>
      </div>
      <Verified row={row} />
      {status && <p>{status.captures} Erfassungen · {status.subscriptions} Abos
        {status.age !== null && <> · Bei Abfrage letztes Ereignis vor {status.age} ms</>}</p>}
      {view.state && <p role="alert">{states[view.state]}</p>}
      <label>Dauer je Abo oder Erfassung in Sekunden
        <input type="number" min={1} max={row.seconds} step={1} value={Number.isNaN(seconds) ? "" : seconds}
          onChange={event => change(event.currentTarget.valueAsNumber)} />
      </label>
      <div className="assistant-bar">
        <button disabled={busy} onClick={() => send({ op: "snapshot", reset: false })}>Nächste Ereignisse</button>
        <button disabled={busy || view.subscribed} onClick={() => send({ op: "snapshot", reset: true })}>Ab Anfang lesen</button>
        {view.subscribed
          ? <button disabled={busy} onClick={() => send({ op: "unsubscribe" })}>Abo beenden</button>
          : <button disabled={blocked} onClick={() => send({ op: "subscribe", seconds })}>Live abonnieren</button>}
      </div>
      <p>Cursor {view.cursor} · {view.dropped} verworfen{view.gap && " · Lücke im Verlauf"}</p>
      {view.events.length ? <div className="diagnostic-events">
        <table>
          <thead><tr><th>Nr.</th><th>Ab Start</th><th>Ereignis</th></tr></thead>
          <tbody>{view.events.slice().reverse().map(e => <tr key={e.sequence}>
            <td>{e.sequence}</td><td>+{e.elapsed} ms</td><td>{stages[e.stage]}</td>
          </tr>)}</tbody>
        </table>
      </div> : <p>Keine Ereignisse geladen.</p>}
      {row.capture && <>
        <h3>Fortschritt erfassen</h3>
        <p>Die Erfassung endet beim Schließen der Diagnose oder beim Ablauf. Ein Abo kannst du getrennt beenden.</p>
        {receipt && <p>Erfassung {captures[receipt.state]}{view.capturing && <> · Noch {receipt.seconds} s</>}</p>}
        {view.capturing ? <div className="assistant-bar">
          <button disabled={busy} onClick={() => send({ op: "capture_status" })}>Erfassung prüfen</button>
          <button disabled={busy} onClick={() => send({ op: "stop_capture" })}>Erfassung stoppen</button>
        </div> : <>
          <button disabled={blocked} onClick={() => send({ op: "preview_capture", seconds })}>Erfassung vorbereiten</button>
          {proposal && <CodeForm review={proposal.review} host={host} label={"Für " + proposal.seconds + " s erfassen"}
            disabled={busy || proposal.seconds > row.seconds || proposal.seconds !== seconds}
            onCode={code => send({ op: "start_capture", review: proposal.review }, code)} />}
        </>}
      </>}
      {row.rights?.export && <BundleReview row={row} bundle={view.bundle ?? null} seconds={Math.min(120, row.seconds)}
        busy={busy} send={send} />}
      {row.kind === "server" && <form onSubmit={event => {
        event.preventDefault();
        if (!busy && session) send({ op: "inspect", session });
      }}>
        <h3>Sitzungszustand</h3>
        <label>Freigegebene Sitzungs-ID
          <input required autoComplete="off" maxLength={128} value={session} onChange={e => edit(e.target.value)} />
        </label>
        <button disabled={busy || !session} type="submit">Zustand lesen</button>
        {view.session && !view.session.detail && <p><bdi>{view.session.id}</bdi> · {view.session.state}
          {view.session.age !== null && <> · Letztes Ereignis vor {view.session.age} ms</>}</p>}
      </form>}
      {row.kind === "android" && inspectable(row) && <>
        <h3>Zustand des freigegebenen Chats</h3>
        <p>Lesbar, solange die App geöffnet und entsperrt ist. Titel und Text werden nie gezeigt.</p>
        <button disabled={busy} onClick={() => send({ op: "inspect" })}>Zustand lesen</button>
      </>}
      {inspectable(row) && view.session?.detail && <>
        <SessionFacts id={view.session.id} age={view.session.age} detail={view.session.detail} />
        <RecoveryAdvice recovery={view.session.recovery ?? null} verification={view.session.verification ?? null} />
      </>}
    </>
  );
}
