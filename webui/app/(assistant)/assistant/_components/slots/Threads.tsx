import { useCallback, useState, type FormEvent, type JSX, type SetStateAction } from "react";

import type { Thread, ThreadChange, Threads } from "@/lib/assistant";
import type { Slot, SlotProps } from "./slot";

// Separate conversations with one assistant. The bridge keeps the one on
// display, every receipt and every revision. Names are foreign text and only
// ever rendered as text. A change is previewed first and sent once.

const main = "Hauptgespräch";
const outcomes: Record<string, string> = {
  switched: "Das Gespräch ist geöffnet.",
  not_remembered: "Das Gespräch ist geöffnet. Der Server hat sich diese Auswahl nicht gemerkt.",
  archived: "Dieses Gespräch ist archiviert. Stelle es zuerst wieder her.",
  gone: "Dieses Gespräch gibt es auf dem Server nicht mehr.",
  created: "Das Gespräch ist angelegt.",
  renamed: "Der neue Name ist gespeichert.",
  archived_done: "Das Gespräch ist archiviert.",
  restored: "Das Gespräch ist wiederhergestellt.",
  pending: "In diesem Gespräch ist noch ein Empfang offen. Kläre ihn zuerst.",
  too_many: "Es gibt schon zu viele Gespräche. Es wurde nichts gespeichert.",
  changed: "Die Gespräche haben sich auf dem Server geändert. Diese Änderung wurde nicht gespeichert.",
  protected: "Dieses Gerät darf Gespräche nur lesen. Es wurde nichts gespeichert.",
  expired: "Die Zeit für diese Bestätigung ist abgelaufen. Es wurde nichts gespeichert.",
  uncertain: "Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein. Prüfe die Liste. Sie wird nicht erneut gesendet.",
  acknowledged: "Der Beleg ist entfernt.",
  unavailable: "Die Liste der Gespräche ist gerade nicht erreichbar.",
};

/** One value for each conversation, so that a draft or a choice never follows
 * into another one. It lives only as long as this page. */
export function useConversationState<T>(conversation: string, initial: T): [T, (next: SetStateAction<T>) => void] {
  const [first] = useState(() => initial);
  const [values, setValues] = useState<ReadonlyMap<string, T>>(() => new Map());
  const set = useCallback((next: SetStateAction<T>) => setValues(known => {
    const former = known.has(conversation) ? known.get(conversation) as T : first;
    const value = typeof next === "function" ? (next as (former: T) => T)(former) : next;
    return new Map(known).set(conversation, value);
  }), [conversation, first]);
  return [values.has(conversation) ? values.get(conversation) as T : first, set];
}

function Name({ rows, thread }: { rows: readonly Thread[]; thread: string }): JSX.Element {
  const name = rows.find(row => row.thread === thread)?.name;
  return name ? <bdi>{name}</bdi> : <>Unbekanntes Gespräch</>;
}

function Question({ rows, change }: { rows: readonly Thread[]; change: ThreadChange }): JSX.Element {
  switch (change.kind) {
    case "create": return <p>„<bdi>{change.name}</bdi>“ anlegen und öffnen?</p>;
    case "rename": return <p>„<Name rows={rows} thread={change.thread} />“ in „<bdi>{change.name}</bdi>“ umbenennen?</p>;
    case "archive": return <p>„<Name rows={rows} thread={change.thread} />“ archivieren? Dabei wird nichts gelöscht.
      Du kannst das Gespräch später wiederherstellen.</p>;
    case "restore": return <p>„<Name rows={rows} thread={change.thread} />“ wiederherstellen?</p>;
  }
}

/** Only asks the server for a preview. */
function NameForm({ initial, label, disabled, onName, onCancel }: {
  initial: string; label: string; disabled: boolean; onName: (name: string) => void; onCancel: () => void;
}): JSX.Element {
  const [text, setText] = useState(initial);
  const name = text.trim();
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!disabled && name && name !== initial) onName(name);
  }
  return <form onSubmit={submit}>
    <label>{label}
      <input type="text" autoComplete="off" maxLength={80} value={text} disabled={disabled}
        onChange={event => setText(event.currentTarget.value)} />
    </label>
    <div className="assistant-bar">
      <button type="submit" disabled={disabled || !name || name === initial}>Prüfen</button>
      <button type="button" disabled={disabled} onClick={onCancel}>Abbrechen</button>
    </div>
  </form>;
}

type Form = { kind: "create" } | { kind: "rename"; thread: string; name: string };

