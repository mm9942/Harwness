// Neues Projekt. Nur hier lässt sich ein eigenes Gedächtnis wählen.
//
// Der Knopf erzeugt nur eine Vorschau. Zurück zum normalen Gedächtnis löscht
// die Schalter, damit keine alte Wahl unbemerkt wieder auftaucht.
import { useState, type JSX } from "react";

import type { IsolatedMemory, PreviewRequest } from "@/lib/projects";

import { CHOICE_HINT, NORMAL_MEMORY, OWN_MEMORY, SWITCH_TEXTS, UPDATE_SERVICES } from "./texts";

const ALL_OFF: IsolatedMemory = { read_general: false, read_projects: false, released: false };
const CHOICES = ["read_general", "read_projects", "released"] as const;

export interface CreateFormProps {
  readonly disabled: boolean;
  readonly onPreview: (request: PreviewRequest) => void;
}

export function CreateForm({ disabled, onPreview }: CreateFormProps): JSX.Element {
  const [name, setName] = useState("");
  /** `null`: normales Gedächtnis. */
  const [isolated, setIsolated] = useState<IsolatedMemory | null>(null);

  return (
    <form
      aria-label="Neues Projekt"
      onSubmit={(event) => {
        event.preventDefault();
        onPreview({
          action: "preview_create",
          name: name.trim(),
          ...(isolated === null ? {} : { isolated }),
        });
      }}
    >
      <h3>Neues Projekt</h3>
      <fieldset disabled={disabled}>
        <legend>Gedächtnis dieses Projekts</legend>
        <p>
          <label>
            Name des Projekts{" "}
            <input
              type="text"
              value={name}
              autoComplete="off"
              onChange={(event) => setName(event.target.value)}
            />
          </label>
        </p>
        <p>
          <label>
            <input
              type="radio"
              name="project-memory"
              value="normal"
              checked={isolated === null}
              onChange={() => setIsolated(null)}
            />{" "}
            {NORMAL_MEMORY}
          </label>
        </p>
        <p>
          <label>
            <input
              type="radio"
              name="project-memory"
              value="isolated"
              checked={isolated !== null}
              onChange={() => setIsolated(ALL_OFF)}
            />{" "}
            {OWN_MEMORY}
          </label>
        </p>
        {isolated !== null ? (
          <>
            {CHOICES.map((choice) => (
              <p key={choice}>
                <label>
                  <input
                    type="checkbox"
                    name={choice}
                    checked={isolated[choice]}
                    onChange={(event) =>
                      setIsolated({ ...isolated, [choice]: event.target.checked })
                    }
                  />{" "}
                  {SWITCH_TEXTS[choice]}
                </label>
              </p>
            ))}
            <p>{UPDATE_SERVICES}</p>
          </>
        ) : null}
        <p>{CHOICE_HINT}</p>
        <button type="submit" disabled={name.trim() === ""}>
          Anlegen prüfen
        </button>
      </fieldset>
    </form>
  );
}
