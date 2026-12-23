"use client";

import { useCallback, useEffect, useRef, useState } from "react";

import {
  appendPart, directory, isProjectThread, isToken, readLifecycle, readPage, readProjects, readThreads, readTurn, showThread,
  type Action, type Activity, type Cycle, type Entry, type Failure,
  type History, type Lifecycle, type Projects, type Session, type Settings, type Threads, type Turn,
} from "@/lib/assistant";
import { readManagement, type Management } from "@/lib/assistantManagement";
import { readNotebook, type Notebook } from "@/lib/assistantNotebook";
import { readIncidents, readSetup, type Incidents, type Setup } from "@/lib/assistantEvidence";
import { readDiagnostics, type Diagnostics } from "@/lib/diagnostics";
import { readSessionContext, type SessionContext } from "@/lib/sessionContext";
import { callAssistant } from "@/lib/webClient";
import { readDelivery, type Delivery } from "./slots/Attachments";
import { readOfflineCopy, type OfflineCopy } from "./slots/Transcript";

export type Notice = Failure | "idle" | "completed" | "user_committed" | "applied" | "admitted"
  | "stopped" | "withdrawn_message" | "queue_full" | "failed" | "facts_changed" | "choice_unsupported"
  | "attachment_refused" | "attachments_changed" | "attachments_unsupported" | "thread_unsupported";
// Certain outcomes of one send. Anything else needs a receipt check.
const deliveries: readonly Notice[] = ["completed", "user_committed", "stopped", "withdrawn_message", "queue_full", "failed",
  "facts_changed", "choice_unsupported", "attachment_refused", "attachments_changed", "attachments_unsupported",
  "thread_unsupported"];
export type State = {
  session?: Session;
  /** The marked copy of the last login read, shown only while the host does not answer. */
  offline?: OfflineCopy;
  notice?: Notice;
  entries?: Entry[];
  notebook?: Notebook;
  management?: Management;
  alert?: boolean;
  diagnostics?: Diagnostics;
  context?: SessionContext;
  setup?: Setup;
  incidents?: Incidents;
  history?: History;
  // The conversations of this assistant. Absent without this function.
  threads?: Threads;
  // The projects with their own memory. An open one is `threads.current`.
  projects?: Projects;
  // What the host applied to the newest reply.
  turn?: Turn;
  // Why the last message ended without a reply, as far as it was reported.
  delivery?: Delivery;
  settings?: Settings;
  lifecycle?: Lifecycle;
  persona?: { name: string; revision: string };
  cycle?: Cycle;
  activity?: Activity;
  expanded?: boolean;
  domains?: Record<string, unknown>;
};

function download(document: string, name: string) {
  const link = window.document.createElement("a");
  link.href = URL.createObjectURL(new Blob([document], { type: "application/json" }));
  link.download = name;
  link.click();
  const url = link.href;
  window.setTimeout(() => URL.revokeObjectURL(url), 1_000);
}

export function saveActivity(cycle: Cycle) {
  download(cycle.document, "harw-activity.json");
}

function readable(session: Session) {
  return !!session.view?.capabilities.includes("read_conversation");
}

// The list names the conversation on display, so it comes before the history.
function start(session: Session): Action {
  return session.permissions_supported && session.domains?.includes("threads")
    ? { action: "domain", domain: "threads", operation: { op: "open" } } : { action: "history" };
}

// Operations which only read. Any other one of a function may have taken
// effect before its answer was lost.
const domainReads: Record<string, readonly string[]> = {
  approvals: ["inspect", "page"],
  capabilities: ["show"],
  contact: ["inspect", "preview", "topics", "why"],
  // "start" and "settle" may have had an effect.
  defense: ["ask", "checks", "findings", "learning", "open", "preview", "propose", "state"],
  learning_control: ["activity", "notes", "preview", "renew", "sharing", "show"],
  memory_profile: ["preview", "show"],
  notices: ["page"],
  persona_editor: ["export", "history", "learning", "preview", "renew", "show"],
  policy: ["open", "preview"],
  projects: ["leave", "list", "open"],
  proposals: ["list", "preview", "status"],
  remember: ["again", "list", "look", "preview", "start"],
  result_decision: ["compare", "list", "open", "preview"],
  sessions: ["check", "follow", "history", "list", "notices", "open", "preview", "rights"],
  threads: ["open", "preview", "switch"],
  topics: ["checks", "evidence", "open", "page", "preview", "runs"],
  transcript: ["open"],
  watches: ["page", "preview"],
  work_list: ["detail", "page"],
};

