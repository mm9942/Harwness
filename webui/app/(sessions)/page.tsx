// Sitzungsliste — Einstiegsseite der Routen-Gruppe (Knoten UI-03).
//
// Rein lesend: siehe `_components/SessionList.tsx`-Kopf für die Begründung.
import Link from "next/link";
import type { JSX } from "react";

import { PersonalUiaLink } from "@/components/ui/PersonalUiaLink";

import { ProjectsLink } from "./_components/ProjectsLink";
import { SessionList } from "./_components/SessionList";

/**
 * Rendert die Sitzungslisten-Ansicht.
 *
 * # Returns
 * Die Next.js-Seite für `app/(sessions)`.
 */
export default function SessionsPage(): JSX.Element {
  return (
    <main>
      <nav aria-label="Arbeitsbereiche">
        <ul>
          <li><PersonalUiaLink /></li>
          <li><Link href="/plan">Plan und Ziel</Link></li>
          <ProjectsLink />
        </ul>
      </nav>
      <SessionList />
    </main>
  );
}
