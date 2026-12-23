"use client";

import Link from "next/link";
import { useEffect, useRef, useState, type JSX } from "react";

import { personalUiaTitle } from "@/components/ui/PersonalUiaLink";
import { avatar, isProjectThread, usedTool, type Entry, type Session, type View } from "@/lib/assistant";
import { ChatComposer } from "../../../(chat)/chat/_components/ChatComposer";
import { ChatTurnList } from "../../../(chat)/chat/_components/ChatTurnList";
import { CodeForm } from "./CodeForm";
import { ContextPanel } from "./ContextPanel";
import { ManagementPanel } from "./ManagementPanel";
import { RecallChoice } from "./MemoryPanel";
import { DocumentDraft } from "./DocumentDraft";
import { maxRecallFacts, recallPrefix, recallPrefixBytes, sameRecallFact, type RecallFact } from "@/lib/assistantManagement";
import { emptySetupQuestion } from "@/lib/assistantEvidence";
import { noteText } from "@/lib/assistantNotebook";
import { NotebookPanel } from "./NotebookPanel";
import { IncidentEvidence } from "./Evidence";
import { DiagnosticPanel } from "./DiagnosticPanel";
import { Preferences, Tasks } from "./Details";
import { isDomain, SlotHeaders, SlotMessages, SlotSections, slotTabs, type Domain } from "./slots";
import { AttachmentBar, attachmentNotice, RecordedFiles, useAttachments } from "./slots/Attachments";
import { LiveReply } from "./slots/Live";
import { useConversationState } from "./slots/Threads";
import { OfflineCopyView } from "./slots/Transcript";
import { useAssistant, type Notice, type Run, type State } from "./useAssistant";
import "./assistant.css";

// Certain ends of a send without a saved reply.
type Unsent = "stopped" | "withdrawn_message" | "queue_full" | "failed" | "facts_changed" | "choice_unsupported"
  | "attachment_refused" | "attachments_changed" | "attachments_unsupported" | "thread_unsupported";

const notices: Record<Notice | Unsent, string> = {
  stopped: "Die Antwort wurde gestoppt. Laufende Aufträge laufen weiter.",
  withdrawn_message: "Die Nachricht wurde vor dem Start zurückgezogen.",
  queue_full: "Die Warteschlange ist voll. Die Nachricht wurde nicht angenommen.",
  failed: "Es wurde keine Antwort gespeichert. Prüfe den Verlauf.",
  facts_changed: "Ein ausgewählter Eintrag ist nicht mehr verfügbar. Es wurde nichts gesendet.",
  choice_unsupported: "Dieser Dienst kann Zweck und Einschränkung nicht anwenden. Es wurde nichts gesendet.",
  attachment_refused: "Der Server hat eine Datei abgelehnt. Es wurde nichts gesendet.",
  attachments_changed: "Eine Datei ist nicht mehr bereit. Prüfe die Dateien. Es wurde nichts gesendet.",
  attachments_unsupported: "Dieser Server nimmt keine Dateien an. Es wurde nichts gesendet.",
  thread_unsupported: "Dieses Gespräch nimmt noch keine Dateien und keinen Prüfbeleg für einen Neustart an. Es wurde nichts gesendet.",
  idle: "Für diese Ansicht liegt keine autorisierte UIA-Auswahl vor.",
  signed_out: "Du bist abgemeldet. Die Ansicht wurde geleert.",
  cleanup_failed: "Du bist abgemeldet. Das verbundene Gerät konnte die Löschung der Prüfbelege nicht bestätigen.",
  expired: "Die Gerätefreigabe oder Sitzung ist abgelaufen. Melde dich erneut an.",
  login_required: "Die Anmeldung ist ungültig oder abgelaufen. Erzeuge einen neuen Einmalcode.",
  withdrawn: "Die Berechtigung fehlt oder wurde entzogen. Die Ansicht wurde geleert.",
  changed: "Name, Einstellung oder Zugriff hat sich geändert. Wähle die UIA erneut aus.",
  unsupported: "Der Dienst unterstützt diese Funktion nicht. Prüfe, ob beide Geräte aktuell sind.",
  offline: "Die UIA ist gerade nicht erreichbar. Du kannst die Verbindung erneut prüfen.",
  busy: "Das Gerät bearbeitet noch eine Anfrage. Warte kurz und aktualisiere die Ansicht.",
  invalid: "Die Eingabe passt nicht zur gewählten UIA.",
  review: "Die Bestätigung stimmt nicht mehr. Rufe die Vorschau erneut ab.",
  refresh: "Der Verlauf hat sich geändert. Lies die neuen Nachrichten vor dem Senden.",
  restart: "Der Koordinator wurde neu gestartet. Bestätige die erneute Verbindung zum selben Gerät.",
  page_expired: "Diese Lesesitzung ist beendet. Lade die neuesten Nachrichten erneut.",
  recovery: "Der geschützte Prüfbeleg ist nicht verfügbar. Prüfe den Verlauf und die Verbindung zum Gerät.",
  unknown: "Die Antwort ist ausgeblieben. Prüfe den Status, bevor du eine neue Aktion beginnst.",
  user_committed: "Die Nachricht ist gespeichert. Die Antwort steht noch aus.",
  completed: "Nachricht und Antwort sind gespeichert.",
  applied: "Die Einstellung wurde geändert. Wähle die UIA erneut aus.",
  admitted: "Der Auftrag wurde angenommen. Sein Ergebnis ist noch offen.",
};