function mayHaveEffect(domain: string, operation: unknown) {
  const op = (operation as { op?: unknown } | null)?.op;
  return typeof op !== "string" || !domainReads[domain]?.includes(op);
}

// No credentials, presentation, transcript or review are saved in browser
// storage. Only the server can resume a short-lived HttpOnly session.
export function useAssistant() {
  const [state, set] = useState<State>({ notice: "idle" });
  const [busy, setBusy] = useState<Action["action"]>();
  const current = useRef<State>(state);
  const proof = useRef<{ csrf: string; selection: string | null } | null>(null);
  const task = useRef<AbortController | null>(null);
  const expiry = useRef<number | undefined>(undefined);
  const notebookLimit = useRef<number | undefined>(undefined);
  const changingNote = useRef(false);
  const managementLimit = useRef<number | undefined>(undefined);
  const changingManagement = useRef(false);
  const alertLimit = useRef<number | undefined>(undefined);
  const observationLimit = useRef<number | undefined>(undefined);
  const diagnosticLimit = useRef<number | undefined>(undefined);

  const update = useCallback((next: State) => {
    current.current = next;
    set(next);
  }, []);

  const dismissEvidence = useCallback(() => {
    window.clearTimeout(observationLimit.current);
    const previous = current.current;
    if (previous.setup || previous.incidents) update({ ...previous, setup: undefined, incidents: undefined });
  }, [update]);

  const dismissNotebook = useCallback(() => {
    window.clearTimeout(notebookLimit.current);
    const previous = current.current;
    if (previous.notebook) update({ ...previous, notebook: undefined });
  }, [update]);

  const dismissManagement = useCallback(() => {
    window.clearTimeout(managementLimit.current);
    const previous = current.current;
    if (previous.management) update({ ...previous, management: undefined });
  }, [update]);

  const closeDiagnosticVisit = useCallback(() => {
    const auth = proof.current;
    window.clearTimeout(diagnosticLimit.current);
    if (!auth || !current.current.diagnostics) return;
    void callAssistant({ action: "close_endpoints" }, auth.csrf, auth.selection, new AbortController().signal)
      .catch(() => undefined);
  }, []);

  const clear = useCallback((notice: Notice) => {
    closeDiagnosticVisit();
    window.clearTimeout(expiry.current);
    window.clearTimeout(observationLimit.current);
    window.clearTimeout(notebookLimit.current);
    window.clearTimeout(managementLimit.current);
    window.clearTimeout(alertLimit.current);
    task.current?.abort();
    task.current = null;
    proof.current = null;
    update({ notice });
    setBusy(undefined);
  }, [update, closeDiagnosticVisit]);

  const run = useCallback(async (action: Action, code?: string, diagnosticLogin = false) => {
    if (task.current && action.action !== "logout") return;
    // The bridge refuses another choice while any receipt is open. The view
    // stays, because the receipt can only be cleared there.
    if (action.action === "discover" && current.current.session?.waiting) {
      update({ ...current.current, notice: "unknown" });
      return;
    }
    const controller = new AbortController();
    task.current?.abort();
    task.current = controller;
    setBusy(action.action);
    // Never present a previous independent observation during reauthorization.
    dismissEvidence();
    changingNote.current = action.action === "notebook" && ["save", "delete", "confirm_suggestion", "apply_full", "remember", "save_run"].includes(action.operation.op);
    const opened = current.current.notebook;
    const source = action.action === "manage" && action.operation.op === "scheduling" && action.operation.note
      && opened?.status === "note" && !opened.review && !opened.note.protected && opened.note.author === "owner"
      ? { id: opened.note.id, revision: opened.note.revision, handle: opened.note.handle } : undefined;
    if (action.action !== "notebook") dismissNotebook();
    changingManagement.current = action.action === "manage" && action.operation.op === "apply";
    if (action.action !== "manage") dismissManagement();
    let next = current.current;
    let command: Action | undefined = action;
    let outcome: Notice | undefined;
    if (action.action === "session_context") {
      window.clearTimeout(diagnosticLimit.current);
      next = { session: next.session };
      update(next);
    }
    if (action.action === "logout" || action.action === "discover" || action.action === "close_endpoints") {
      window.clearTimeout(diagnosticLimit.current);
      update({});
      next = {};
    }
    try {
      while (command) {
        const sent: Action = command;
        command = undefined;
        const bootstrap = sent.action === "login" || sent.action === "resume";
        const auth = proof.current;
        if (!bootstrap && !auth) { clear("login_required"); return; }
        const sentAt = performance.now();
        const reply = await callAssistant(
          sent, bootstrap ? "bootstrap" : auth!.csrf,
          bootstrap ? null : auth!.selection, controller.signal, code,
        );
        code = undefined;
        if (controller.signal.aborted) return;
        if (reply.state !== "ok") {
          if (["withdrawn", "expired", "signed_out", "cleanup_failed", "login_required"].includes(reply.state)) {
            clear(reply.state);
            return;
          }
          if (isToken(reply.csrf)) {
            proof.current = { csrf: reply.csrf, selection: reply.selection ?? null };
          }
          if (sent.action === "manage") {
            window.clearTimeout(managementLimit.current);
            next.management = { status: changingManagement.current ? "uncertain" : "unavailable" };
          }
          if (sent.action === "notebook") {
            window.clearTimeout(notebookLimit.current);
            next.notebook = { status: changingNote.current ? "uncertain" : "unavailable" };
          }
          if (reply.state === "review" || reply.state === "invalid" || reply.state === "page_expired"
              || reply.state === "refresh" || reply.state === "busy") {
            update({ ...next, notice: reply.state });
          } else {
            // A fresh read must precede showing previously private data.
            update({
              notice: reply.state,
              offline: reply.state === "offline" ? readOfflineCopy(reply.offline_copy) : undefined,
            });
          }
          return;
        }
        const { data, state: _, ...session } = reply;
        proof.current = { csrf: session.csrf, selection: session.selection };
        window.clearTimeout(expiry.current);
        const transit = Math.max(0, performance.now() - sentAt);
        const lifetime = Math.min(session.expires_in * 1_000, session.view?.grant_ms ?? Infinity) - transit;
        if (lifetime <= 0) { clear("expired"); return; }
        expiry.current = window.setTimeout(() => clear("expired"), lifetime);
        if (session.selection !== next.session?.selection || !session.selection) next = {};
        next = { ...next, session, notice: outcome, alert: false };
        window.clearTimeout(alertLimit.current);
        const alertTime = (session.inbox_alert_ms ?? 0) - transit;
        if (alertTime > 0 && !document.hidden && (sent.action === "history" || sent.action === "refresh")) {
          next.alert = true;
          alertLimit.current = window.setTimeout(() => {
            if (current.current.session === session && current.current.alert) update({ ...current.current, alert: false });
          }, alertTime);
        }
        if (session.view && session.view.availability !== "available") next.notice = "offline";
        switch (sent.action) {
          case "resume":
          case "login":
          case "reconnect":
          case "select":
            next = { session };
            if (session.context_only) break;
            if (diagnosticLogin) command = { action: "endpoints" };
            else if (!session.selection) command = { action: "discover" };
            else if (readable(session)) command = start(session);
            break;
          case "session_context": {
            if (!session.context_only) throw Error();
            const projection = readSessionContext(data);
            const remaining = projection.valid - transit;
            if (remaining <= 0) { clear("expired"); return; }
            next.context = projection;
            diagnosticLimit.current = window.setTimeout(() => {
              if (current.current.context === projection) update({ session });
            }, remaining);
            break;
          }
          case "endpoint":
          case "endpoints":
          case "invite_endpoint": {
            const diagnostics = readDiagnostics(data);
            next.diagnostics = diagnostics;
            window.clearTimeout(diagnosticLimit.current);
            const target = diagnostics.endpoints.find(e => e.key === diagnostics.inspection?.key);
            const lifetime = target?.seconds ?? Math.min(...diagnostics.endpoints.map(e => e.seconds), 30);
            const remaining = Math.min(30, lifetime) * 1_000 - transit;
            if (remaining <= 0) { clear("idle"); return; }
            diagnosticLimit.current = window.setTimeout(() => clear("idle"), remaining);
            break;
          }
          case "close_endpoints":
            command = { action: "discover" };
            break;
          case "discover":
            next.entries = directory(data);
            break;
          case "history": {
            const newest = next.history?.messages.at(-1)?.id;
            next.history = readPage(data, sent.before ? next.history : undefined);
            // The report belongs to the reply it came with.
            if (newest !== undefined && newest !== next.history.messages.at(-1)?.id) {
              next.turn = undefined;
              next.delivery = undefined;
            }
            // The bridge went back to the main conversation.
            const thread = next.history.thread ?? null;
            const former = next.threads?.current ?? null;
            if (former !== thread && (isProjectThread(former) || isProjectThread(thread))) {
              // Not a thread that is gone: a project was closed or is still open.
              next.threads = showThread(next.threads, thread);
              if (isProjectThread(former) && next.projects) next.projects = { ...next.projects, outcome: "closed" };
              next.turn = undefined;
              next.delivery = undefined;
            } else if (next.threads && former !== thread) {
              next.threads = { ...next.threads, current: thread, outcome: "gone", review: undefined };
              next.turn = undefined;
              next.delivery = undefined;
            }
            next.expanded = !!sent.before;
            // Asked once after a login or a selection. The answer sets
            // `projects`, or the function is no longer offered.
            if (!sent.before && !next.projects && session.permissions_supported && session.domains?.includes("projects")) {
              command = { action: "domain", domain: "projects", operation: { op: "list" } };
            }
            break;
          }
          case "history_part":
            if (!next.history) throw Error();
            next.history = appendPart(data, next.history, sent.cursor);
            next.expanded = true;
            break;
          case "send":
          case "receipt": {
            const { delivery, turn } = data as { delivery: string; turn?: unknown };
            outcome = deliveries.find(name => name === delivery) ?? "unknown";
            next = { session, threads: next.threads, projects: next.projects?.known ? next.projects : undefined, notice: outcome,
              turn: outcome === "completed" ? readTurn(turn) : undefined,
              delivery: sent.action === "send" ? readDelivery(data) : undefined };
            if (readable(session)) command = next.threads ? { action: "history" } : start(session);
            break;
          }
          case "manage": {
            window.clearTimeout(managementLimit.current);
            const view = readManagement(data, sent.operation, next.management, source);
            if ("valid_ms" in view) {
              const remaining = view.valid_ms - transit;
              if (remaining <= 0) { clear("expired"); return; }
              managementLimit.current = window.setTimeout(() => {
                if (task.current) {
                  clear(changingManagement.current ? "unknown" : "expired");
                  return;
                }
                update({ ...current.current, management: { status: "expired" } });
              }, remaining);
            }
            next.management = view;
            break;
          }
          case "notebook": {
            window.clearTimeout(notebookLimit.current);
            const view = readNotebook(data, sent.operation, next.notebook, next.history);
            if ("valid_ms" in view) {
              const remaining = view.valid_ms - transit;
              if (remaining <= 0) { clear("expired"); return; }
              notebookLimit.current = window.setTimeout(() => {
                if (task.current) {
                  clear(changingNote.current ? "unknown" : "expired");
                  return;
                }
                update({ ...current.current, notebook: { status: "changed" } });
              }, remaining);
            }
            next.notebook = view;
            break;
          }
          case "setup":
            next.setup = readSetup(data);
            observationLimit.current = window.setTimeout(dismissEvidence, 30_000);
            break;
          case "assigned_incidents":
          case "original_question": {
            const view = readIncidents(data, sent.action === "original_question");
            const remaining = "valid_ms" in view ? view.valid_ms - transit : 30_000;
            next.incidents = remaining > 0 ? view : { status: "changed" };
            observationLimit.current = window.setTimeout(dismissEvidence, remaining > 0 ? remaining : 30_000);
            break;
          }
          case "settings":
            next.settings = data as Settings;
            next.lifecycle = undefined;
            next.cycle = undefined;
            break;
          case "lifecycle":
            next.lifecycle = readLifecycle(data);
            next.settings = undefined;
            next.cycle = undefined;
            break;
          case "apply_lifecycle":
          case "apply_settings":
            outcome = "applied";
            command = { action: "discover" };
            break;
          case "persona":
            next.persona = data as State["persona"];
            break;
          case "watch":
          case "activity":
            next.activity = data as Activity;
            break;
          case "export_source":
            download((data as { document: string }).document, "harw-work-source.json");
            break;
          case "preview_cycle":
            next.cycle = data as Cycle;
            next.lifecycle = undefined;
            next.settings = undefined;
            break;
          case "start_cycle":
            outcome = "admitted";
            next.cycle = undefined;
            command = { action: "activity" };
            break;
          case "domain":
            if (sent.domain === "threads" || sent.domain === "projects") {
              const shown = next.threads?.current ?? null;
              if (sent.domain === "threads") {
                next.threads = readThreads(data, next.threads);
              } else {
                const { projects, current: thread } = readProjects(data, next.projects);
                next.projects = projects;
                if (thread !== shown) next.threads = showThread(next.threads, thread);
              }
              // Nothing of one conversation is shown in another one.
              if ((next.threads?.current ?? null) !== shown) {
                next.history = undefined;
                next.turn = undefined;
                next.delivery = undefined;
                next.expanded = undefined;
              }
              if (!next.history && readable(session)) command = { action: "history" };
              break;
            }
            next.domains = { ...next.domains, [sent.domain]: data };
            break;
          case "mark_read":
          case "refresh":
          case "logout":
            break;
        }
        update(next);
      }
    } catch {
      if (!controller.signal.aborted) {
        window.clearTimeout(notebookLimit.current);
        const effect = changingNote.current || ["send", "start_cycle", "apply_settings", "apply_lifecycle", "mark_read"].includes(action.action)
          || (action.action === "domain" && mayHaveEffect(action.domain, action.operation))
          || (action.action === "endpoint" && ["start_capture", "stop_capture", "start_compare", "stop_compare"].includes(action.operation.op));
        update({ notice: effect || changingManagement.current ? "unknown" : "offline" });
      }
    } finally {
      if (task.current === controller) {
        task.current = null;
        setBusy(undefined);
      }
    }
  }, [clear, update, dismissEvidence, dismissNotebook, dismissManagement]);

  useEffect(() => {
    const hide = () => { if (document.hidden) clear("idle"); };
    const leave = () => clear("idle");
    document.addEventListener("visibilitychange", hide);
    window.addEventListener("pagehide", leave);
    const heartbeat = window.setInterval(() => {
      const diagnostics = current.current.diagnostics;
      if (!diagnostics || document.hidden || task.current) return;
      const selection = diagnostics.inspection;
      if (selection) void run({ action: "endpoint", target: selection.key, operation: { op: "poll" } });
      else void run({ action: "endpoints" });
    }, 3_000);
    const interval = window.setInterval(() => {
      const { session, expanded, settings, cycle, notice, diagnostics, notebook } = current.current;
      const management = current.current.management;
      if (diagnostics || session?.context_only || (management && "valid_ms" in management)) return;
      if (document.hidden || !session || task.current || notice === "restart") return;
      if (notebook && "valid_ms" in notebook) {
        // Only re-read the originally opened page. A reviewed proposal
        // expires independently and cannot be renewed in the background.
        if (!notebook.review) void run({ action: "notebook", operation: { op: "renew" } });
        return;
      }
      if (!session.selection) void run({ action: "discover" });
      else if (!expanded && !settings && !cycle && readable(session)) void run({ action: "history" });
      else void run({ action: "refresh" });
    }, 30_000);
    return () => {
      task.current?.abort();
      closeDiagnosticVisit();
      window.clearInterval(heartbeat);
      window.clearTimeout(observationLimit.current);
      window.clearTimeout(notebookLimit.current);
      window.clearTimeout(managementLimit.current);
      window.clearTimeout(alertLimit.current);
      window.clearTimeout(expiry.current);
      window.clearInterval(interval);
      document.removeEventListener("visibilitychange", hide);
      window.removeEventListener("pagehide", leave);
    };
  }, [clear, run, closeDiagnosticVisit]);

  return { state, busy, run, dismissEvidence, dismissNotebook, dismissManagement, authenticated: !!proof.current };
}

export type Run = ReturnType<typeof useAssistant>["run"];
