import type { JSX } from "react";

/** Wer serverseitige Inhalte lesen kann. Nicht für Gespräche, die nur auf dem Gerät liegen. */
export function ServerVisibilityNote(): JSX.Element {
  return (
    <p style={{ color: "var(--harw-muted)", margin: 0, padding: ".35rem 1rem" }}>
      <small>
        Der Server entschlüsselt, verarbeitet und speichert die Inhalte. Der gewählte Modellanbieter erhält, was an
        das Modell gesendet wird. Onion/TLS schützt nur den Transportweg und verbirgt die Inhalte weder vor dem
        Server noch vor dem Anbieter.
      </small>
    </p>
  );
}
