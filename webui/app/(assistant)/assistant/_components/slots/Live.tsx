import { useEffect, useRef, useState, type JSX } from "react";

import type { History, Session } from "@/lib/assistant";
import { callAssistant } from "@/lib/webClient";
import type { Run } from "../useAssistant";
import type { Slot } from "./slot";

// Reply and progress of the running turn. It belongs into the conversation,
// so the workspace places `LiveReply` there and the slot itself stays empty.
export const live: Slot = {};

// The text is provisional foreign text: rendered as text only, never stored
// and replaced by the saved history. The bridge keeps every identity which
// could stop or repeat something. A position it does not know is `null`.
type Turn = {
  id: string; own: boolean; text: string; gap: boolean;
  state: "writing" | "saved" | "stopped" | "failed" | "refresh"; saved: string | null;
};
type Live = {
  view: string; revision: number; reload: number; can_control: boolean;
  status: "connecting" | "following" | "reconnecting" | "unsupported" | "ended";
  turn: Turn | null; waiting: { message: string; position: number | null } | null;
};
type Control = { op: "stop"; turn: string } | { op: "withdraw"; message: string };

const states = {
  writing: "Antwort wird geschrieben · noch nicht gespeichert",
  saved: "Antwort gespeichert",
  stopped: "Antwort gestoppt. Laufende Aufträge laufen weiter.",
  failed: "Es wurde keine Antwort gespeichert. Prüfe den Verlauf.",
  refresh: "Die Live-Antwort muss neu beginnen. Prüfe den Verlauf.",
};
const outcomes = {
  stop: {
    stopped: states.stopped,
    already_saved: "Zu spät zum Stoppen. Die Antwort ist schon gespeichert.",
    not_running: "Diese Antwort läuft nicht mehr.",
    unknown: "Unklar, ob die Antwort gestoppt wurde. Prüfe den Verlauf.",
  },
  withdraw: {
    withdrawn: "Nachricht vor dem Start zurückgezogen.",
    already_started: "Die Antwort hat schon begonnen.",
    unknown: "Unklar, ob die Nachricht zurückgezogen wurde. Prüfe den Verlauf.",
  },
};

