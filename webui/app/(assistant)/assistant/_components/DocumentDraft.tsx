import { useEffect, useRef, useState } from "react";

import { fitDraft, localArtifact, type ArtifactKind, type DraftIssue } from "@/lib/assistantArtifact";

const errors: Record<DraftIssue, string> = {
  unsupported: "Lokale Prüfsummen erfordern eine sichere Verbindung und Web Crypto.",
  size: "Die Datei ist leer oder überschreitet die angezeigte Größe. Wähle eine passende Datei.",
  format: "Für einen Bildverweis sind PNG- oder JPEG-Daten erforderlich.",
  text: "Wähle nicht leeren UTF-8-Text ohne unsichtbare Steuerzeichen oder Byte-Reihenfolgemarke.",
  read: "Die Datei konnte nicht vollständig auf diesem Gerät gelesen werden.",
  control: "Füge Verweise nur in gewöhnliche Nachrichten ohne Befehle und Steuerzeichen ein.",
  message: "Die Nachricht wäre länger als 4096 Bytes. Kürze zuerst deinen Entwurf.",
};

export function DocumentDraft({ text, disabled, insert }: {
  text: string; disabled: boolean; insert: (combined: string) => void;
}) {
  const [kind, setKind] = useState<ArtifactKind>("file");
  const [pending, setPending] = useState(false);
  const [literal, setLiteral] = useState("");
  const [error, setError] = useState<DraftIssue>();
  const sequence = useRef(0);
  const details = useRef<HTMLDetailsElement>(null);

  function reset() {
    sequence.current++;
    setLiteral("");
    setPending(false);
    setError(undefined);
  }
  useEffect(() => () => { sequence.current++; }, []);

  async function choose(file?: File) {
    reset();
    if (!file || disabled) return;
    const generation = sequence.current;
    setPending(true);
    const result = await localArtifact(file, kind);
    if (sequence.current !== generation || document.hidden) return;
    setPending(false);
    if ("issue" in result) setError(result.issue);
    else setLiteral(result.literal);
  }

  const fit = literal ? fitDraft(text, literal) : undefined;
  const issue = error ?? (fit && "issue" in fit ? fit.issue : undefined);
  return <details className="assistant-document" ref={details} onToggle={event => {
    if (!event.currentTarget.open) {
      reset();
      setKind("file");
    }
  }}>
    <summary>Lokales Dokument einfügen</summary>
    <p>Die Auswahl wird auf diesem Gerät verarbeitet. Zu sehen ist die genaue Einfügung vor dem Senden.</p>
    <label>Inhalt der Nachricht
      <select value={kind} disabled={disabled || pending} onChange={event => {
        reset();
        setKind(event.currentTarget.value as ArtifactKind);
      }}>
        <option value="file">Nur Dateiverweis · bis 8 MiB</option>
        <option value="image">Nur Bildverweis · PNG oder JPEG bis 8 MiB</option>
        <option value="text">UTF-8-Text einfügen · bis 2048 Bytes</option>
      </select>
    </label>
    {kind === "text"
      ? <p>Der gesamte Inhalt der gewählten Textdatei wird eingefügt. Wähle nur den Ausschnitt, den du teilen möchtest.</p>
      : <p>Der Verweis enthält die Art, Größe und Prüfsumme. Damit kann eine Person mit derselben Datei den Verweis wiedererkennen.</p>}
    <label>Datei auswählen
      <input type="file" disabled={disabled || pending}
        accept={kind === "image" ? "image/png,image/jpeg" : kind === "text" ? "text/plain,.txt,.md" : undefined}
        onChange={event => {
          const file = event.currentTarget.files?.item(0);
          event.currentTarget.value = "";
          void choose(file ?? undefined);
        }} />
    </label>
    {pending && <p role="status">Prüfsumme wird lokal berechnet …</p>}
    {literal && <pre className="assistant-note-body">{literal}</pre>}
    {issue && <p role="alert">{errors[issue]}</p>}
    <div className="assistant-bar">
      {fit && "text" in fit && <button type="button" disabled={disabled || pending} onClick={() => {
        insert(fit.text);
        reset();
        setKind("file");
        if (details.current) details.current.open = false;
      }}>In Nachricht übernehmen</button>}
      {(pending || literal || error) && <button type="button" onClick={reset}>Auswahl verwerfen</button>}
    </div>
  </details>;
}
