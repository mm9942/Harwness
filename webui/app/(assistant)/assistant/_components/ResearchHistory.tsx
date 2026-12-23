import { useState, type JSX } from "react";

import type {
  NotebookCommand, RunChange, RunEvidence, RunGap, RunHistory, RunOutcome, RunReport, RunRow,
} from "@/lib/assistantNotebook";

type Invoke = (operation: NotebookCommand) => void;

const changes: Record<RunChange, string> = {
  baseline: "Erste Beobachtung, noch kein Vergleich", no_match: "Suchbegriff nicht gefunden",
  unchanged: "Unverändert", appeared: "Suchbegriff neu aufgetaucht",
  removed: "Suchbegriff nicht mehr vorhanden", changed: "Textstelle geändert",
};
const gaps: Record<RunGap, string> = {
  refused: "Anfrage abgelehnt", redirect: "Die Seite leitet weiter", gone: "Die Seite gibt es nicht mehr",
  unreachable: "Seite nicht erreichbar", timeout: "Keine Antwort in der vorgesehenen Zeit",
  unsupported: "Inhalt wird nicht unterstützt", too_large: "Seite zu groß", stale: "Nicht mehr aktuell",
  untrusted: "Seiteninhalt nicht vertrauenswürdig", interrupted: "Ausführung unterbrochen",
  budget_exhausted: "Anfragekontingent aufgebraucht", pending_domain: "Domain noch nicht freigegeben",
};
const evidence: Record<RunEvidence, string> = {
  available: "Verfügbar", withdrawn: "Zurückgezogen", expired: "Abgelaufen",
};
const unsupported = "Nicht unterstützt";

function name(table: Record<string, string>, key: string) {
  return Object.hasOwn(table, key) ? table[key] : unsupported;
}

function when(value: string) {
  return new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" });
}

// The address comes from a stored measurement. Only a plain web address
// becomes a link.
function link(value: string) {
  try {
    const url = new URL(value);
    return (url.protocol === "https:" || url.protocol === "http:") && !url.username && !url.password;
  } catch {
    return false;
  }
}

function Address({ url }: { url: string }) {
  return link(url)
    ? <a href={url} target="_blank" rel="noopener noreferrer"><bdi>{url}</bdi></a>
    : <bdi>{url}</bdi>;
}

// What was not checked never carries a word about a change.
function Unchecked({ gap }: { gap: RunGap }) {
  return <p role="note"><strong>Nicht geprüft:</strong> {name(gaps, gap)}</p>;
}

function Outcome({ outcome }: { outcome: RunOutcome }): JSX.Element {
  switch (outcome.kind) {
    case "delivered": return <p>Erinnerung zugestellt</p>;
    case "unavailable": return <Unchecked gap={outcome.gap} />;
    case "checked": return <>
      <p>{name(changes, outcome.change)}</p>
      <dl className="assistant-facts">
        <div><dt>Gelesen</dt><dd>{when(outcome.observed_at)}</dd></div>
      </dl>
    </>;
    case "measured": return <>
      <p>{name(changes, outcome.change)}</p>
      <dl className="assistant-facts">
        <div><dt>Adresse</dt><dd><Address url={outcome.url} /></dd></div>
        <div><dt>Gelesen</dt><dd>{when(outcome.observed_at)}</dd></div>
        <div><dt>Verglichen mit</dt><dd>{outcome.compared_with
          ? <bdi>{outcome.compared_with}</bdi> : "Kein früherer Lauf"}</dd></div>
        <div><dt>Prüfsumme</dt><dd><code>{outcome.digest}</code></dd></div>
        <div><dt>Quelle</dt><dd>{name(evidence, outcome.evidence)}</dd></div>
      </dl>
      {outcome.excerpt ? <>
        <p>Zitat von der Seite, ungeprüfter Inhalt:</p>
        <blockquote><bdi>{outcome.excerpt}</bdi></blockquote>
      </> : <p>Kein Auszug vorhanden.</p>}
    </>;
    default: return <p>{unsupported}</p>;
  }
}

function Report({ report }: { report: RunReport }) {
  return <>
    <h5>{report.partial ? "Bericht, unvollständig" : "Bericht"}</h5>
    {!!report.findings.length && <ul>
      {report.findings.map((finding, index) => <li key={index}><bdi>{finding.text}</bdi></li>)}
    </ul>}
    {report.gaps.map((gap, index) => <Unchecked key={index} gap={gap} />)}
    {report.next_step && <p>Vorgeschlagener nächster Schritt: <bdi>{report.next_step}</bdi></p>}
  </>;
}

export function ResearchHistory({ view, busy, pending, invoke }: {
  view: RunHistory; busy: boolean; pending: boolean; invoke: Invoke;
}): JSX.Element {
  // A handle belongs to one row of one page, so another page asks again.
  const [asked, setAsked] = useState<string>();
  const save = (row: RunRow, handle: string) => asked === handle ? <>
    <p role="alert">Ergebnis des Laufs vom {when(row.completed_at)} zum Zeitplan <bdi>{view.schedule}</bdi> als
      neue Notiz speichern?</p>
    {row.outcome.kind === "measured" && <p><bdi>{row.outcome.url}</bdi></p>}
    <div className="assistant-bar">
      <button className="primary" disabled={busy || pending} onClick={() => {
        setAsked(undefined);
        invoke({ op: "save_run", run: handle });
      }}>Jetzt speichern</button>
      <button disabled={busy} onClick={() => setAsked(undefined)}>Abbrechen</button>
    </div>
  </> : <button disabled={busy || pending} onClick={() => setAsked(handle)}>Als Notiz speichern</button>;
  return <>
    <h3>Verlauf von <bdi>{view.schedule}</bdi></h3>
    <p>Alle Zeiten erscheinen in der lokalen Zeitzone dieses Browsers.</p>
    {pending && <p>Prüfe zuerst die offene Nachricht.</p>}
    {!view.rows.length && <p>Kein abgeschlossener Lauf erfasst.</p>}
    {view.rows.map(row => <article key={row.work}>
      <h4>{when(row.completed_at)}</h4>
      <p><small><bdi>{row.work}</bdi>
        {row.due_at !== row.completed_at && " · Geplant für " + when(row.due_at)}</small></p>
      <Outcome outcome={row.outcome} />
      {row.report && <Report report={row.report} />}
      {row.saved_note && <p>Gespeichert als Notiz <bdi>{row.saved_note}</bdi></p>}
      {row.save && save(row, row.save)}
    </article>)}
  </>;
}
