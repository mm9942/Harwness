// Agenten und Jobs eines laufenden Chats — rein lesende Ansicht (Knoten UI-03).
//
// Die Daten kommen vom Sitzungs-Host (`agents.graph`); Baum und Prüfung der
// Antwort stehen in `_lib/buildTree.ts`, der Umgang mit alten und fehlenden
// Antworten in `_lib/agentView.ts`. Es gibt hier keinen Knopf, der etwas
// stoppt.
//
// # Unbekannt ist nicht leer
// Kennt der Host die Jobs oder einen Wert nicht, steht dort „unbekannt", nie
// „Keine" oder 0.
//
// # Angezeigte Werte
// Rollen, Aufgaben, Meilensteine, Modelle und Titel sind angreiferkontrolliert.
// Sie gehen durch [`DataBlock`]; nur eine `<option>` trägt sie als JSX-Text.
"use client";

import { useCallback, useEffect, useId, useRef, useState } from "react";
import type { JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";

import { RouteMissingNotice } from "../../_components/RouteMissingNotice";
import {
  applyAnswer,
  chooseChat,
  EMPTY_VIEW,
  markFailed,
  type AgentView,
  type ShownGraph,
} from "../_lib/agentView";
import type { AgentTreeNode, ChatRow, JobRow } from "../_lib/buildTree";
import { AGENT_TREE_OPERATIONS, fetchAgentTree, resolveAgentTreeRoute } from "../_lib/webRoutes";

/** Abstand der Lesevorgänge, solange die Seite sichtbar ist. */
const REFRESH_MS = 5000;

const UNKNOWN = "unbekannt";

const CHAT_STATES: ReadonlyMap<string, string> = new Map([
  ["idle", "ruht"],
  ["running", "läuft"],
  ["waiting_for_approval", "wartet auf Genehmigung"],
  ["waiting_for_child", "wartet auf Unteragenten"],
  ["queued", "eingereiht"],
  ["interrupted", "unterbrochen"],
  ["failed", "fehlgeschlagen"],
  ["closed", "geschlossen"],
]);

const ACTIVITIES: ReadonlyMap<string, string> = new Map([
  ["working", "arbeitet"],
  ["waiting_on_children", "wartet auf Unteragenten"],
  ["idle", "ruht"],
  ["completed", "fertig"],
  ["failed", "fehlgeschlagen"],
  ["cancelled", "abgebrochen"],
]);

const RUN_KINDS: ReadonlyMap<string, string> = new Map([
  ["foreground", "Vordergrund"],
  ["background", "Hintergrund"],
  ["durable", "dauerhafter Job"],
]);

const JOB_STATES: ReadonlyMap<string, string> = new Map([
  ["queued", "eingereiht"],
  ["running", "läuft"],
  ["blocked", "blockiert"],
  ["succeeded", "erfolgreich"],
  ["failed", "fehlgeschlagen"],
  ["timed_out", "Zeit abgelaufen"],
  ["cancelled", "abgebrochen"],
]);

function word(words: ReadonlyMap<string, string>, value: string): string {
  return words.get(value) ?? UNKNOWN;
}

function Note({ text }: { readonly text: string }): JSX.Element {
  return (
    <div role="note">
      <DataBlock label="Hinweis" value={text} />
    </div>
  );
}

/** Rendert einen Agenten und eingerückt seine Unteragenten. */
function TreeNode({ tree }: { readonly tree: AgentTreeNode }): JSX.Element {
  const { node, children } = tree;
  return (
    <li>
      <DataBlock label="Agent" value={node.role} />
      <DataBlock label="Zustand" value={word(ACTIVITIES, node.activity)} />
      {node.reason !== null ? <DataBlock label="Grund" value={node.reason} /> : null}
      <DataBlock label="Art" value={word(RUN_KINDS, node.kind)} />
      {node.task !== null ? <DataBlock label="Aufgabe" value={node.task} /> : null}
      {node.milestone !== null ? (
        <DataBlock label="Letzter Meilenstein" value={node.milestone} />
      ) : null}
      <DataBlock label="Modell" value={node.model ?? UNKNOWN} />
      <DataBlock label="Gestartet" value={node.startedAt ?? UNKNOWN} />
      <DataBlock label="Tokens" value={node.tokens?.toString() ?? UNKNOWN} />
      <DataBlock label="Werkzeugaufrufe" value={node.toolCalls?.toString() ?? UNKNOWN} />
      <DataBlock label="Kennung" value={node.id} />
      {node.omittedChildren > 0 ? (
        <Note text={`Nicht gezeigte Unteragenten: ${node.omittedChildren}`} />
      ) : null}
      {children.length > 0 ? (
        <ul>
          {children.map((child) => (
            <TreeNode key={child.node.id} tree={child} />
          ))}
        </ul>
      ) : null}
    </li>
  );
}

/** Drei Fälle: Jobs unbekannt, keine Jobs, Liste. */
function Jobs({
  jobs,
  truncated,
}: {
  readonly jobs: readonly JobRow[] | null;
  readonly truncated: boolean;
}): JSX.Element {
  return (
    <section aria-label="Jobs">
      <h3>Jobs</h3>
      {jobs === null ? (
        <p role="note" data-testid="agent-jobs-unknown">
          Jobs unbekannt: Der Host meldet die Jobs dieses Chats nicht.
        </p>
      ) : jobs.length === 0 ? (
        <p data-testid="agent-jobs-none">Keine Jobs</p>
      ) : (
        <ul>
          {jobs.map((job) => (
            <li key={job.workId}>
              <DataBlock label="Job" value={job.title} />
              <DataBlock label="Zustand" value={word(JOB_STATES, job.state)} />
              <DataBlock label="Art" value={job.kind} />
              {job.summary !== null ? <DataBlock label="Ergebnis" value={job.summary} /> : null}
              <DataBlock label="Kennung" value={job.workId} />
            </li>
          ))}
        </ul>
      )}
      {truncated ? <Note text="Es gibt möglicherweise weitere Jobs." /> : null}
    </section>
  );
}

function Graph({ graph }: { readonly graph: ShownGraph }): JSX.Element {
  const { content } = graph;
  return (
    <>
      <DataBlock label="Zuletzt gelesen" value={graph.checkedAt} />
      <section aria-label="Agenten">
        <h3>Agenten</h3>
        <ul>
          <TreeNode tree={content.root} />
        </ul>
        {content.truncated || content.omitted > 0 ? (
          <Note text={`Der Baum ist gekürzt. Nicht gezeigte Agenten: ${content.omitted}`} />
        ) : null}
      </section>
      {content.orphans.length > 0 || content.orphansOmitted > 0 ? (
        <section aria-label="Agenten ohne bekannten übergeordneten Agenten">
          <h3>Agenten ohne bekannten übergeordneten Agenten</h3>
          <ul>
            {content.orphans.map((orphan) => (
              <TreeNode key={orphan.node.id} tree={orphan} />
            ))}
          </ul>
          {content.orphansOmitted > 0 ? (
            <Note text={`Nicht gezeigte Agenten dieser Gruppe: ${content.orphansOmitted}`} />
          ) : null}
        </section>
      ) : null}
      <Jobs jobs={content.jobs} truncated={content.jobsTruncated} />
    </>
  );
}

function ChatSelect({
  chats,
  session,
  onChoose,
}: {
  readonly chats: readonly ChatRow[];
  readonly session: string;
  readonly onChoose: (session: string) => void;
}): JSX.Element {
  const id = useId();
  return (
    <>
      <label htmlFor={id}>Chat</label>
      <select id={id} value={session} onChange={(event) => onChoose(event.target.value)}>
        {chats.some((chat) => chat.id === session) ? null : (
          <option value={session}>{`${session} (nicht in der Liste)`}</option>
        )}
        {chats.map((chat) => (
          <option key={chat.id} value={chat.id}>
            {`${chat.title ?? chat.id} — ${word(CHAT_STATES, chat.state)}`}
          </option>
        ))}
      </select>
    </>
  );
}

/** Sagt, ob der letzte Lesevorgang gelang und was davor schon da war. */
function ReadProblem({ view }: { readonly view: AgentView }): JSX.Element | null {
  if (view.problem === null) {
    return null;
  }
  return (
    <div role="alert" data-testid="agent-read-problem">
      <DataBlock
        label={view.graph === null ? "Nicht gelesen" : "Möglicherweise veraltet"}
        value={view.problem}
      />
    </div>
  );
}

/**
 * Zeigt Agenten und Jobs eines laufenden Chats und liest sie regelmäßig neu.
 *
 * # Description
 * Liest beim Öffnen und danach alle fünf Sekunden, solange die Seite sichtbar
 * ist, nie zwei Mal zugleich. Ohne Auswahl gilt der erste Chat der Liste. Eine
 * Antwort zu einem inzwischen abgewählten Chat wird verworfen. Zeigt
 * [`RouteMissingNotice`], solange der Server die Operation nicht kennt.
 *
 * # Returns
 * Das gerenderte Fragment.
 */
export function AgentTree(): JSX.Element {
  const available = resolveAgentTreeRoute() !== undefined;
  const [view, setView] = useState<AgentView>(EMPTY_VIEW);
  // Der Lesevorgang vergleicht mit dem neuesten Stand, nicht mit dem seines Starts.
  const latest = useRef<AgentView>(EMPTY_VIEW);
  const mounted = useRef(false);
  const reading = useRef(false);

  const show = useCallback((next: AgentView): void => {
    latest.current = next;
    setView(next);
  }, []);

  const read = useCallback(async (): Promise<void> => {
    if (reading.current) {
      return;
    }
    reading.current = true;
    try {
      for (;;) {
        const asked = latest.current;
        const { session, sessionLost, graph } = asked;
        let next: AgentView;
        try {
          const result =
            session === null || sessionLost
              ? await fetchAgentTree()
              : await fetchAgentTree(session, graph?.revision);
          if (result === undefined) {
            return;
          }
          next = applyAnswer(asked, result);
        } catch {
          next = markFailed(asked, "Der Server ist nicht erreichbar.");
        }
        if (!mounted.current) {
          return;
        }
        // Inzwischen wurde ein Chat gewählt: diese Antwort gilt nicht mehr.
        if (latest.current !== asked) {
          continue;
        }
        show(next);
        // Die erste Liste hat einen Chat gewählt; ihn gleich lesen.
        if (next.session === null || next.session === session) {
          return;
        }
      }
    } finally {
      reading.current = false;
    }
  }, [show]);

  useEffect(() => {
    if (!available) {
      return;
    }
    mounted.current = true;
    const refresh = (): void => {
      if (document.visibilityState === "visible") {
        void read();
      }
    };
    refresh();
    const timer = window.setInterval(refresh, REFRESH_MS);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      mounted.current = false;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [available, read]);

  const choose = (session: string): void => {
    show(chooseChat(latest.current, session));
    void read();
  };

  return (
    <section className="harw-agent-tree" aria-label="Agentenbaum">
      <h2>Agenten und Jobs</h2>
      {available ? null : <RouteMissingNotice operation={AGENT_TREE_OPERATIONS.agentTree} />}
      {available && view.host === null && view.problem === null ? (
        <p role="status">Wird geladen</p>
      ) : null}
      <ReadProblem view={view} />
      {view.host === "no_host" ? (
        <p role="status" data-testid="agent-no-host">
          Es läuft kein Sitzungs-Host. Agenten und Jobs laufender Chats sind deshalb nicht bekannt.
        </p>
      ) : null}
      {(view.host === "running" || view.host === "unsupported") && view.session === null ? (
        <p role="status" data-testid="agent-no-chats">
          Der Sitzungs-Host hat keine Chats.
        </p>
      ) : null}
      {view.session !== null ? (
        <ChatSelect chats={view.chats} session={view.session} onChoose={choose} />
      ) : null}
      {view.chatsTruncated ? <Note text="Es gibt weitere Chats, die hier nicht stehen." /> : null}
      {view.host === "unsupported" ? (
        <p role="status" data-testid="agent-unsupported">
          Der laufende Sitzungs-Host bietet Agenten und Jobs eines Chats nicht an.
        </p>
      ) : null}
      {view.graph !== null ? (
        <Graph graph={view.graph} />
      ) : view.host === "running" && view.session !== null && view.problem === null ? (
        <p role="status">Wird geladen</p>
      ) : null}
    </section>
  );
}
