// Liste der Projekte des Hosts. Das Öffnen liest nur.
import type { JSX } from "react";

import type { ProjectRow } from "@/lib/projects";

import { STATE_TEXTS } from "./texts";

export interface ProjectListProps {
  readonly projects: readonly ProjectRow[];
  readonly truncated: boolean;
  /** Schlüssel des geöffneten Projekts. */
  readonly current: string | undefined;
  readonly disabled: boolean;
  readonly onOpen: (key: string) => void;
}

export function ProjectList({
  projects,
  truncated,
  current,
  disabled,
  onOpen,
}: ProjectListProps): JSX.Element {
  return (
    <section aria-label="Projektliste">
      {projects.length === 0 ? <p>Der Host nennt kein Projekt.</p> : null}
      <ul>
        {projects.map((project) => (
          <li key={project.key}>
            <button
              type="button"
              disabled={disabled}
              aria-current={project.key === current ? "true" : undefined}
              onClick={() => onOpen(project.key)}
            >
              <bdi>{project.label}</bdi>
            </button>
            {project.pathHint !== null ? <span> · <bdi>{project.pathHint}</bdi></span> : null}
            <span> · Chats: {project.chats}</span>
            <span> · Zuletzt: {project.lastActivity}</span>
            {project.memory !== null ? <strong> · {STATE_TEXTS[project.memory]}</strong> : null}
          </li>
        ))}
      </ul>
      {truncated ? <p>Es gibt weitere Projekte, die hier nicht stehen.</p> : null}
    </section>
  );
}
