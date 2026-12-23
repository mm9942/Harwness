import { useCallback, useEffect, useRef, useState, type JSX } from "react";

import { isToken, type History, type Session } from "@/lib/assistant";
import { callAssistant } from "@/lib/webClient";
import type { Slot } from "./slot";

// Files and images of a message. They belong to the composer and to single
// messages, so the workspace places `AttachmentBar` and `RecordedFiles` there
// and the slot itself stays empty.
export const attachments: Slot = {};

const de = {
  title: "Dateien für die nächste Nachricht",
  add: "Foto oder Datei hinzufügen",
  recipient: (host: string, provider: string, model: string) =>
    "Geht an " + host + " · Anbieter: " + provider + " · Modell: " + model,
  unreported: "nicht gemeldet",
  images: "Bilder",
  documents: "PDF und Text",
  support: { supported: "werden angenommen", unsupported: "werden vom Modell nicht angenommen", unknown: "unbekannt" },
  limits: (files: number, file: string, total: string) =>
    "Transport- und Speicherschutz: bis zu " + files + " Dateien pro Nachricht, je " + file + ", zusammen " + total
    + ". Wie viele Bilder möglich sind, entscheidet der Anbieter.",
  metadata: "Das verbundene Gerät prüft jede Datei und entfernt Standort und andere versteckte Fotodaten vor dem Hochladen.",
  upload: "Hochladen",
  cancel: "Abbrechen",
  remove: "Entfernen",
  retry: "Erneut prüfen",
  blocked: "Lade alle Dateien hoch oder entferne sie, bevor du sendest.",
  text: "Eine Nachricht mit Dateien braucht auch Text.",
  cancelled: "Hochladen abgebrochen. Unfertige Dateien wurden entfernt. Es wurde nichts gesendet.",
  unavailable: "Dateien sind gerade nicht verfügbar. Textnachrichten funktionieren weiterhin.",
  stalled: "Die Verbindung zum Server ist unterbrochen. Hochladen setzt an der letzten bestätigten Stelle fort.",
  waiting: "Wartet auf die Prüfung",
  checking: "Wird an das verbundene Gerät übergeben",
  checked: "Geprüft · noch nicht hochgeladen",
  uploading: "Wird hochgeladen",
  ready: "Hochgeladen",
  interrupted: "Die Übergabe wurde unterbrochen. Entferne die Datei und füge sie erneut hinzu.",
  unreadable: "Die Datei konnte nicht gelesen werden.",
  more: (count: number) => "+" + count + " weitere",
  unknown: "Dateien unbekannt",
  progress: (name: string) => "Fortschritt von " + name,
};

const media: Record<string, string> = {
  png: "PNG-Bild", jpeg: "JPEG-Bild", webp: "WebP-Bild", pdf: "PDF", text: "Text",
};
const missing: Record<string, string> = { removed: "entfernt", unreadable: "nicht lesbar" };

// Why the connected device did not take a file. Nothing left it.
const issues: Record<string, string> = {
  unavailable: "Die Datei passt nicht zu ihrer angekündigten Größe.",
  empty: "Die Datei ist leer.",
  too_large: "Die Datei ist zu groß.",
  unsupported: "Dieser Dateityp kann nicht gesendet werden. Möglich sind PNG, JPEG, WebP, PDF und Text.",
  damaged: "Dieses Bild ist beschädigt. Seine Standortdaten lassen sich nicht entfernen, deshalb wird es nicht gesendet.",
  too_many: "Eine Nachricht trägt nicht noch mehr Dateien. Diese Grenze schützt die Übertragung.",
  total_too_large: "Die Dateien sind zusammen zu groß für eine Nachricht.",
};

// Why the server refused a file. Nothing was sent to the assistant.
const refusals: Record<string, string> = {
  unsupported_media: "Der Server nimmt diesen Dateityp nicht an.",
  unsupported_by_model: "Das gewählte Modell nimmt diese Datei nicht an. Wähle ein anderes Modell oder entferne die Datei.",
  content_mismatch: "Der Inhalt passt nicht zum Dateityp.",
  digest_mismatch: "Die Datei kam verändert an. Lade sie erneut hoch.",
  too_large: "Die Datei ist zu groß für den Server.",
  offset_mismatch: "Die Übertragung hat ihre Stelle verloren. Lade die Datei erneut hoch.",
  expired: "Die Übertragung ist abgelaufen. Lade die Datei erneut hoch.",
  unavailable: "Der Server hat diese Datei nicht mehr. Lade sie erneut hoch.",
  storage_full: "Der Dateispeicher des Servers ist voll.",
};