function availability(view: View): string {
  const word = { available: "Verfügbar", connecting: "Verbindet", offline: "Offline" }[view.availability];
  return view.unread ? word + " · " + view.unread + " ungelesen" : word;
}

// Wire words of the second submit version. The empty choice sends nothing.
const purposes: readonly (readonly [string, string])[] = [
  ["", "Automatisch"], ["converse", "Gespräch"], ["explain", "Erklären"], ["explore_idea", "Idee weiterdenken"],
  ["draft", "Entwurf schreiben"], ["plan", "Plan erstellen"], ["research", "Recherchieren"],
  ["recall", "Früheres abrufen"], ["execute", "Etwas erledigen"], ["follow_up", "Daran anknüpfen"],
];
const restrictions: readonly (readonly [string, string])[] = [
  ["", "Keine"], ["discuss_only", "Nur besprechen"], ["no_tools", "Keine Werkzeuge"], ["read_only", "Nur lesen"],
];

/** An unknown word stays as the host sent it. */
function choiceName(rows: typeof purposes, value: string) {
  return rows.find(([word]) => word === value)?.[1] ?? value;
}

function appliedTurn(turn: { purposes: readonly string[]; restriction?: string | null }) {
  const names = turn.purposes.map(word => word === "setup" ? "Einrichtung" : choiceName(purposes, word)).join(", ");
  return turn.restriction ? names + " · " + choiceName(restrictions, turn.restriction) : names;
}

function ChoiceField({ label, rows, value, disabled, onChoose }: {
  label: string; rows: typeof purposes; value: string; disabled: boolean; onChoose: (value: string) => void;
}) {
  return <label>{label}{" "}
    <select value={value} disabled={disabled} onChange={event => onChoose(event.currentTarget.value)}>
      {rows.map(([word, name]) => <option key={word} value={word}>{name}</option>)}
    </select>
  </label>;
}

type Message = { text: string; facts: readonly RecallFact[]; files: boolean };

/** Ends after which the text certainly reached nobody. A message with files
 * also returns when it left the queue. After every other outcome the text
 * may have arrived. Never offer it then. */
function returned(notice: string | undefined, files: boolean): Unsent | undefined {
  switch (notice) {
    case "facts_changed":
    case "choice_unsupported":
    case "attachment_refused":
    case "attachments_changed":
    case "attachments_unsupported":
    case "thread_unsupported":
      return notice;
    case "queue_full":
    case "withdrawn_message":
      return files ? notice : undefined;
    default:
      return undefined;
  }
}

/** Entries and text of a message of the owner. An answer that merely quotes
 * the directive stays as it is. */
function ownMessage(message: { role: string; text: string }) {
  return message.role === "user" ? recallPrefix(message.text) : undefined;
}

