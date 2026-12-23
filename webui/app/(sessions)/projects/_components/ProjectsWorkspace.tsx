// Projekte und ihr Gedächtnis: Liste, Anlegen, Einstellungen, Freigabe,
// Neuverbinden und Löschen.
//
// # Regeln
// - Beim Öffnen wird nur gelesen. Jede andere Anfrage braucht einen Klick; es
//   gibt keinen Timer und keine Wiederholung.
// - Ein Klick auf eine Änderung erzeugt nur eine Vorschau. Erst „Bestätigen"
//   sendet, und eine Nachfrage des Hosts braucht ihren eigenen Klick.
// - Nach einem unbekannten Ergebnis oder einem überholten Stand gibt es nur
//   noch „Aktuellen Stand lesen".
// - Ein normales Projekt bietet nie an, es umzustellen.
"use client";

import { useCallback, useEffect, useRef, useState, type JSX } from "react";

import {
  callProjects,
  type ChangeKind,
  type MemorySource,
  type PreviewRequest,
  type Project,
  type ProjectReply,
  type ProjectReview,
  type ProjectRow,
} from "@/lib/projects";

import { CreateForm } from "./CreateForm";
import { ProjectDetail } from "./ProjectDetail";
import { ProjectList } from "./ProjectList";
import { ReviewPanel } from "./ReviewPanel";
import { READ_AGAIN, changeText, isStale, readText, refusalText } from "./texts";

interface Listed {
  readonly projects: readonly ProjectRow[];
  readonly truncated: boolean;
}

interface Opened {
  readonly project: Project;
  readonly sources: readonly MemorySource[] | null;
}

