// Projekte und ihr Gedächtnis unter `/projects`.
//
// Ablauf und Regeln: siehe `_components/ProjectsWorkspace.tsx`.
import type { JSX } from "react";

import { ProjectsWorkspace } from "./_components/ProjectsWorkspace";

/**
 * Rendert die Projektansicht.
 *
 * # Returns
 * Die Next.js-Seite für `/projects`.
 */
export default function ProjectsPage(): JSX.Element {
  return (
    <main>
      <ProjectsWorkspace />
    </main>
  );
}