function count(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

/** `undefined` means unreadable. This never throws. */
export function readLive(data: unknown): Live | undefined {
  const found = data as Live | null | undefined;
  if (!found || typeof found !== "object" || typeof found.view !== "string" || !found.view
    || !count(found.revision) || !count(found.reload) || typeof found.can_control !== "boolean"
    || !["connecting", "following", "reconnecting", "unsupported", "ended"].includes(found.status)) return;
  const { turn, waiting } = found;
  if (turn !== null && (typeof turn !== "object" || typeof turn.id !== "string" || typeof turn.own !== "boolean"
    || typeof turn.text !== "string" || typeof turn.gap !== "boolean" || !Object.hasOwn(states, turn.state)
    || (turn.state === "saved") !== (typeof turn.saved === "string"))) return;
  if (waiting !== null && (typeof waiting !== "object" || typeof waiting.message !== "string"
    || (waiting.position !== null && (!count(waiting.position) || waiting.position === 0)))) return;
  return found;
}

type Props = {
  session: Session; history?: History; expanded?: boolean; busy: boolean; run: Run;
  // Own message while its one send runs.
  sent?: string;
  // Opening occupies the device for a moment. A send would be refused then.
  opening: (now: boolean) => void;
};

export function LiveReply(props: Props): JSX.Element | null {
  const { session } = props;
  const offered = session.permissions_supported === true && session.selection
    && session.view?.capabilities.includes("read_conversation")
    && Array.isArray(session.domains) && session.domains.includes("live");
  return offered ? <Reader key={session.csrf + session.selection} {...props} selection={session.selection!} /> : null;
}

function Reader({ session, selection, history, expanded, busy, run, sent, opening }: Props & { selection: string }): JSX.Element | null {
  const { csrf } = session;
  const [reply, setReply] = useState<Live>();
  // The page beside the view when the saved history got news.
  const [news, setNews] = useState<{ key: string; history?: History }>();
  const [lost, setLost] = useState(false);
  const [asking, setAsking] = useState(false);
  const [outcome, setOutcome] = useState<{ text: string; turn?: string }>();
  const now = useRef({ busy, history });
  const visit = useRef<AbortSignal | null>(null);
  const handled = useRef<string | undefined>(undefined);

  useEffect(() => { now.current = { busy, history }; }, [busy, history]);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    visit.current = signal;
    const pause = (ms: number) => new Promise<void>(done => {
      const timer = window.setTimeout(done, ms);
      signal.addEventListener("abort", () => { window.clearTimeout(timer); done(); }, { once: true });
    });
    async function follow() {
      let view: string | undefined;
      let after = 0;
      let wait = 1_000;
      let opened = -Infinity;
      let spare = true;
      let key: string | undefined;
      while (!signal.aborted) {
        const first = view === undefined;
        if (first) {
          while (now.current.busy && !signal.aborted) await pause(250);
          if (signal.aborted) return;
          opening(true);
        }
        const asked = performance.now();
        // Also counts a refused opening, so that none is repeated in a loop.
        if (first) opened = asked;
        const answer = await callAssistant(
          { action: "domain", domain: "live", operation: first ? { op: "open" } : { op: "next", view, after } },
          csrf, selection, signal,
        ).catch(() => ({ state: "offline" as const }));
        if (signal.aborted) return;
        if (first) opening(false);
        if (answer.state === "ok") {
          const next = readLive(answer.data);
          if (!next || next.status === "unsupported") { setReply(undefined); return; }
          if (next.status !== "ended" && (first || next.view === view)) {
            const quiet = !first && next.revision === after && performance.now() - asked < 1_000;
            view = next.view;
            after = next.revision;
            wait = 1_000;
            setReply(next);
            if (next.reload > 0 && key !== view + ":" + next.reload) {
              key = view + ":" + next.reload;
              setNews({ key, history: now.current.history });
            }
            if (quiet) await pause(1_000);
            continue;
          }
        } else if (answer.state === "busy" || answer.state === "offline") {
          // The text stays. The bridge continues at its last position.
          await pause(wait);
          wait = Math.min(wait * 2, 10_000);
          continue;
        } else if (answer.state === "unsupported") {
          setReply(undefined);
          return;
        } else if (["withdrawn", "expired", "login_required", "signed_out", "cleanup_failed"].includes(answer.state)) {
          // Only an ordinary command decides about the login.
          setReply(undefined);
          setLost(true);
          return;
        }
        // The view is over. Open one more now and any further one later.
        setReply(undefined);
        view = undefined;
        after = 0;
        const age = performance.now() - opened;
        if (age >= 60_000) spare = true;
        if (!spare) await pause(60_000 - age);
        spare = false;
      }
    }
    void follow();
    return () => { controller.abort(); opening(false); };
  }, [csrf, selection, opening]);

  useEffect(() => {
    if (!lost || busy) return;
    setLost(false);
    void run({ action: "refresh" });
  }, [lost, busy, run]);

  const turn = reply?.turn;
  const present = typeof turn?.saved === "string" && !!history?.messages.some(message => message.id === turn.saved);
  const replaced = present || (!!news && !!history && news.history !== history);

  useEffect(() => {
    if (!news || busy || handled.current === news.key) return;
    handled.current = news.key;
    // Older pages stay open. Their button loads the newest page.
    if (!expanded && !replaced) void run({ action: "history" });
  }, [news, busy, expanded, replaced, run]);

  async function control(operation: Control) {
    const signal = visit.current;
    if (!reply || asking || !signal) return;
    setAsking(true);
    setOutcome(undefined);
    // Asked once. A lost answer says nothing about its effect.
    const answer = await callAssistant(
      { action: "domain", domain: "live", operation: { ...operation, view: reply.view } }, csrf, selection, signal,
    ).catch(() => undefined);
    if (signal.aborted) return;
    setAsking(false);
    const words: Record<string, string> = outcomes[operation.op];
    const found = answer?.state === "ok" ? (answer.data as { outcome?: unknown } | null)?.outcome : undefined;
    const text = answer?.state === "busy" ? "Die vorige Anfrage läuft noch."
      : typeof found === "string" && Object.hasOwn(words, found) ? words[found]! : words.unknown!;
    setOutcome({ text, turn: reply.turn?.id });
  }

  const shown = turn && !(turn.state !== "writing" && replaced) ? turn : undefined;
  const waiting = reply?.waiting;
  // An outcome belongs to the turn it was asked beside.
  const answered = outcome && (!turn || turn.id === outcome.turn) ? outcome.text : undefined;
  const status = [
    waiting && "Wartet · Platz " + (waiting.position ?? "unbekannt"),
    reply?.status === "reconnecting" && (shown || waiting) && "Verbindung zur Live-Antwort wird wiederhergestellt …",
    shown && states[shown.state] !== answered && states[shown.state],
    answered,
  ].filter(Boolean).join(" · ");
  if (sent === undefined && !shown && !status) return null;
  return (
    <section aria-label="Live-Antwort">
      {sent !== undefined && <p style={{ whiteSpace: "pre-wrap" }}><strong>Du</strong>{"\n"}{sent}</p>}
      {shown && <>
        <p><strong>{shown.own ? "Live-Antwort" : "Antwort auf eine Nachricht von einem anderen Gerät"}</strong></p>
        {shown.gap && <p><small>Hier fehlt ein früherer Teil. Der gespeicherte Verlauf zeigt die ganze Antwort.</small></p>}
        {shown.text && <p style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{shown.text}</p>}
      </>}
      <p role="status" aria-live="polite">{status}</p>
      {waiting && <button disabled={asking || !reply.can_control}
        onClick={() => void control({ op: "withdraw", message: waiting.message })}>Aus der Warteschlange nehmen</button>}
      {shown?.own && shown.state === "writing" && <>
        <button disabled={asking || !reply?.can_control} onClick={() => void control({ op: "stop", turn: shown.id })}>Antwort stoppen</button>
        <small>Laufende Aufträge laufen weiter.</small>
      </>}
    </section>
  );
}
