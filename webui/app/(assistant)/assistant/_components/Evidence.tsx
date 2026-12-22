import { useEffect, useState, type JSX } from "react";

import { advice, checks, effects, type Incidents, type Proposal, type Setup } from "@/lib/assistantEvidence";
import type { Run } from "./useAssistant";

type Props = { busy: boolean; run: Run };

function Time({ value }: { value: string | number }) {
  const date = new Date(typeof value === "number" ? value * 1000 : value);
  return <time dateTime={date.toISOString()}>{date.toLocaleString("de-DE", {
    dateStyle: "short", timeStyle: "medium",
  })}</time>;
}

/** Comparison values for the local operator. There is no action here, and the
 * identifier is never interpolated into the command. */
function SetupProposal({ value }: { value: Proposal }) {
  const [expired, setExpired] = useState<Proposal>();
  useEffect(() => {
    const timer = window.setTimeout(() => setExpired(value), value.valid_ms);
    return () => window.clearTimeout(timer);
  }, [value]);
  if (expired === value) return <p role="status">Der Vorschlag wird nicht mehr angezeigt. Prüfe die Übergabe erneut.</p>;
  return <>
    <h4>Diese UIA ab dem nächsten Start als Profilstandard verwenden?</h4>
    <dl className="assistant-facts">
      {(Object.keys(effects) as (keyof typeof effects)[]).map(key =>
        <div key={key}><dt>{effects[key]}</dt><dd>{value[key] ? "Ja" : "Nein"}</dd></div>)}
      <div><dt>Gültig bis</dt><dd><Time value={value.expires_at} /></dd></div>
    </dl>
    <p>Der lokale Operator muss einen neuen Plan mit beiden Werten prüfen und die Änderung gesondert freigeben. Diese Ansicht kann das Profil nicht ändern.</p>
    <p><code>harw setup plan --step select-uia</code></p>
    <dl className="assistant-facts">
      <div><dt><code>--definition</code></dt><dd><code><bdi>{value.definition}</bdi></code></dd></div>
      <div><dt><code>--expect-proposal</code></dt><dd><code>{value.review_key}</code></dd></div>
    </dl>
  </>;
}

export function SetupEvidence({ setup, busy, run }: Props & { setup?: Setup }): JSX.Element {
  const handoff = setup?.status === "ready" ? setup.handoff : undefined;
  const health = handoff?.health;
  return (
    <>
      <h3>Einrichtung</h3>
      <button disabled={busy} onClick={() => void run({ action: "setup" })}>Übergabe prüfen</button>
      {setup?.status === "unavailable" && <p>Der Einrichtungsstand ist auf diesem Gerät nicht verfügbar.</p>}
      {handoff === null && <p>Keine Einrichtung geteilt.</p>}
      {handoff && <article>
        <p>Übergeben am <Time value={handoff.handed_off_at} /></p>
        {handoff.proposal && <SetupProposal value={handoff.proposal} />}
        {health ? <>
          <h4>Lokale Momentaufnahme vom <Time value={health.observed_at} /></h4>
          <dl className="assistant-facts">
            {(Object.keys(checks) as (keyof typeof checks)[]).map(key =>
              <div key={key}><dt>{checks[key]}</dt><dd>{health[key] ? "Ja" : "Nein"}</dd></div>)}
          </dl>
          <p>Die lokale Prüfung gibt keine Auskunft über die aktuelle Verbindung zum Anbieter oder Gateway.</p>
        </> : <p>Keine lokalen Prüfergebnisse geteilt.</p>}
      </article>}
    </>
  );
}

function Finding({ row }: {
  row: { sentinel: string; sequence: string; finding: string; digest: string };
}) {
  return <dl className="assistant-facts">
    <div><dt>Fund</dt><dd><bdi>{row.finding}</bdi></dd></div>
    <div><dt>Sentinel</dt><dd><bdi>{row.sentinel}</bdi></dd></div>
    <div><dt>Folgenummer</dt><dd>{row.sequence}</dd></div>
    <div><dt>Prüfsumme</dt><dd><code>{row.digest}</code></dd></div>
  </dl>;
}

export function IncidentEvidence({ view, busy, run }: Props & { view?: Incidents }): JSX.Element {
  return (
    <section className="assistant-details">
      <h2>Zugewiesene Sicherheitsfälle</h2>
      <p>Die DoD-Freigabe gilt unabhängig vom Gespräch. Diese Ansicht ist schreibgeschützt.</p>
      <button disabled={busy} onClick={() => void run({ action: "assigned_incidents" })}>
        {view?.status === "original" ? "Zurück zu den aktuellen Fällen" : "Zuweisungen abrufen"}
      </button>
      {view?.status === "unavailable" && <p>Die DoD-Ansicht ist für dieses Gerät nicht verfügbar.</p>}
      {view?.status === "changed" && <p role="status">Die Zuweisung oder Frage ist nicht mehr aktuell. Rufe die Fälle erneut ab.</p>}
      {view?.status === "ready" && (view.rows.length ? view.rows.map(row => (
        <article key={row.sentinel + "/" + row.sequence}>
          <h3><bdi>{row.rule}</bdi></h3>
          <p>{advice[row.advice]}</p>
          <p>Zuweisung {row.revision} · gültig bis <Time value={row.expires} /></p>
          <Finding row={row} />
          {row.review ? <button disabled={busy}
            onClick={() => void run({ action: "original_question", review: row.review! })}>Originalfrage öffnen</button>
            : <p>Keine aktuelle Frage auf dieser Seite.</p>}
        </article>
      )) : <p>Für diese UIA ist auf der aktuellen Seite kein Sicherheitsfall sichtbar.</p>)}
      {view?.status === "original" && <article>
        <h3>Originalfrage zu <bdi>{view.rule}</bdi></h3>
        <p>Frage {view.revision} vom <Time value={view.asked} /> · offen bis <Time value={view.expires} /></p>
        <p>Sensor <bdi>{view.sensor}</bdi> · Schweregrad <bdi>{view.severity}</bdi></p>
        <Finding row={view} />
        <p>Zuweisung gültig bis <Time value={view.assignment_expires} /></p>
        <p>Prüfe die Frage im DoD-Posteingang auf einem dafür freigegebenen Gerät. Vergleiche Fund, Prüfsumme und Revision vor deiner Entscheidung.</p>
      </article>}
    </section>
  );
}