/** Text that was certainly not sent. It returns only on request and never
 * over a new draft. */
function UnsentText({ text, draft, disabled, onTake }: {
  text: string; draft: string; disabled: boolean; onTake: (text: string) => void;
}) {
  return <p>
    <button type="button" disabled={disabled || !!draft} onClick={() => onTake(text)}>Nicht gesendeten Text übernehmen</button>
    {!!draft && <small>Leere dafür zuerst das Nachrichtenfeld.</small>}
  </p>;
}

function Selected({ state, session, busy, run, dismissEvidence, dismissNotebook, dismissManagement }: {
  dismissManagement: () => void;
  state: State; session: Session; busy?: string; run: Run; dismissEvidence: () => void; dismissNotebook: () => void;
}) {
  const conversation = state.threads?.current ?? "";
  const named = conversation !== "";
  type Tab = "chat" | "work" | "notebook" | "manage" | "incidents" | "preferences" | Domain;
  const [chosen, setTab] = useState<Tab>("chat");
  const tabs = slotTabs(session, state);
  // A withdrawn function never leaves its view open.
  const tab: Tab = isDomain(chosen) && !tabs.some(({ domain }) => domain === chosen) ? "chat" : chosen;
  const [recover, setRecover] = useState(false);
  const [sent, setSent] = useState<string>();
  const [opening, setOpening] = useState(false);
  // Requests for files also occupy the device for a moment.
  const [attaching, setAttaching] = useState(false);
  // Entries for the next message. They end with this selection.
  const [facts, setFacts] = useConversationState<readonly RecallFact[]>(conversation, []);
  const [ended, setEnded] = useConversationState(conversation, false);
  const [held, setHeld] = useConversationState<string | undefined>(conversation, undefined);
  const [refused, setRefused] = useConversationState<(Message & { notice: Unsent; reason?: string; file?: string }) | undefined>(conversation, undefined);
  // They stay for this conversation and end with its selection.
  const [purpose, setPurpose] = useConversationState(conversation, "");
  const [restriction, setRestriction] = useConversationState(conversation, "");
  const composer = useConversationState(conversation, { text: "", literal: false });
  const [draft, setDraft] = composer;
  const underway = useRef<Message | undefined>(undefined);
  // A bridge may name an outcome this page does not list yet.
  const notice: string | undefined = state.notice;
  const { delivery } = state;
  // Above the views, so that a view change never ends an upload.
  const attachments = useAttachments({
    session, history: named ? undefined : state.history, busy: !!busy || opening, notice, opening: setAttaching,
  });
  useEffect(() => {
    if (!facts.length) return;
    // A part of the choice would be another message than the one on display.
    const left = Math.min(...facts.map(row => row.until)) - performance.now();
    const timer = window.setTimeout(() => { setFacts([]); setEnded(true); }, Math.max(0, left));
    return () => window.clearTimeout(timer);
  }, [facts, setFacts, setEnded]);
  useEffect(() => {
    if (busy === "send") return;
    const message = underway.current;
    underway.current = undefined;
    const end = message && returned(notice, message.files);
    if (!message || !end) return;
    setRefused({ ...message, notice: end,
      ...(end === "attachment_refused" ? { reason: attachmentNotice(delivery), file: delivery?.file } : {}) });
  }, [notice, busy, delivery, setRefused]);
  function toggle(fact: RecallFact) {
    setEnded(false);
    setFacts(rows => {
      const same = rows.find(row => row.space === fact.space && row.fact === fact.fact);
      if (!same) return rows.length >= maxRecallFacts ? rows : [...rows, fact];
      return sameRecallFact(same, fact) ? rows.filter(row => row !== same) : rows.map(row => row === same ? fact : row);
    });
  }
  function submit(text: string) {
    if (!history) return;
    if (emptySetupQuestion(text)) {
      setRefused(undefined);
      setHeld(text);
      return;
    }
    if (facts.length && text.trimStart().startsWith("/")) {
      setRefused(undefined);
      setHeld(text);
      return;
    }
    setHeld(undefined);
    setRefused(undefined);
    setEnded(false);
    const files = named ? [] : attachments.handles;
    underway.current = facts.length || purpose || restriction || files.length
      ? { text, facts, files: files.length > 0 } : undefined;
    if (!named) attachments.submitted();
    setFacts([]);
    setSent(text);
    void run({ action: "send", text, head: history.head, ...(recover && !named ? { recover: true } : {}),
      ...(facts.length ? { facts: facts.map(row => row.handle) } : {}),
      ...(purpose ? { purpose } : {}), ...(restriction ? { restriction } : {}),
      ...(files.length ? { files } : {}) })
      .finally(() => setSent(undefined));
  }
  function discardReview() {
    dismissNotebook();
    dismissManagement();
    // A refresh drops both server-side visits before revalidating this
    // selection. An abandoned preview cannot be reused by its old handle.
    void run({ action: "refresh" });
  }
  function show(next: Tab) {
    if (next !== tab) {
      dismissEvidence();
      if ((state.management && "valid_ms" in state.management && state.management.review)
        || (state.notebook && "valid_ms" in state.notebook && state.notebook.review)) {
        discardReview();
      } else {
        dismissNotebook();
        dismissManagement();
      }
    }
    setTab(next);
  }
  const view = session.view!;
  const caps = view.capabilities;
  const history = state.history;
  const index = new Map(history?.messages.map(m => [m.id, m]));
  const disabled = !!busy || opening || attaching;
  const image = avatar(view);
  const observing = busy === "assigned_incidents" || busy === "original_question" || busy === "setup" || busy === "notebook" || busy === "manage" || busy === "domain";
  const unsent = held ?? refused?.text;
  const refusedFile = attachments.files.find(file => file.handle !== undefined && file.handle === refused?.file)?.name;
  const slotProps = { session, state, busy: disabled, run };
  return (
    <>
      <div className="assistant-bar">
        {image ? <img src={image} alt="" width={42} height={42} className="assistant-avatar" />
          : view.initials && <span className="assistant-avatar" aria-hidden="true">{view.initials}</span>}
        <span className="assistant-presence" data-status={view.availability}>{availability(view)}</span>
        <bdi>{view.instance}</bdi>
        <SlotHeaders {...slotProps} />
        <button disabled={disabled || session.pending || !!session.waiting || !!state.threads?.rows.some(row => row.pending)} onClick={() => void run({ action: "discover" })}>UIA wechseln</button>
      </div>
      {state.alert && <p role="status">Neue ungelesene Nachricht im persönlichen Gespräch.</p>}
      {view.availability !== "available" && <button disabled={disabled} onClick={() => void run({ action: "resume" })}>Verbindung prüfen</button>}
      {session.permissions_supported === false && <p>Der Dienst unterstützt die erweiterte Rechteabfrage nicht.</p>}
      <>
        <nav aria-label="Ansicht">
          <button disabled={observing} aria-pressed={tab === "chat"} onClick={() => show("chat")}>Gespräch</button>
          <button disabled={observing} aria-pressed={tab === "work"} onClick={() => show("work")}>Aufträge</button>
          {session.permissions_supported && caps.includes("read_conversation") && caps.includes("send_message")
            && <button disabled={observing} aria-pressed={tab === "notebook"} onClick={() => show("notebook")}>Notizbuch</button>}
          {session.permissions_supported && caps.includes("read_conversation") && caps.includes("send_message")
            && <button disabled={observing} aria-pressed={tab === "manage"} onClick={() => show("manage")}>Verwaltung</button>}
          {session.permissions_supported && caps.includes("discover")
            && <button disabled={observing} aria-pressed={tab === "incidents"} onClick={() => show("incidents")}>Sicherheit</button>}
          {tabs.map(({ domain, label }) => <button key={domain} disabled={observing} aria-pressed={tab === domain}
            onClick={() => show(domain)}>{label}</button>)}
          <button disabled={observing} aria-pressed={tab === "preferences"} onClick={() => show("preferences")}>Einstellungen</button>
        </nav>
        {session.pending && !named && <aside>
          <p>Für die letzte Nachricht fehlt die Bestätigung. Sie wird nicht erneut gesendet.</p>
          {session.restored && <p>Ein verschlüsselter Prüfbeleg wurde gefunden. Du kannst nur den Empfang prüfen.</p>}
          <button disabled={disabled} onClick={() => void run({ action: "receipt", restart: false })}>Empfang prüfen</button>
        </aside>}
        {tab === "preferences" && <Preferences session={session} state={state} busy={disabled} run={run}
          ask={named || !caps.includes("send_message") ? undefined : { draft: draft.text, take: text => {
            setDraft(former => ({ ...former, text }));
            show("chat");
          } }} />}
        {tab === "manage" && <RecallChoice.Provider value={caps.includes("send_message") && !isProjectThread(conversation) ? { facts, toggle } : undefined}>
          <ManagementPanel view={state.management} host={session.host}
            busy={disabled} pending={session.pending} run={run} dismiss={discardReview}
            extra={<SlotSections {...slotProps} />} />
        </RecallChoice.Provider>}
        {tab === "notebook" && <NotebookPanel dismiss={discardReview} host={session.host} view={state.notebook} busy={disabled} pending={session.pending} run={run}
          remind={note => {
            // Capture the exact open note before run clears the notebook.
            // A regular tab switch discards the source before that check.
            void run({ action: "manage", operation: { op: "scheduling", note } });
            setTab("manage");
          }} />}
        {tab === "incidents" && <IncidentEvidence view={state.incidents} busy={disabled} run={run} />}
        {tab === "work" && <Tasks session={session} state={state} busy={disabled} run={run} />}
        {tabs.map(({ domain, View }) => tab === domain && <View key={domain} {...slotProps} />)}
        {tab === "chat" && (caps.includes("read_conversation") ? <>
          <div className="assistant-bar">
            {history?.older && <button disabled={disabled} onClick={() => void run({ action: "history", before: history.older! })}>Ältere Nachrichten</button>}
            <button disabled={disabled} onClick={() => void run({ action: "history" })}>Neueste laden</button>
            {history && !named && view.inbox_supported && !!view.unread && <button
              disabled={disabled || session.pending || !history.messages.length || !!history.messages.at(-1)?.truncated}
              onClick={() => void run({ action: "mark_read", head: history.head })}>
              Bis zur letzten Nachricht als gelesen markieren
            </button>}
          </div>
          {history?.older && history.messages.some(message => message.more) && (
            <small>Öffne längere Nachrichten vor dem Seitenwechsel. Danach kannst du sie über „Neueste laden“ erneut aufrufen.</small>
          )}
          {history && !history.messages.length && <p>Hier beginnt dein Gespräch mit {view.name}.</p>}
          <ChatTurnList turns={(history?.messages ?? []).map(message => ({
            ...message, text: ownMessage(message)?.text ?? message.text, feedback: null,
          }))}
            feedbackRouteMissing personal={{
              name: view.name,
              opening: id => !!index.get(id)?.opening,
              recordedAt: id => index.get(id)?.recorded_at,
              continuation: id => {
                const message = index.get(id);
                const cursor = message?.more;
                const action = cursor ? <button disabled={disabled} onClick={() => void run({ action: "history_part", cursor })}>Weiterlesen</button>
                  : message?.truncated ? <span>Gekürzt</span>
                    : !named && session.permissions_supported && view.availability === "available" && history
                      && message && caps.includes("send_message") && noteText(message.text)
                      ? <button className="assistant-suggest" disabled={disabled || session.pending} onClick={() => {
                        show("notebook");
                        void run({ action: "notebook", operation: { op: "suggest", head: history.head, turn: id } });
                      }}>Als Notiz vormerken</button> : null;
                const sources = message && ownMessage(message)?.facts;
                return <>{sources && <small>Verwendete Einträge{sources.map(row =>
                  <span key={row.space + "/" + row.fact}> · <bdi>{row.space} / {row.fact}</bdi></span>)}</small>}
                  {message?.role === "user" && <RecordedFiles files={attachments.recorded.get(id)}
                    unread={attachments.unread.has(id)} />}
                  {!!message?.tools?.length && <small>Werkzeuge: {message.tools.map(usedTool).join(", ")}</small>}
                  {action}{message && !named && <SlotMessages {...slotProps} message={message} />}</>;
              },
            }} />
          <LiveReply key={conversation} session={session} history={history} expanded={state.expanded} busy={!!busy || attaching} run={run}
            sent={busy === "send" ? sent : undefined} opening={setOpening} />
          {caps.includes("send_message") ? <>
            {!!facts.length && <aside aria-label="Für die nächste Nachricht">
              <p>Für die nächste Nachricht</p>
              <ul>{facts.map(row => <li key={row.space + "/" + row.fact}>
                <bdi>{row.space} / {row.fact}</bdi> · Revision {row.revision}{" "}
                <button disabled={busy === "send"} aria-label={row.space + " / " + row.fact + " entfernen"}
                  onClick={() => toggle(row)}>Entfernen</button>
              </li>)}</ul>
            </aside>}
            {ended && <p role="status">Die Auswahl der Einträge ist abgelaufen. Wähle sie erneut aus.</p>}
            {held !== undefined && <p role="alert">{emptySetupQuestion(held) ? "Schreibe deine Frage hinter /setup."
              : "Entferne zuerst die Einträge, wenn du einen Befehl mit / senden möchtest."}</p>}
            {refused && <aside>
              <p role="alert">{refusedFile !== undefined && <><bdi>{refusedFile}</bdi>: </>}{refused.reason
                ? refused.reason + " Es wurde nichts gesendet." : notices[refused.notice]}</p>
              <div className="assistant-bar">
                {refused.facts.map(({ space, fact }) => <button key={space + "/" + fact} disabled={disabled || session.pending} onClick={() => {
                  show("manage");
                  void run({ action: "manage", operation: { op: "search", query: fact } });
                }}>„{space} / {fact}“ erneut anzeigen</button>)}
              </div>
            </aside>}
            {delivery?.provider_error && <p role="alert">{attachmentNotice(delivery)}</p>}
            {state.turn && <small>Angewendet: {appliedTurn(state.turn)}</small>}
            <div className="assistant-bar">
              <ChoiceField label="Zweck" rows={purposes} value={purpose} disabled={!!busy} onChoose={setPurpose} />
              <ChoiceField label="Einschränkung" rows={restrictions} value={restriction} disabled={!!busy} onChoose={setRestriction} />
            </div>
            {!named && <AttachmentBar attachments={attachments}
              disabled={!!busy || opening || view.availability !== "available" || session.pending} />}
            <ChatComposer draft={composer} pending={busy === "send"} byteLimit={4096 - recallPrefixBytes(facts)}
              draftTool={props => <>
                {unsent !== undefined && <UnsentText text={unsent} draft={props.text} disabled={props.disabled} onTake={text => {
                  props.insert(text);
                  setHeld(undefined);
                  setRefused(undefined);
                }} />}
                <DocumentDraft key={busy === "send" ? "sending" : "editing"} {...props} />
              </>}
              disabled={disabled || view.availability !== "available" || !history || session.pending || state.notice === "refresh"
                || !!state.projects?.rows?.some(row => row.thread === state.threads?.current && row.state === "deleted")
                || (!named && attachments.blocked)}
              onSubmit={submit} />
            {!named && session.permissions_supported && !session.pending && <label className="assistant-recovery">
              <input type="checkbox" checked={recover} disabled={disabled} onChange={event => setRecover(event.currentTarget.checked)} />
              <span>Empfang nach einem Neustart prüfen
                <small>Das verbundene Gerät speichert nur den Prüfbeleg verschlüsselt, höchstens 24 Stunden.
                  Eine Bestätigung oder Abmeldung löscht ihn.</small>
              </span>
            </label>}
          </>
            : <p>Dieses Gerät hat nur Lesezugriff.</p>}
        </> : <p>Der Gesprächsverlauf ist für dieses Gerät nicht freigegeben.</p>)}
      </>
    </>
  );
}