// One part fits the request limit of the bridge as base64.
const partBytes = 45_000;
// A server without the function has no files to miss.
const none: ReadonlySet<string> = new Set();
// Requests in a row that moved nothing before a transfer pauses.
const maxIdle = 3;

type Support = "supported" | "unsupported" | "unknown";
type BridgeFile = {
  file: string; name: string; media: string | null; bytes: number;
  offset: number; confirmed: number; ready: boolean;
};
type Offer = {
  host: string; can_send: boolean; provider: string | null; model: string | null;
  images: Support; documents: Support;
  limits: { files: number; file_bytes: number; total_bytes: number };
  files: BridgeFile[];
};
type RecordedFile = { name: string; media: string; bytes: number; missing: string | null };
export type Recorded = { count: number; files: RecordedFile[] };

/** What a send reported beside its outcome. Absent parts are unknown. */
export type Delivery = {
  reason?: string; file?: string;
  provider_error?: { provider: string; status?: number; message?: string };
};

/** One file of the page. `handle` is known once the bridge accepted it. */
type LocalFile = {
  key: number; name: string; bytes: number; handle?: string; media?: string;
  staged: number; confirmed: number; ready: boolean; problem?: string;
  source?: File; preview?: string;
};

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
}

function count(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function word(value: unknown): value is string {
  return typeof value === "string" && !!value;
}

function known(words: Record<string, string>, value: unknown): value is string {
  return typeof value === "string" && Object.hasOwn(words, value);
}

function support(value: unknown): value is Support {
  return known(de.support, value);
}

function readFile(data: unknown): BridgeFile | undefined {
  const row = record(data);
  if (!row || !isToken(row.file) || typeof row.name !== "string" || !(row.media === null || known(media, row.media))
    || !count(row.bytes) || !count(row.offset) || !count(row.confirmed) || typeof row.ready !== "boolean") return;
  return row as BridgeFile;
}

function readOffer(data: unknown): Offer | undefined {
  const offer = record(data);
  const limits = record(offer?.limits);
  if (offer?.status !== "open" || !word(offer.host) || typeof offer.can_send !== "boolean"
    || !(offer.provider === null || word(offer.provider)) || !(offer.model === null || word(offer.model))
    || !support(offer.images) || !support(offer.documents)
    || !limits || !count(limits.files) || !count(limits.file_bytes) || !count(limits.total_bytes)
    || !Array.isArray(offer.files) || !offer.files.every(readFile)) return;
  return offer as Offer;
}

function readRecorded(data: unknown): Map<string, Recorded> | undefined {
  const answer = record(data);
  if (answer?.status !== "recorded" || !Array.isArray(answer.messages)) return;
  const found = new Map<string, Recorded>();
  for (const value of answer.messages) {
    const row = record(value);
    if (!row || !word(row.id) || !count(row.count) || !Array.isArray(row.files) || row.files.length > row.count) return;
    for (const entry of row.files) {
      const file = record(entry);
      if (!file || typeof file.name !== "string" || !known(media, file.media) || !count(file.bytes)
        || !(file.missing === null || known(missing, file.missing))) return;
    }
    found.set(row.id, { count: row.count, files: row.files as RecordedFile[] });
  }
  return found;
}

/** `undefined` means that nothing readable was reported. This never throws. */
export function readDelivery(data: unknown): Delivery | undefined {
  const found = record(data);
  if (!found) return;
  const delivery: Delivery = {};
  if (word(found.reason)) delivery.reason = found.reason;
  if (isToken(found.file)) delivery.file = found.file;
  const error = record(found.provider_error);
  if (error && word(error.provider)) {
    delivery.provider_error = {
      provider: error.provider,
      ...(count(error.status) && error.status > 0 ? { status: error.status } : {}),
      ...(word(error.message) ? { message: error.message } : {}),
    };
  }
  return Object.keys(delivery).length ? delivery : undefined;
}

/** The refusal in plain words. A missing part of it stays absent. */
export function attachmentNotice(delivery: Delivery | undefined): string | undefined {
  const error = delivery?.provider_error;
  if (error) {
    return error.provider + " hat die Anfrage abgelehnt"
      + (error.status === undefined ? "" : " (HTTP " + error.status + ")")
      + (error.message === undefined ? "." : ": " + error.message);
  }
  return known(refusals, delivery?.reason) ? refusals[delivery!.reason!] : undefined;
}

function size(bytes: number) {
  const text = (value: number, digits: number) => value.toLocaleString("de", { maximumFractionDigits: digits });
  if (bytes < 1024) return text(bytes, 0) + " Bytes";
  if (bytes < 1024 * 1024) return text(Math.ceil(bytes / 1024), 0) + " KiB";
  return text(bytes / 1024 / 1024, 1) + " MiB";
}

function base64(bytes: Uint8Array) {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

function pause(ms: number, signal: AbortSignal) {
  return new Promise<void>(done => {
    if (signal.aborted) { done(); return; }
    const timer = window.setTimeout(done, ms);
    signal.addEventListener("abort", () => { window.clearTimeout(timer); done(); }, { once: true });
  });
}

type Props = {
  session: Session; history?: History; busy: boolean;
  /** Outcome of the last command, for the files of an own message. */
  notice?: string;
  /** A request here occupies the device. A send would be refused then. */
  opening: (now: boolean) => void;
};

export type Attachments = {
  offer?: Offer; files: readonly LocalFile[]; recorded: ReadonlyMap<string, Recorded>;
  /** User messages whose files could not be read. */
  unread: ReadonlySet<string>;
  note?: string; failed: boolean; working: boolean;
  /** At least one file cannot be named by a message yet. */
  blocked: boolean;
  handles: string[];
  add: (chosen: readonly File[]) => void; upload: () => void; cancel: () => void;
  remove: (key: number) => void; retry: () => void;
  /** Call this right before a message is sent. */
  submitted: () => void;
};

/** Files live in this page and in the memory of the bridge only. Without the
 * function of the server nothing is requested and nothing is shown. */
export function useAttachments({ session, history, busy, notice, opening }: Props): Attachments {
  const { csrf, selection } = session;
  const offered = session.permissions_supported === true && !!selection
    && Array.isArray(session.domains) && session.domains.includes("attachments");
  const [offer, setOffer] = useState<Offer>();
  const [files, setFiles] = useState<readonly LocalFile[]>([]);
  const [recorded, setRecorded] = useState<ReadonlyMap<string, Recorded>>(new Map());
  const [unread, setUnread] = useState<ReadonlySet<string>>(new Set());
  const [note, setNote] = useState<string>();
  const [failed, setFailed] = useState(false);
  const [working, setWorking] = useState(false);
  const list = useRef<readonly LocalFile[]>([]);
  const now = useRef({ busy });
  const visit = useRef<AbortSignal | null>(null);
  const chain = useRef<Promise<void>>(Promise.resolve());
  const waiting = useRef(0);
  const jobs = useRef(new Set<AbortController>());
  const nextKey = useRef(1);
  // Each message is asked for once. One the answer omits stays unknown.
  const asked = useRef(new Set<string>());
  const own = useRef<{ files: boolean; users: Set<string> } | undefined>(undefined);

  useEffect(() => { now.current = { busy }; }, [busy]);

  const put = useCallback((next: readonly LocalFile[]) => {
    for (const file of list.current) {
      if (file.preview && !next.some(other => other.key === file.key)) URL.revokeObjectURL(file.preview);
    }
    list.current = next;
    setFiles(next);
  }, []);
  const patch = useCallback((key: number, part: Partial<LocalFile>) => {
    put(list.current.map(file => file.key === key ? { ...file, ...part } : file));
  }, [put]);

  /** One request. `undefined` is a lost or unreadable answer. Only a refused
   * one is asked again, because the device did not look at it. */
  const ask = useCallback(async (operation: unknown, signal: AbortSignal) => {
    let wait = 500;
    while (!signal.aborted) {
      if (now.current.busy) { await pause(250, signal); continue; }
      const reply = await callAssistant({ action: "domain", domain: "attachments", operation }, csrf, selection, signal)
        .catch(() => undefined);
      if (signal.aborted || !reply) return;
      if (reply.state !== "busy") return reply.state === "ok" ? record(reply.data) : undefined;
      await pause(wait, signal);
      wait = Math.min(wait * 2, 4_000);
    }
    return;
  }, [csrf, selection]);

  /** One job at a time. `cancellable` ones end with the cancel button. */
  const enqueue = useCallback((work: (signal: AbortSignal) => Promise<void>, cancellable = false) => {
    const page = visit.current;
    if (!page || page.aborted) return;
    const controller = new AbortController();
    const stop = () => controller.abort();
    page.addEventListener("abort", stop, { once: true });
    if (cancellable) jobs.current.add(controller);
    waiting.current += 1;
    setWorking(true);
    opening(true);
    chain.current = chain.current.then(async () => {
      if (!controller.signal.aborted) await work(controller.signal);
    }).catch(() => undefined).then(() => {
      page.removeEventListener("abort", stop);
      jobs.current.delete(controller);
      if (page.aborted) return;
      waiting.current -= 1;
      if (waiting.current === 0) { setWorking(false); opening(false); }
    });
  }, [opening]);

  /** Adopts what the bridge really holds, for example after a send. */
  const sync = useCallback(async (signal: AbortSignal) => {
    const answer = await ask({ op: "open" }, signal);
    if (signal.aborted) return;
    if (answer?.status === "unsupported") { setOffer(undefined); setFailed(false); put([]); return; }
    const next = readOffer(answer);
    setFailed(!next);
    if (!next) return;
    setOffer(next);
    const held = new Map(next.files.map(file => [file.file, file]));
    const rows: LocalFile[] = [];
    for (const row of list.current) {
      const file = row.handle === undefined ? undefined : held.get(row.handle);
      if (row.handle !== undefined && !file) continue;
      if (!file) { rows.push(row); continue; }
      held.delete(file.file);
      rows.push({
        ...row, name: file.name, bytes: file.bytes, media: file.media ?? undefined,
        staged: file.offset, confirmed: file.confirmed, ready: file.ready,
      });
    }
    for (const file of held.values()) {
      if (file.media !== null) rows.push({
        key: nextKey.current++, name: file.name, bytes: file.bytes, handle: file.file, media: file.media,
        staged: file.offset, confirmed: file.confirmed, ready: file.ready,
      });
    }
    put(rows);
    // Their answers were lost, so no file of this page belongs to them.
    for (const file of held.values()) if (file.media === null) await ask({ op: "remove", file: file.file }, signal);
  }, [ask, put]);

  /** Hands one file over to the connected device, which checks and cleans it. */
  const stage = useCallback(async (key: number, source: File, signal: AbortSignal) => {
    const begun = await ask({ op: "begin", name: source.name, bytes: source.size }, signal);
    if (signal.aborted) return;
    const refused = (answer: Record<string, unknown> | undefined) =>
      answer?.status === "refused" && known(issues, answer.reason) ? issues[answer.reason] : undefined;
    const row = begun?.status === "staged" ? readFile(begun) : undefined;
    if (!row) {
      patch(key, { problem: refused(begun) ?? de.interrupted, source: undefined });
      // The bridge may have begun it. A second beginning would double it.
      if (!refused(begun)) await sync(signal);
      return;
    }
    const handle = row.file;
    patch(key, { handle });
    let offset = 0;
    let idle = 0;
    while (!signal.aborted) {
      let bytes: Uint8Array;
      try {
        bytes = new Uint8Array(await source.slice(offset, offset + partBytes).arrayBuffer());
      } catch {
        patch(key, { problem: de.unreadable, source: undefined });
        return;
      }
      if (signal.aborted) return;
      const answer = await ask({ op: "part", file: handle, offset, data: base64(bytes) }, signal);
      if (signal.aborted) return;
      const file = answer?.status === "staged" ? readFile(answer) : undefined;
      if (file?.media) {
        patch(key, { name: file.name, bytes: file.bytes, media: file.media, staged: file.offset, source: undefined });
        return;
      }
      if (file && file.offset > offset) {
        offset = file.offset;
        idle = 0;
        patch(key, { staged: offset });
        continue;
      }
      const problem = refused(answer);
      idle += 1;
      if (problem || idle >= maxIdle) {
        // A refused file is gone there already.
        patch(key, { problem: problem ?? de.interrupted, source: undefined, ...(problem ? { handle: undefined } : {}) });
        return;
      }
      // The same part may be repeated. The bridge answers with its position.
      await pause(1_000 * idle, signal);
    }
  }, [ask, patch, sync]);

  /** `false` pauses the other files as well. */
  const transfer = useCallback(async (key: number, handle: string, signal: AbortSignal) => {
    let idle = 0;
    let last = 0;
    patch(key, { problem: undefined });
    while (!signal.aborted) {
      const answer = await ask({ op: "upload", file: handle }, signal);
      if (signal.aborted) return false;
      if (answer?.status === "ready") {
        patch(key, { ready: true, confirmed: list.current.find(file => file.key === key)?.bytes ?? 0 });
        return true;
      }
      if (answer?.status === "refused") {
        patch(key, {
          confirmed: 0,
          problem: known(refusals, answer.reason) ? refusals[answer.reason] : refusals.unavailable,
        });
        return true;
      }
      const confirmed = answer?.status === "receiving" && count(answer.confirmed) ? answer.confirmed : undefined;
      if (confirmed !== undefined) patch(key, { confirmed });
      idle = confirmed !== undefined && confirmed > last ? 0 : idle + 1;
      last = confirmed ?? last;
      if (idle >= maxIdle) { setNote(de.stalled); return false; }
      if (idle) await pause(1_000 * idle, signal);
    }
    return false;
  }, [ask, patch]);

  useEffect(() => {
    if (!offered) return;
    const controller = new AbortController();
    visit.current = controller.signal;
    waiting.current = 0;
    enqueue(sync);
    return () => {
      controller.abort();
      visit.current = null;
      own.current = undefined;
      asked.current = new Set();
      for (const file of list.current) if (file.preview) URL.revokeObjectURL(file.preview);
      list.current = [];
      setFiles([]);
      setOffer(undefined);
      setRecorded(new Map());
      setUnread(new Set());
      setNote(undefined);
      setFailed(false);
      setWorking(false);
      opening(false);
    };
  }, [offered, enqueue, sync, opening]);

  useEffect(() => {
    if (!offered || busy) return;
    const sent = own.current;
    own.current = undefined;
    // The bridge knows which files the message used up.
    if (sent?.files) enqueue(sync);
    const users = (history?.messages ?? []).filter(message => message.role === "user").map(message => message.id);
    const fresh = users.filter(id => !sent?.users.has(id));
    const zero = sent && !sent.files && notice === "completed" && fresh.length === 1 ? fresh[0] : undefined;
    if (zero !== undefined && !asked.current.has(zero)) {
      asked.current.add(zero);
      setRecorded(rows => new Map(rows).set(zero, { count: 0, files: [] }));
    }
    const wanted = users.filter(id => !asked.current.has(id)).slice(-100);
    if (!wanted.length) return;
    wanted.forEach(id => asked.current.add(id));
    enqueue(async signal => {
      const found = readRecorded(await ask({ op: "recorded", messages: wanted }, signal));
      if (signal.aborted) return;
      if (found) setRecorded(rows => new Map([...rows, ...found]));
      const lost = wanted.filter(id => !found?.has(id));
      if (lost.length) setUnread(ids => new Set([...ids, ...lost]));
    });
  }, [offered, busy, history, notice, enqueue, sync, ask]);

  function add(chosen: readonly File[]) {
    setNote(undefined);
    const rows = chosen.map((source): LocalFile => ({
      key: nextKey.current++, name: source.name, bytes: source.size, staged: 0, confirmed: 0, ready: false, source,
      ...(source.type.startsWith("image/") ? { preview: URL.createObjectURL(source) } : {}),
    }));
    put([...list.current, ...rows]);
    for (const row of rows) enqueue(signal => stage(row.key, row.source!, signal), true);
  }
  function upload() {
    setNote(undefined);
    enqueue(async signal => {
      for (const { key, handle, media: type, ready } of list.current) {
        if (handle === undefined || type === undefined || ready) continue;
        if (!await transfer(key, handle, signal)) return;
      }
    }, true);
  }
  function cancel() {
    for (const job of jobs.current) job.abort();
    const open = list.current.filter(file => !file.ready);
    put(list.current.filter(file => file.ready));
    setNote(de.cancelled);
    enqueue(async signal => {
      for (const { handle } of open) if (handle !== undefined) await ask({ op: "remove", file: handle }, signal);
      // Also finds a file whose beginning was still on its way.
      await sync(signal);
    });
  }
  function remove(key: number) {
    const file = list.current.find(row => row.key === key);
    if (!file) return;
    setNote(undefined);
    put(list.current.filter(row => row.key !== key));
    const { handle } = file;
    if (handle !== undefined) enqueue(async signal => { await ask({ op: "remove", file: handle }, signal); });
  }
  function submitted() {
    if (!offered) return;
    own.current = {
      files: list.current.length > 0,
      users: new Set((history?.messages ?? []).filter(message => message.role === "user").map(message => message.id)),
    };
  }
  return {
    offer, files, recorded, unread: offer || failed ? unread : none, note, failed, working,
    blocked: files.some(file => !file.ready),
    handles: files.flatMap(file => file.ready && file.handle !== undefined ? [file.handle] : []),
    add, upload, cancel, remove, retry: () => enqueue(sync), submitted,
  };
}

function status(file: LocalFile, working: boolean) {
  if (file.problem) return file.problem;
  if (file.ready) return de.ready;
  if (file.media === undefined) return file.handle === undefined ? de.waiting : de.checking;
  return working && file.confirmed > 0 ? de.uploading : de.checked;
}

export function AttachmentBar({ attachments: state, disabled }: {
  attachments: Attachments; disabled: boolean;
}): JSX.Element | null {
  const { offer, files, note, failed, working, blocked } = state;
  if (!offer) {
    return failed ? <p>{de.unavailable}{" "}
      <button type="button" disabled={disabled || working} onClick={state.retry}>{de.retry}</button></p> : null;
  }
  // Files on display stay removable when sending them was withdrawn.
  if (!offer.can_send && !files.length) return null;
  const { limits } = offer;
  const waiting = files.some(file => file.media !== undefined && !file.ready);
  const stopped = disabled || working;
  return <aside aria-label={de.title}>
    <label>{de.add}{" "}
      <input type="file" multiple disabled={stopped || !offer.can_send}
        accept="image/png,image/jpeg,image/webp,application/pdf,text/*"
        onChange={event => {
          const chosen = Array.from(event.currentTarget.files ?? []);
          // The same file may be chosen again after it was removed.
          event.currentTarget.value = "";
          if (chosen.length) state.add(chosen);
        }} />
    </label>
    <p><bdi>{de.recipient(offer.host, offer.provider ?? de.unreported, offer.model ?? de.unreported)}</bdi></p>
    <p><small>{de.images}: {de.support[offer.images]} · {de.documents}: {de.support[offer.documents]}</small></p>
    <p><small>{de.limits(limits.files, size(limits.file_bytes), size(limits.total_bytes))}</small></p>
    <p><small>{de.metadata}</small></p>
    {!!files.length && <ul>{files.map(file => {
      const done = file.media === undefined ? file.staged : file.confirmed;
      return <li key={file.key}>
        {file.preview && <img src={file.preview} alt="" width={64} height={64} style={{ objectFit: "cover" }} />}
        {" "}<bdi>{file.name}</bdi>{file.media !== undefined && " · " + media[file.media]} · {size(file.bytes)}
        {" · "}<span role={file.problem ? "alert" : undefined}>{status(file, working)}</span>{" "}
        {!file.ready && !file.problem && file.bytes > 0
          && <progress aria-label={de.progress(file.name)} max={file.bytes} value={Math.min(done, file.bytes)} />}{" "}
        <button type="button" disabled={stopped} aria-label={file.name + " entfernen"}
          onClick={() => state.remove(file.key)}>{de.remove}</button>
      </li>;
    })}</ul>}
    {(waiting || blocked) && <div className="assistant-bar">
      <button type="button" disabled={stopped || !waiting || !offer.can_send} onClick={state.upload}>{de.upload}</button>
      <button type="button" disabled={!working} onClick={state.cancel}>{de.cancel}</button>
    </div>}
    <p role="status" aria-live="polite">{note}</p>
    {!!files.length && <small>{blocked ? de.blocked : de.text}</small>}
  </aside>;
}

/** Files of a recorded message. Only a known zero shows nothing for good. A
 * message that could not be read says so. */
export function RecordedFiles({ files, unread }: {
  files: Recorded | undefined; unread: boolean;
}): JSX.Element | null {
  if (!files) return unread ? <small>{de.unknown}</small> : null;
  if (!files.count) return null;
  const hidden = files.count - files.files.length;
  return <ul aria-label="Dateien dieser Nachricht">
    {files.files.map((file, index) => <li key={index}><small>
      <bdi>{file.name}</bdi> · {media[file.media]} · {size(file.bytes)}
      {file.missing !== null && " · " + missing[file.missing]}
    </small></li>)}
    {hidden > 0 && <li><small>{de.more(hidden)}</small></li>}
  </ul>;
}
