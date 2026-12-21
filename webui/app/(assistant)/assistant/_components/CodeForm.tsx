import { useRef, type JSX } from "react";

import { isToken } from "@/lib/assistant";

export function CodeForm({
  review, host, onCode, disabled, label,
}: {
  review?: string;
  host?: string;
  onCode: (code: string) => void;
  disabled: boolean;
  label: string;
}): JSX.Element {
  const input = useRef<HTMLInputElement>(null);
  const alias = host && /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,80}$/.test(host) ? host : "<Alias>";
  const origin = review && typeof window !== "undefined" ? window.location.origin : "<HTTPS-Ursprung>";
  return (
    <form method="post" autoComplete="off" className="assistant-code" onSubmit={event => {
      event.preventDefault();
      const code = input.current?.value.trim();
      if (disabled || !isToken(code)) return;
      if (input.current) input.current.value = "";
      onCode(code);
    }}>
      <p>{review
        ? "Prüfe die Zusammenfassung auf dem eingerichteten Gerät und bestätige genau diese Änderung."
        : "Erzeuge auf dem eingerichteten Gerät einen Einmalcode für diese HTTPS-Adresse."}</p>
      <code>harw uia web-login --host {alias} --origin {origin}{review && <> --step-up {review}</>}</code>
      <label>
        {review ? "Bestätigungscode" : "Einmalcode"}
        <input ref={input} type="password" autoComplete="off" spellCheck={false}
          required disabled={disabled} pattern="[a-f0-9]{64}" minLength={64} maxLength={64} />
      </label>
      <button type="submit" className="primary" disabled={disabled}>{label}</button>
    </form>
  );
}