function Directory({ entries, busy, run }: { entries: Entry[]; busy: boolean; run: Run }) {
  const [query, setQuery] = useState("");
  const term = query.trim().toLocaleLowerCase("de");
  const matches = term ? entries.filter(({ view }) =>
    [view.name, view.instance].some(field => field.toLocaleLowerCase("de").includes(term))) : entries;
  return <>
    {entries.length > 1 && <>
      <label>Name oder Instanz-ID
        <input type="search" autoComplete="off" maxLength={160} value={query} disabled={busy}
          onChange={event => setQuery(event.currentTarget.value)} />
      </label>
      <p aria-live="polite">{matches.length} von {entries.length} UIAs</p>
    </>}
    {entries.length === 0 && <p>Für dieses Gerät ist keine persönliche UIA freigegeben.</p>}
    <ul className="assistant-list">
      {matches.map(({ choice, view }) => <li key={choice}>
        <button disabled={busy} onClick={() => void run({ action: "select", choice })}>
          <strong><bdi>{view.name}</bdi></strong>
          <span className="assistant-presence" data-status={view.availability}>{availability(view)}</span>
          <small><bdi>{view.instance}</bdi></small>
        </button>
      </li>)}
    </ul>
  </>;
}

export function AssistantWorkspace(): JSX.Element {
  const { state, authenticated, busy, run, dismissEvidence, dismissNotebook, dismissManagement } = useAssistant();
  const { session, notice, entries, diagnostics } = state;
  const [diagnosticLogin, preferDiagnostic] = useState(false);
  return (
    <main className="harw-assistant" aria-labelledby="personal-uia-title">
      <header>
        <Link href="/" prefetch={false}>Sitzungen</Link>
        {authenticated && <button disabled={busy === "logout"} onClick={() => void run({ action: "logout" })}>Abmelden</button>}
      </header>
      <h1 id="personal-uia-title"><bdi>{diagnostics || session?.context_only ? session?.host : session?.view?.name ?? personalUiaTitle}</bdi></h1>
      <div role="status" aria-live="polite">
        {busy ? busy === "send" ? "Nachricht wird gesendet …" : "Verbindung wird geprüft …" : notice && notices[notice]}
      </div>
      {!authenticated && <>
        <nav aria-label="Startansicht">
          <button aria-pressed={!diagnosticLogin} onClick={() => preferDiagnostic(false)}>Persönliche UIA</button>
          <button aria-pressed={diagnosticLogin} onClick={() => preferDiagnostic(true)}>Gerätediagnose</button>
        </nav>
        <CodeForm disabled={!!busy} onCode={code => void run({ action: "login" }, code, diagnosticLogin)} label="Gerät verbinden" />
        <button disabled={!!busy} onClick={() => void run({ action: "resume" }, undefined, diagnosticLogin)}>Sitzung fortsetzen</button>
      </>}
      {authenticated && !session && notice === "restart" && <>
        <button disabled={!!busy} onClick={() => void run({ action: "reconnect" })}>Verbindung erneut bestätigen</button>
        <button disabled={!!busy} onClick={() => void run({ action: "receipt", restart: true })}>Offenen Empfang nach Neustart prüfen</button>
      </>}
      {authenticated && !session && <button disabled={!!busy} onClick={() => void run({ action: "resume" })}>Zugriff erneut prüfen</button>}
      {authenticated && !session && state.offline && <OfflineCopyView copy={state.offline} />}
      {session?.context_only && <ContextPanel context={state.context} busy={!!busy}
        onRead={() => void run({ action: "session_context" })} />}
      {session && diagnostics && <DiagnosticPanel host={session.host} data={diagnostics} busy={!!busy} run={run} />}
      {authenticated && !diagnostics && !session?.selection && !session?.context_only && <button disabled={!!busy} onClick={() => void run({ action: "endpoints" })}>Gerätediagnose öffnen</button>}
      {session && !session.selection && !session.context_only && !diagnostics && <>
        <h2>Posteingang</h2>
        {entries && <Directory entries={entries} busy={!!busy} run={run} />}
        <button disabled={!!busy} onClick={() => void run({ action: "discover" })}>Liste aktualisieren</button>
      </>}
      {session?.view && <Selected key={session.selection} dismissManagement={dismissManagement} dismissEvidence={dismissEvidence} dismissNotebook={dismissNotebook} state={state} session={session} busy={busy} run={run} />}
    </main>
  );
}
