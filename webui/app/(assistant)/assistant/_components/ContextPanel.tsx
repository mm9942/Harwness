import type { SessionContext } from "@/lib/sessionContext";

const labels = ["System", "Instruktionen", "Daten", "Verlauf", "Medien", "Werkzeugschemas"];
function number(value?: bigint | null) {
  return value == null ? "Nicht gemeldet" : value.toLocaleString("de-DE");
}

// Tenths of a percent in bigint arithmetic; null while either side is unknown.
function share(part?: bigint | null, whole?: bigint | null): string | null {
  if (part == null || whole == null || whole === 0n) return null;
  const tenths = part * 1000n / whole;
  if (part > 0n && tenths === 0n) return "unter 0,1 %";
  return (Number(tenths) / 10).toLocaleString("de-DE", { maximumFractionDigits: 1 }) + " %";
}

function Counts({ rows }: { rows: readonly (readonly [string, bigint | null | undefined])[] }) {
  return <dl className="context-counts">{rows.map(([label, amount]) => (
    <div key={label}><dt>{label}</dt><dd>{number(amount)}</dd></div>
  ))}</dl>;
}

export function ContextPanel({ context, busy, onRead }: {
  context?: SessionContext; busy: boolean; onRead: () => void;
}) {
  const round = context?.round;
  const request = round?.request;
  const inspector = request?.inspector;
  const compact = context?.compact;
  const filled = share(round?.used, round?.window);
  const spent = share(inspector?.ceiling?.spent, inspector?.ceiling?.limit);
  return <section className="context-panel" aria-label="Sitzungskontext">
    <h2>Kontext der Sitzung</h2>
    <p>Diese Freigabe zeigt nur Messwerte der laufenden Sitzung. Die Ansicht erlischt nach spätestens 30 Sekunden.</p>
    <button className="primary" disabled={busy} onClick={onRead}>{context ? "Messwerte aktualisieren" : "Messwerte abrufen"}</button>
    {context && <p>Sitzung <bdi>{context.session}</bdi></p>}
    {context && !round && <p>Zurzeit liegen keine Messwerte einer Modellrunde vor.</p>}
    {round && <>
      <h3>Kontextfenster</h3>
      <Counts rows={[
        ["Belegte Tokens", round.used], ["Fenster", round.window], ["Nächste Anfrage, geschätzt", round.next],
        ["Schwelle für Verdichtung", round.threshold], ["Ausgabe reserviert", round.reserve],
        ["Ausgelassene Verlaufseinträge", round.dropped],
      ]} />
      {filled !== null && <p>Das Kontextfenster ist zu {filled} belegt.</p>}
      <p>Die Werte gelten für die letzte Modellrunde. Gesamtsummen der Sitzung sind in dieser Freigabe nicht enthalten.</p>
      {!request && <p>Eine Aufschlüsselung dieser Modellrunde ist nicht verfügbar.</p>}
    </>}
    {request && <>
      <h3>Letzte Modellrunde{inspector && " · " + number(inspector.round)}</h3>
      {inspector && <p>{inspector.mode} · {inspector.role} · Vorab verdichtet {inspector.compacted ? "ja" : "nein"}</p>}
      <Counts rows={[
        ["Eingabe, geschätzt", request.estimated], ["Eingabe, gemeldet", request.measured],
        ["Cache gelesen", request.usage?.cacheRead], ["Cache geschrieben", request.usage?.cacheWrite],
        ["Ausgabe", request.usage?.output], ["Verarbeitung", request.usage?.reasoning],
      ]} />
      {request.residual !== null && <p>Nicht zugeordnete Differenz zwischen Messung und Schätzung
        <strong> {request.residual >= 0n ? "+" : ""}{number(request.residual)} Tokens</strong>.
        Ursache können unterschiedliche Zählweisen, Übertragungsformat oder erneute Eingaben sein.</p>}
      <table>
        <caption>Geschätzte Eingabe nach Quelle</caption>
        <thead><tr><th>Quelle</th><th>Tokens</th><th>Byte</th></tr></thead>
        <tbody>{labels.map((label, index) => <tr key={label}>
          <th scope="row">{label}</th><td>{number(inspector?.estimated[index])}</td><td>{number(request.bytes[index])}</td>
        </tr>)}</tbody>
      </table>
      <p>Zusätzlicher Kompatibilitätskontext außerhalb der Anfrage umfasst {number(request.legacy)} Byte.</p>
      <Counts rows={[
        ["Angebotene Werkzeuge", request.offered], ["Enthaltene Abschnitte", request.included],
        ["Ausgelassene Abschnitte", request.omitted], ["Entfernte Verlaufseinträge", request.dropped],
      ]} />
    </>}
    {inspector && <>
      <h3>Kontextbudget und Auslassungen</h3>
      {inspector.ceiling
        ? <p>{number(inspector.ceiling.spent)} von {number(inspector.ceiling.limit)} Kosteneinheiten verbraucht.
            {spent !== null && <> Das entspricht {spent}.</>}{" "}
            Gewährt wurden {number(inspector.ceiling.granted)}.</p>
        : <p>Keine Budgetgrenze gemeldet.</p>}
      <Counts rows={inspector.omissions} />
      <details>
        <summary>Pseudonyme Kennungen dieser Sitzung</summary>
        <p>Modell <code>{inspector.model ?? "Nicht gemeldet"}</code></p>
        <p>Quellrevision <code>{inspector.revision ?? "Nicht gemeldet"}</code></p>
        <p>Werkzeuge ({inspector.tools.length} von {number(request?.offered)})</p>
        <code>{inspector.tools.join(" · ")}</code>
        <p>Skills ({inspector.skills.length} von {number(inspector.skillCount)})</p>
        <code>{inspector.skills.join(" · ")}</code>
      </details>
    </>}
    {compact && <>
      <h3>Letzte Verdichtung</h3>
      <Counts rows={[
        ["Einträge vorher", compact.before], ["Einträge danach", compact.after],
        ["Tokens vorher", compact.prior], ["Tokens danach", compact.current],
        ["Ausgelassene Ergebnisse", compact.elided],
      ]} />
      <p>{compact.summarized ? "Zusammenfassung erstellt." : "Keine Zusammenfassung erstellt."}</p>
    </>}
  </section>;
}
