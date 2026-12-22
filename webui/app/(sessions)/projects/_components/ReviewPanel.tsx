// Die eine offene Vorschau: ganze Wirkung, dann bestätigen oder abbrechen.
//
// Verlangt der Host eine zweite Bestätigung, zeigt die Fläche dieselbe Wirkung
// noch einmal mit einem eigenen Knopf. Sie wird dafür neu aufgebaut und nimmt
// den Fokus auf die Überschrift, damit ein weiterer Tastendruck nicht aus
// Versehen den zweiten Knopf trifft.
import { useEffect, useRef, type JSX } from "react";

import type { ProjectReview } from "@/lib/projects";

import { effectLines } from "./texts";

export interface ReviewPanelProps {
  readonly review: ProjectReview;
  readonly disabled: boolean;
  readonly onConfirm: () => void;
  readonly onCancel: () => void;
}

export function ReviewPanel({
  review,
  disabled,
  onConfirm,
  onCancel,
}: ReviewPanelProps): JSX.Element {
  const heading = useRef<HTMLHeadingElement>(null);
  const second = review.step === "host";

  useEffect(() => {
    heading.current?.focus();
  }, []);

  return (
    <section aria-label="Vorschau" data-testid="project-review">
      <h3 ref={heading} tabIndex={-1}>
        {second ? "Zweite Bestätigung" : "Vorschau"}
      </h3>
      {second ? (
        <p>
          Der Host verlangt für diese Änderung eine zweite Bestätigung. Bisher ist nichts
          geändert.
        </p>
      ) : null}
      <ul>
        {effectLines(review.effect).map((line, index) => (
          // Feste Zeilen ohne eigene Identität; zwei können gleich lauten.
          <li key={index}>
            <bdi>{line}</bdi>
          </li>
        ))}
      </ul>
      <button
        type="button"
        disabled={disabled}
        data-testid={second ? "project-confirm-host" : "project-confirm"}
        onClick={onConfirm}
      >
        {second ? "Endgültig bestätigen" : "Bestätigen"}
      </button>{" "}
      <button type="button" disabled={disabled} data-testid="project-cancel" onClick={onCancel}>
        Abbrechen
      </button>
    </section>
  );
}
