"use client";

import { useState, type JSX } from "react";

import { stages, type Diagnostics, type Inspection, type Operation, type Target } from "@/lib/diagnostics";
import { CodeForm } from "./CodeForm";
import type { Run } from "./useAssistant";

type Props = { host: string; busy: boolean; run: Run };

const kinds = { server: "Server", android: "Android" } as const;
const domains = { stream: "Übertragung", chat: "Gespräch", onion: "Onion-Verbindung" } as const;
const states = {
  busy: "Der Endpunkt ist ausgelastet. Bitte später erneut versuchen.",
  unavailable: "Die Aktion ist abgelaufen oder nicht mehr freigegeben.",
  conflict: "Die Kennung bezeichnet bereits eine andere Aktion.",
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
            <button disabled={busy} onClick={() => void run({
              action: "endpoint", target: endpoint.key, operation: { op: "select" },
            })}>
              <strong><bdi>{endpoint.node}</bdi></strong>
              <span>{endpoint.seconds} s</span>
              <small>{kinds[endpoint.kind]} · {domains[endpoint.domain]} · {endpoint.capture ? "Erfassung möglich" : "Nur Ansicht"}</small>
            </button>
          </li>)}
        </ul>
        {!endpoints.length && <p>Derzeit ist kein Gerät freigegeben.</p>}
        {invitation ? <aside>
          <p>Auf Android die Diagnose öffnen, diesen Code eingeben und das Gerät prüfen.</p>
          <code className="diagnostic-invitation">{invitation.code}</code>
          <p>Noch {invitation.seconds} Sekunden. Halte die Ansicht bis zur Freigabe offen.</p>
        </aside> : <button disabled={busy} onClick={() => void run({ action: "invite_endpoint" })}>Android einladen</button>}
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
      {row.kind === "server" && <form onSubmit={event => {
        event.preventDefault();
        if (!busy && session) send({ op: "inspect", session });
      }}>
        <h3>Sitzungszustand</h3>
        <label>Freigegebene Sitzungs-ID
          <input required autoComplete="off" maxLength={128} value={session} onChange={e => edit(e.target.value)} />
        </label>
        <button disabled={busy || !session} type="submit">Zustand lesen</button>
        {view.session && <p><bdi>{view.session.id}</bdi> · {view.session.state}
          {view.session.age !== null && <> · Letztes Ereignis vor {view.session.age} ms</>}</p>}
      </form>}
    </>
  );
}
