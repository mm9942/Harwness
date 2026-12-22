import { useEffect, useState, type JSX } from "react";

import {
  actions, advice, answers, approvals, checks, consequences, effects, operations, preferences, progress,
  reversibilities, sources, uncertainties,
  type Candidate, type Detail, type Incidents, type Operation, type Prior, type Proposal, type Reference, type Setup,
} from "@/lib/assistantEvidence";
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

function operationText(operation: Operation) {
  switch (operation.kind) {
    case "reconcile_receipt": return `Originalbeleg zu „${actions[operation.action]}“ klären`;
    case "enforcement_proposal": return `Schutzmaßnahme „${actions[operation.action]}“ erwägen`;
    default: return operations[operation.kind];
  }
}

function reasonText(reasons: (keyof typeof uncertainties)[]) {
  return reasons.map(reason => uncertainties[reason]).join(", ");
}

function Recommendation({ value }: { value: Candidate }) {
  switch (value.state) {
    case "not_granted": return <p>Empfehlung: nicht freigegeben</p>;
    case "unreadable": return <p>Empfehlung: unbekannt, das Vorfallprotokoll ist nicht lesbar</p>;
    case "none_stored": return <p>Empfehlung: keine gespeichert</p>;
    case "stored": return <>
      <dl className="assistant-facts">
        <div><dt>Empfehlung</dt><dd>{operationText(value.operation)}</dd></div>
        <div><dt>Wirkung</dt><dd>{consequences[value.consequence]} · {reversibilities[value.reversibility]}</dd></div>
        <div><dt>Erforderlich</dt><dd>{approvals[value.approval]}</dd></div>
        <div><dt>Erstellt</dt><dd><Time value={value.created_unix} /></dd></div>
        <div><dt>Frist</dt><dd><Time value={value.deadline_unix} /></dd></div>
        <div><dt>Stand</dt><dd>{progress[value.progress]}</dd></div>
        {!!value.uncertainty?.length && <div><dt>Unsicher</dt><dd>{reasonText(value.uncertainty)}</dd></div>}
      </dl>
      {value.stale && <p>Veraltet: Fakten oder Frist haben sich geändert.</p>}
    </>;
  }
}

/** Withheld answers are unknown, so the list never claims that there are none. */
function References({ title, rows = [], withheld = false }: {
  title: string; rows?: Reference[]; withheld?: boolean;
}) {
  return <>
    <h5>{title}</h5>
    {rows.length > 0 && <ul>{rows.map(({ reference, stale }, index) => <li key={index}>
      {sources[reference.source]} · {reference.observed_unix == null
        ? "Zeit unbekannt" : <Time value={reference.observed_unix} />}
      {reference.incomplete && " · unvollständig"}{stale && " · veraltet"}
    </li>)}</ul>}
    {withheld ? <p>Operatorantworten sind in dieser Ansicht nicht sichtbar.</p>
      : rows.length === 0 && <p>keine bekannt</p>}
  </>;
}

function PriorDecisions({ value }: { value: Prior }) {
  if (value.state === "not_granted") return <p>Frühere Entscheidungen: nicht freigegeben</p>;
  if (value.state === "not_comparable") {
    return <p>Frühere Entscheidungen: mit den aktuellen Belegen nicht vergleichbar</p>;
  }
  const { decisions = [], omitted = 0, preferences: reviewed = [] } = value;
  return <>
    {decisions.length || omitted ? <>
      <h5>Frühere Entscheidungen in vergleichbaren Fällen</h5>
      <ul>
        {decisions.map((row, index) => <li key={index}>
          {answers[row.answer]} · <Time value={row.decided_unix} />{row.pinned && " · angeheftet"}
        </li>)}
        {omitted > 0 && <li>{omitted} weitere nicht gezeigt</li>}
      </ul>
    </> : <p>Frühere Entscheidungen: kein vergleichbarer Fall</p>}
    {reviewed.length > 0 && <p>Deine geprüften Vorlieben: {reviewed.map(key => preferences[key]).join(", ")}</p>}
  </>;
}

/** Context beside a case. It has no action and preselects no answer. */
function Assessment({ value }: { value: Detail | null }) {
  if (value === null) return <p>Für diesen Vorfall sind keine Details freigegeben oder bestätigt.</p>;
  const { coverage = [], evidence } = value;
  return <section>
    <h4>Einschätzung zu diesem Vorfall</h4>
    <Recommendation value={value.candidate} />
    <References title="Stützende Belege" rows={evidence.supporting} />
    <References title="Widersprechende Belege" rows={evidence.contradicting} withheld={evidence.answers_withheld} />
    <p>{coverage.length ? `Aktuelle Lücken: ${reasonText(coverage)}` : "Keine bekannte Lücke in den aktuellen Daten"}</p>
    <PriorDecisions value={value.prior} />
    <p>Frühere Entscheidungen sind nur Kontext. Sie wählen keine Antwort vor.</p>
  </section>;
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
          {row.detail !== undefined && <Assessment value={row.detail} />}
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