function ThreadList({ threads, busy, send, onSwitch }: {
  threads: Threads; busy: boolean; send: (operation: unknown) => void; onSwitch: (thread: string | null) => void;
}): JSX.Element {
  const [form, setForm] = useState<Form>();
  const { rows, current, writable } = threads;
  const preview = (change: ThreadChange) => {
    setForm(undefined);
    send({ op: "preview", change });
  };
  const marks = (row: Thread) => <>{row.thread === current && " · Geöffnet"}{row.pending && " · Empfang offen"}</>;
  const archived = rows.filter(row => row.archived);
  return <div role="group" aria-label="Gespräche" style={{ flexBasis: "100%" }}>
    <ul>
      {rows.filter(row => !row.archived).map(row => <li key={row.thread ?? ""}>
        <bdi>{row.name ?? main}</bdi>{marks(row)}
        <div className="assistant-bar">
          {row.thread !== current && <button disabled={busy} onClick={() => onSwitch(row.thread)}>Öffnen</button>}
          {writable && row.thread !== null && <>
            <button disabled={busy}
              onClick={() => setForm({ kind: "rename", thread: row.thread!, name: row.name ?? "" })}>Umbenennen</button>
            <button disabled={busy || row.pending}
              onClick={() => preview({ kind: "archive", thread: row.thread! })}>Archivieren</button>
          </>}
        </div>
      </li>)}
    </ul>
    {!writable && <p>Dieses Gerät darf Gespräche nur lesen.</p>}
    {writable && !form && <button disabled={busy} onClick={() => setForm({ kind: "create" })}>Neues Gespräch</button>}
    {writable && form?.kind === "create" && <NameForm key="create" initial="" label="Name des neuen Gesprächs"
      disabled={busy} onCancel={() => setForm(undefined)} onName={name => preview({ kind: "create", name })} />}
    {writable && form?.kind === "rename" && <NameForm key={form.thread} initial={form.name} label="Neuer Name"
      disabled={busy} onCancel={() => setForm(undefined)}
      onName={name => preview({ kind: "rename", thread: form.thread, name })} />}
    {archived.length > 0 && <details>
      <summary>Archivierte Gespräche</summary>
      <p>Stelle ein archiviertes Gespräch wieder her, bevor du es öffnest.</p>
      <ul>
        {archived.map(row => <li key={row.thread}>
          <bdi>{row.name}</bdi>{marks(row)}{" "}
          {writable && <button disabled={busy}
            onClick={() => preview({ kind: "restore", thread: row.thread! })}>Wiederherstellen</button>}
        </li>)}
      </ul>
    </details>}
  </div>;
}

function ThreadBar({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const [open, setOpen] = useState(false);
  // An answered confirmation never shows again, whatever became of it.
  const [answered, setAnswered] = useState<string>();
  const { threads } = state;
  if (!threads) return null;
  const { rows, current, outcome } = threads;
  const review = threads.review?.review === answered ? undefined : threads.review;
  const send = (operation: unknown) => void run({ action: "domain", domain: "threads", operation });
  return <>
    {current !== null && <strong><Name rows={rows} thread={current} /></strong>}
    <button disabled={busy} aria-expanded={open} onClick={() => {
      setOpen(!open);
      if (!open) send({ op: "open" });
    }}>Gespräche</button>
    {outcome && <span role="status">{Object.hasOwn(outcomes, outcome) ? outcomes[outcome]
      : "Der Server hat eine unbekannte Antwort gegeben. Prüfe die Liste."}</span>}
    {current !== null && <small>Dieses Gespräch nimmt noch keine Dateien an und nutzt keine Werkzeuge.</small>}
    {current !== null && session.pending && <div role="group" aria-label="Offener Empfang">
      <p>Der Server kann den Empfang in diesem Gespräch nicht bestätigen. Prüfe den Verlauf.</p>
      <button disabled={busy} onClick={() => send({ op: "acknowledge" })}>Beleg entfernen</button>
    </div>}
    {open && review && <div role="group" aria-label="Änderung bestätigen" style={{ flexBasis: "100%" }}>
      <Question rows={rows} change={review.change} />
      <div className="assistant-bar">
        <button disabled={busy} onClick={() => {
          setAnswered(review.review);
          send({ op: "apply", review: review.review });
        }}>Speichern</button>
        <button disabled={busy} onClick={() => setAnswered(review.review)}>Abbrechen</button>
      </div>
    </div>}
    {open && !review && <ThreadList threads={threads} busy={busy} send={send} onSwitch={thread => {
      setOpen(false);
      send({ op: "switch", thread });
    }} />}
  </>;
}

export const threads: Slot = { header: ThreadBar };
