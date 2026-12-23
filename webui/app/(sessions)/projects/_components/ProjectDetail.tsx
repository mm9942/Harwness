// Ein geöffnetes Projekt. Der Zustand entscheidet, was es hier gibt: ein
// normales Projekt hat keine Schalter und keinen Weg zu einem eigenen
// Gedächtnis.
import { useState, type JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";
import type { FolderDecision, MemorySource, PreviewRequest, Project } from "@/lib/projects";

import { MemorySettings } from "./MemorySettings";
import { DECISION_TEXTS, DELETE_CHATS, DELETE_EFFECT, STATE_TEXTS } from "./texts";

export interface ProjectDetailProps {
  readonly project: Project;
  readonly sources: readonly MemorySource[] | null;
  readonly disabled: boolean;
  readonly onPreview: (request: PreviewRequest) => void;
}

const DECISIONS: readonly FolderDecision[] = ["moved", "part_of", "separate"];

export function ProjectDetail(props: ProjectDetailProps): JSX.Element {
  const { project, disabled, onPreview } = props;
  // Ein normales Projekt hat keine Schalter; sonst heißt `null` „unbekannt".
  const unknown = project.state !== "ordinary" && project.settings === null;
  const editable = project.state === "ordinary" || project.state === "isolated";
  return (
    <section aria-label="Projekt">
      <h3>Gedächtnis dieses Projekts</h3>
      <DataBlock label="Projekt" value={project.label} />
      <p data-testid="project-state">{STATE_TEXTS[project.state]}</p>
      {unknown ? <p>Einstellungen nicht bekannt</p> : null}
      {editable && !unknown ? <MemorySettings {...props} /> : null}
      {project.state === "locked" ? (
        <Relink project={project} disabled={disabled} onPreview={onPreview} />
      ) : null}
      {project.state === "isolated" ? (
        <DeleteMemory project={project} disabled={disabled} onPreview={onPreview} />
      ) : null}
    </section>
  );
}

type PartProps = Omit<ProjectDetailProps, "sources">;

/** Welche Antwort passt, weiß nur der Host; eine falsche lehnt er ab. */
function Relink({ project, disabled, onPreview }: PartProps): JSX.Element {
  if (!project.registered) {
    return <p>Das lässt sich nur auf dem Rechner lösen: harw project memory show</p>;
  }
  return (
    <fieldset disabled={disabled}>
      <legend>Was ist mit dem Ordner?</legend>
      {DECISIONS.map((decision) => (
        <p key={decision}>
          <button
            type="button"
            data-testid={`project-relink-${decision}`}
            onClick={() =>
              onPreview({
                action: "preview_relink",
                project: project.key,
                revision: project.revision,
                decision,
              })
            }
          >
            {DECISION_TEXTS[decision]}
          </button>
        </p>
      ))}
    </fieldset>
  );
}

/** Der Name geht genau so hinaus, wie er getippt ist; der Host vergleicht. */
function DeleteMemory({ project, disabled, onPreview }: PartProps): JSX.Element {
  const [name, setName] = useState("");
  const [deleteChats, setDeleteChats] = useState(false);
  return (
    <form
      aria-label="Gedächtnis löschen"
      onSubmit={(event) => {
        event.preventDefault();
        onPreview({
          action: "preview_delete",
          project: project.key,
          revision: project.revision,
          name,
          delete_chats: deleteChats,
        });
      }}
    >
      <fieldset disabled={disabled}>
        <legend>Gedächtnis löschen</legend>
        <p>{DELETE_EFFECT}</p>
        <p>
          <label>
            Zum Löschen den Namen des Projekts genau eingeben.{" "}
            <input
              type="text"
              name="delete-name"
              value={name}
              autoComplete="off"
              onChange={(event) => setName(event.target.value)}
            />
          </label>
        </p>
        <p>
          <label>
            <input
              type="checkbox"
              name="delete-chats"
              checked={deleteChats}
              onChange={(event) => setDeleteChats(event.target.checked)}
            />{" "}
            {DELETE_CHATS}
          </label>
        </p>
        <button type="submit" disabled={name === ""}>
          Löschen prüfen
        </button>
      </fieldset>
    </form>
  );
}