export function ProjectsWorkspace(): JSX.Element {
  const [listed, setListed] = useState<Listed>();
  const [opened, setOpened] = useState<Opened>();
  const [review, setReview] = useState<ProjectReview>();
  /** Ergebnis der letzten Änderung. */
  const [result, setResult] = useState<readonly string[]>([]);
  /** Warum das letzte Lesen misslang. */
  const [problem, setProblem] = useState<string>();
  const [unsupported, setUnsupported] = useState(false);
  /** Der gezeigte Stand gilt nicht mehr, bis neu gelesen ist. */
  const [stale, setStale] = useState(false);
  const [busy, setBusy] = useState(true);
  const mounted = useRef(false);
  const running = useRef(false);

  /** Höchstens eine Anfrage zugleich, auch bei einem Doppelklick. */
  const run = useCallback(async (work: () => Promise<void>) => {
    if (running.current) {
      return;
    }
    running.current = true;
    setBusy(true);
    try {
      await work();
    } finally {
      running.current = false;
      if (mounted.current) {
        setBusy(false);
      }
    }
  }, []);

  const showProject = useCallback((reply: ProjectReply): boolean => {
    if (reply.state !== "project") {
      setOpened(undefined);
      setProblem(readText(reply.state));
      return false;
    }
    setOpened({ project: reply.project, sources: reply.sources });
    return true;
  }, []);

  /**
   * Liest Liste und Projekt neu. Nur ein ganzer Erfolg ist `true` und hebt
   * `stale` auf.
   */
  const read = useCallback(
    async (key: string | undefined): Promise<boolean> => {
      setProblem(undefined);
      const list = await callProjects({ action: "list" });
      if (!mounted.current) {
        return false;
      }
      setUnsupported(list.state === "unsupported");
      if (list.state !== "projects") {
        setProblem(readText(list.state));
        return false;
      }
      setListed({ projects: list.projects, truncated: list.truncated });
      if (key !== undefined) {
        const project = await callProjects({ action: "open", project: key });
        if (!mounted.current) {
          return false;
        }
        // Ein Projekt, das es nicht mehr gibt, ist auch ein gelesener Stand.
        if (!showProject(project) && project.state !== "not_found") {
          return false;
        }
      }
      setStale(false);
      return true;
    },
    [showProject],
  );

  useEffect(() => {
    mounted.current = true;
    void run(async () => {
      await read(undefined);
    });
    return () => {
      mounted.current = false;
    };
  }, [run, read]);

  const open = (key: string) =>
    run(async () => {
      setResult([]);
      setProblem(undefined);
      const reply = await callProjects({ action: "open", project: key });
      if (mounted.current) {
        showProject(reply);
      }
    });

  const readAgain = () =>
    run(async () => {
      // Danach zeigt der gelesene Stand, was gilt.
      if (await read(opened?.project.key)) {
        setResult([]);
      }
    });

  const preview = (request: PreviewRequest) =>
    run(async () => {
      setResult([]);
      const reply = await callProjects(request);
      if (!mounted.current) {
        return;
      }
      if (reply.state === "review") {
        setReview(reply);
        return;
      }
      const kind = request.action.slice("preview_".length) as ChangeKind;
      settle(reply, kind, request.action === "preview_delete" && request.delete_chats);
    });

  /** Zeigt ein Ergebnis ohne neue Vorschau. */
  function settle(reply: ProjectReply, kind: ChangeKind, deleteChats: boolean): void {
    switch (reply.state) {
      case "refused":
        setResult(refusalText(reply.reason, reply.existing));
        return;
      case "ok":
      case "projects":
      case "project":
      case "review":
      case "done":
        return;
      default:
        setResult(changeText(reply.state, kind, deleteChats));
        if (isStale(reply.state)) {
          setStale(true);
        }
    }
  }

  const confirm = (confirmed: ProjectReview) =>
    run(async () => {
      const reply = await callProjects({ action: "confirm", review: confirmed.review });
      if (!mounted.current) {
        return;
      }
      if (reply.state === "review") {
        setReview(reply);
        return;
      }
      setReview(undefined);
      if (reply.state === "done") {
        setResult(["Erledigt."]);
        // Bis der neue Stand gelesen ist, gilt der alte nicht mehr.
        setStale(true);
        await read(reply.project.key);
        return;
      }
      const { effect } = confirmed;
      settle(reply, effect.kind, effect.kind === "delete" && effect.deleteChats);
    });

  const cancel = (discarded: ProjectReview) =>
    run(async () => {
      setReview(undefined);
      await callProjects({ action: "discard", review: discarded.review });
    });

  const locked = busy || review !== undefined;
  /** Der Server bietet das gar nicht an: nichts Neues zeigen. */
  const absent = unsupported && listed === undefined;
  return (
    <section aria-label="Projekte">
      <h2>Projekte</h2>
      <div role="status" data-testid="project-result">
        {result.map((line) => (
          <p key={line}>
            <bdi>{line}</bdi>
          </p>
        ))}
        {problem !== undefined && !absent ? <p>{problem}</p> : null}
        {busy ? <p>Bitte warten…</p> : null}
      </div>
      {absent ? (
        <p data-testid="projects-unsupported">
          Dieser Server bietet keine Projekte mit eigenem Gedächtnis an.
        </p>
      ) : null}
      {!absent && (stale || problem !== undefined) && !locked ? (
        <button type="button" data-testid="project-read-again" onClick={() => void readAgain()}>
          {READ_AGAIN}
        </button>
      ) : null}
      {review !== undefined ? (
        <ReviewPanel
          key={review.review}
          review={review}
          disabled={busy}
          onConfirm={() => void confirm(review)}
          onCancel={() => void cancel(review)}
        />
      ) : null}
      {listed !== undefined && !stale ? (
        <>
          <ProjectList
            {...listed}
            current={opened?.project.key}
            disabled={locked}
            onOpen={(key) => void open(key)}
          />
          {opened !== undefined ? (
            <ProjectDetail
              key={`${opened.project.key}:${opened.project.revision}`}
              {...opened}
              disabled={locked}
              onPreview={(request) => void preview(request)}
            />
          ) : null}
          <CreateForm disabled={locked} onPreview={(request) => void preview(request)} />
        </>
      ) : null}
    </section>
  );
}
