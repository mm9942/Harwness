// Eingabefeld für neue Chat-Nachrichten (Knoten UI-02).
import { useRef, useState, type FormEvent, type JSX, type ReactNode } from "react";

export interface ChatComposerProps {
  readonly onSubmit: (text: string) => void;
  readonly disabled: boolean;
  readonly pending: boolean;
  readonly byteLimit?: number;
  /** A local editor extension may insert a reviewed literal. It receives
   * no submit callback or transport. */
  readonly draftTool?: (props: {
    text: string; disabled: boolean; insert: (combined: string) => void;
  }) => ReactNode;
}

/**
 * Formular zum Verfassen und Absenden einer Chat-Nachricht.
 *
 * # Description
 * Hält den Eingabetext lokal (`useState`) und ruft `onSubmit` mit dem
 * getrimmten Text auf. Bei einer wörtlichen Einfügung bleiben auch
 * führende und abschließende Leerzeichen im Entwurf. Die
 * Netzwerk-/Routen-Entscheidung trifft der Aufrufer (`ChatView`), damit
 * dieses Formular unabhängig von `WEB_ROUTES` testbar bleibt.
 *
 * # Arguments
 * - `onSubmit` (`(text: string) => void`): Rückruf mit dem eingegebenen Text.
 * - `disabled` (`boolean`): deaktiviert das Formular vollständig, z. B. wenn
 *   keine Sende-Route existiert.
 * - `pending` (`boolean`): zeigt an, dass eine vorherige Sendung noch läuft.
 *
 * # Returns
 * Ein `<form>` mit Textfeld und Sende-Schaltfläche.
 */
export function ChatComposer({ onSubmit, disabled, pending, byteLimit, draftTool }: ChatComposerProps): JSX.Element {
  const [text, setText] = useState("");
  const [literal, setLiteral] = useState(false);
  const input = useRef<HTMLTextAreaElement>(null);
  const message = literal ? text : text.trim();
  const tooLong = byteLimit !== undefined && new TextEncoder().encode(message).length > byteLimit;

  function handleSubmit(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    if (disabled || pending || tooLong || !message.trim()) {
      return;
    }
    onSubmit(message);
    setText("");
    setLiteral(false);
  }

  return <>
    {draftTool?.({ text, disabled: disabled || pending, insert: combined => {
      if (disabled || pending) return;
      setLiteral(true);
      setText(combined);
      input.current?.focus();
    } })}
    <form className="harw-chat-composer" onSubmit={handleSubmit} data-testid="chat-composer">
      <label htmlFor="harw-chat-input" className="harw-chat-composer-label">
        Nachricht
      </label>
      <textarea
        id="harw-chat-input"
        ref={input}
        value={text}
        spellCheck={draftTool ? false : undefined}
        disabled={disabled || pending}
        onChange={event => {
          const value = event.currentTarget.value;
          setText(value);
          if (!value) setLiteral(false);
        }}
        rows={literal ? 9 : 3}
        autoComplete="off"
      />
      {literal && <small>Prüfe den vollständigen Entwurf. Die Prüfsumme bezieht sich auf die ursprünglich ausgewählte Datei.</small>}
      {tooLong && <span role="alert">Kürze die Nachricht auf höchstens {byteLimit} Bytes.</span>}
      <button type="submit" disabled={disabled || pending || tooLong || text.trim().length === 0}>
        {pending ? "Wird gesendet…" : "Senden"}
      </button>
    </form>
  </>;
}
