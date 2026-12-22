// Navigationseintrag zu den Projekten.
//
// Erscheint nur, wenn der laufende Sitzungs-Host Projekte mit eigenem
// Gedächtnis anbietet. Ohne sichere Antwort bleibt die Navigation, wie sie
// ist: kein Eintrag und kein Fehlertext.
"use client";

import Link from "next/link";
import { useEffect, useState, type JSX } from "react";

import { callProjects } from "@/lib/projects";

/**
 * Listeneintrag „Projekte" für die Navigation.
 *
 * # Returns
 * Ein `<li>` mit dem Link oder `null`.
 */
export function ProjectsLink(): JSX.Element | null {
  const [offered, setOffered] = useState(false);

  useEffect(() => {
    let cancelled = false;
    void callProjects({ action: "support" }).then((reply) => {
      if (!cancelled) {
        setOffered(reply.state === "ok");
      }
    });
    return () => {
      cancelled = true;
    };
  }, []);

  if (!offered) {
    return null;
  }
  return (
    <li>
      <Link href="/projects" prefetch={false}>Projekte</Link>
    </li>
  );
}
