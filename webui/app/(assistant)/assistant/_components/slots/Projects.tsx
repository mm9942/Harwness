import { useState, type JSX } from "react";

import { isProjectThread, type Project, type Projects, type ProjectState } from "@/lib/assistant";
import type { Slot, SlotProps } from "./slot";

// Projects with their own memory. The bridge keeps every revision and the way
// back. Labels are foreign text and only ever rendered as text. The web never
// creates a project and changes no setting of one.

const states: Record<ProjectState, string> = {
  isolated: "Eigenes Gedächtnis",
  locked: "Gesperrt",
  deleting: "Wird gelöscht",
  deleted: "Gedächtnis gelöscht",
  unavailable: "Gerade nicht prüfbar",
  unknown: "Zustand unbekannt",
};
const outcomes: Record<string, string> = {
  opened: "Das Projekt ist geöffnet.",
  started: "Das Projekt beginnt mit leerem Gedächtnis und ist geöffnet.",
  started_closed: "Das leere Gedächtnis ist angelegt. Öffne jetzt das Projekt.",
  not_opened: "Das Projekt wurde nicht geöffnet. Du kannst es erneut versuchen.",
  closed: "Das Projekt ist gerade nicht verfügbar. Du bist wieder im vorherigen Gespräch.",
  gone: "Dieses Projekt gibt es hier nicht mehr.",
  locked: "Das Projekt ist gesperrt. Entscheide im Terminal oder auf dem Telefon, wie es weitergeht.",
  deleting: "Das Gedächtnis dieses Projekts wird gerade gelöscht.",
  deleted: "Das Gedächtnis dieses Projekts ist gelöscht.",
  unusable: "Das Gedächtnis dieses Projekts ist gerade nicht nutzbar.",
  too_many: "Es gibt zu viele Projekte für diese Liste.",
  changed: "Das Projekt hat sich geändert. Es wurde nichts begonnen. Prüfe die Liste.",
  protected: "Dieses Gerät darf Projekte nur ansehen. Es wurde nichts geändert.",
  uncertain: "Der Beginn mit leerem Gedächtnis ist nicht bestätigt. Prüfe die Liste. Er wird nicht erneut gesendet.",
  acknowledged: "Der Beleg ist entfernt.",
  unavailable: "Die Liste der Projekte ist gerade nicht erreichbar.",
};

function badges({ state, settings }: Project): string {
  return [states[state], ...(settings?.read_general ? ["Liest: Allgemeines Wissen"] : []),
    ...(settings?.read_projects ? ["Liest: Andere Projekte"] : [])].join(" · ");
}

function ProjectList({ projects, thread, busy, send, onOpen }: {
  projects: Projects; thread: string | null; busy: boolean; send: (operation: unknown) => void; onOpen: (project: string) => void;
}): JSX.Element {
  // The deleted memory that the owner is asked about.
  const [asked, setAsked] = useState<string>();
  const { rows, writable, orphaned } = projects;
  return <div role="group" aria-label="Projekte" style={{ flexBasis: "100%" }}>
    {rows === null && <p>Die Projekte sind gerade nicht lesbar.</p>}
    {rows?.length === 0 && <p>Hier gibt es noch kein isoliertes Projekt: Was die UIA in einem solchen Projekt lernt, bleibt nur dort.</p>}
    {!!rows?.length && <ul>
      {rows.map(row => <li key={row.project}>
        <bdi>{row.label}</bdi> · {states[row.state]}{row.thread === thread && " · Geöffnet"}{row.pending && " · Empfang offen"}
        <div className="assistant-bar">
          {writable && row.state === "isolated" && row.thread !== thread
            && <button disabled={busy} onClick={() => onOpen(row.project)}>Öffnen</button>}
          {row.state === "deleted" && row.thread !== thread
            && <button disabled={busy} onClick={() => onOpen(row.project)}>Lesen</button>}
          {writable && row.state === "deleted" && asked !== row.project
            && <button disabled={busy} onClick={() => setAsked(row.project)}>Mit leerem Gedächtnis beginnen</button>}
          {row.pending && row.thread !== thread
            && <button disabled={busy} onClick={() => send({ op: "acknowledge", project: row.project })}>Beleg entfernen</button>}
        </div>
        {writable && row.state === "deleted" && asked === row.project && <div role="group" aria-label="Beginn bestätigen">
          <p>„<bdi>{row.label}</bdi>“ mit leerem Gedächtnis beginnen? Das gelöschte Gedächtnis kommt nicht zurück, und
            der Zugriff auf anderes Wissen ist danach ausgeschaltet. Erhaltene Nachrichten bleiben lesbar, die UIA nutzt
            sie aber nicht mehr.</p>
          <div className="assistant-bar">
            <button disabled={busy} onClick={() => {
              setAsked(undefined);
              send({ op: "start_empty", project: row.project });
            }}>Beginnen</button>
            <button disabled={busy} onClick={() => setAsked(undefined)}>Abbrechen</button>
          </div>
        </div>}
      </li>)}
    </ul>}
    {orphaned && <div>
      <p>In einem Projekt, das nicht mehr in der Liste steht, ist noch ein Empfang offen.</p>
      <button disabled={busy} onClick={() => send({ op: "acknowledge", project: null })}>Beleg entfernen</button>
    </div>}
    {!writable && <p>Dieses Gerät darf Projekte nur ansehen.</p>}
    <p>Neue Projekte legst du im Terminal oder auf dem Telefon an. Dort änderst du auch die Einstellungen eines Projekts.</p>
  </div>;
}

function ProjectBar({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const [open, setOpen] = useState(false);
  const { projects } = state;
  const thread = state.threads?.current ?? null;
  const inside = isProjectThread(thread);
  if (!inside && !projects?.known) return null;
  const row = projects?.rows?.find(row => row.thread === thread);
  const outcome = projects?.outcome;
  const send = (operation: unknown) => void run({ action: "domain", domain: "projects", operation });
  return <>
    {inside && <>
      <strong>{row ? <bdi>{row.label}</bdi> : "Unbekanntes Projekt"}</strong>
      {row && <small>{badges(row)}</small>}
      <button disabled={busy} onClick={() => {
        setOpen(false);
        send({ op: "leave" });
      }}>Projekt verlassen</button>
    </>}
    <button disabled={busy} aria-expanded={open} onClick={() => {
      setOpen(!open);
      if (!open) send({ op: "list" });
    }}>Projekte</button>
    {outcome && <span role="status">{Object.hasOwn(outcomes, outcome) ? outcomes[outcome]
      : "Der Server hat eine unbekannte Antwort gegeben. Prüfe die Liste."}</span>}
    {inside && <small>Dateien, Notizen, Erinnerungen und Einträge aus der Verwaltung: Das ist in einem Projekt mit
      eigenem Gedächtnis noch nicht verfügbar. Nutze die allgemeine Unterhaltung.</small>}
    {inside && session.pending && <div role="group" aria-label="Offener Empfang">
      <p>Der Server kann den Empfang in diesem Gespräch nicht bestätigen. Prüfe den Verlauf.</p>
      {row && <button disabled={busy} onClick={() => send({ op: "acknowledge", project: row.project })}>Beleg entfernen</button>}
    </div>}
    {open && projects?.known && <ProjectList projects={projects} thread={thread} busy={busy} send={send} onOpen={project => {
      setOpen(false);
      send({ op: "open", project });
    }} />}
  </>;
}

export const projects: Slot = { header: ProjectBar };
