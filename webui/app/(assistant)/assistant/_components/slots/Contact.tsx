import { useEffect, useMemo, useState, type JSX } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { MessageProps, Slot, SlotProps } from "./slot";

// When and how the assistant may reach out. Less contact applies at once. More
// contact is previewed and then confirmed with a code of the enrolled device.
// Time zones, topics and sources are foreign text and only ever rendered as
// text. All messages share one answer with the section, so an answer about a
// message names it.

const modes = ["off", "follow_ups", "personal"] as const;
type Mode = (typeof modes)[number];
type Change =
  | { kind: "mode"; mode: Mode }
  | { kind: "research"; enabled: boolean }
  | { kind: "interval"; hours: number }
  | { kind: "unmute"; topic: string }
  | { kind: "allow_topic"; topic: string }
  | { kind: "withdraw_topic"; topic: string }
  | ({ kind: "look_back_on" } & LookBackSetting)
  | { kind: "look_back_off" };
type LookBackSetting = { from_minute: number; time_zone: string; with_topics: boolean };
type Quiet = { time_zone: string; from_minute: number; until_minute: number };
type Rules = {
  status: "rules"; valid_ms: number; writable: boolean; sharing: string; expected: string;
  mode: Mode; research: boolean; interval_hours: number;
  daily_limit: number | null; weekly_limit: number | null;
  quiet: Quiet | null; paused_until: string | null; topics: number; muted: number;
  unmutable: string[]; next: string | null;
};
type Topic = { id: string; label: string | null; muted: boolean; can_unmute: boolean };
type Source =
  | { kind: "unavailable" }
  | { kind: "memory"; label: string; revision: string }
  | { kind: "conversation"; recorded_at: string }
  | { kind: "web"; name: string; url: string; observed_at: string };
type Review = {
  status: "review"; valid_ms: number; sharing: string; expected: string; change: Change;
  review: string; review_until: string; handle: string;
};
type Reason = {
  status: "reason"; message: string; valid_ms: number; writable: boolean; sharing: string; expected: string;
  contact: keyof typeof kindNames; rule: keyof typeof ruleNames;
  source: Source; topic: Topic | null; sent_at: string;
};
type Offer = {
  id: string; label: string | null; allowed: boolean; muted: boolean; can_allow: boolean; can_withdraw: boolean;
};
// Unknown is not off.
type LookBack =
  | { kind: "unknown" }
  | { kind: "other_device" }
  | { kind: "off"; provider: string | null; model: string | null; can_enable: boolean }
  | { kind: "on"; setting: LookBackSetting; provider: string | null; model: string | null };
type Topics = {
  status: "topics"; valid_ms: number; writable: boolean; sharing: string; expected: string;
  offers: Offer[]; look_back: LookBack; next: string | null;
};
type Answer =
  | Topics
  | Rules
  | Review
  | Reason
  | { status: "applied"; withdrawn: number | null; message?: string }
  | { status: keyof typeof outcomes; message?: string };

const intervals = [24, 48, 72, 168, 720];
const modeNames: Record<Mode, string> = {
  off: "Nur auf Anfrage", follow_ups: "Freigegebene Nachfragen", personal: "Eigene Initiative",
};
const kindNames = {
  topic_question: "Frage zu einem Thema", follow_up: "Anschlussfrage",
  connection: "Verbindung zwischen Themen", research_finding: "Rechercheergebnis",
  suggestion: "Vorschlag", reflection_summary: "Zusammenfassung seiner Reflexion",
};
const ruleNames = {
  single_approval: "Deine Freigabe für dieses Thema", follow_ups: modeNames.follow_ups,
  personal: modeNames.personal, research_initiative: "Recherche ohne Anfrage",
};
const outcomes = {
  unchanged: "Das gilt bereits.",
  conflict: "Die Kontaktregeln haben sich inzwischen geändert. Lade sie neu.",
  protected: "Für dieses Gerät nicht erlaubt, oder ein Schritt fehlt. "
    + "Lege zuerst auf dem Server Ruhezeiten fest und gib dieses Gerät frei.",
  uncertain: "Das Ergebnis ist unbekannt. Lade die Regeln neu, bevor du etwas änderst.",
  unavailable: "Diese Ansicht ist auf dem Server nicht freigegeben oder wird nicht unterstützt.",
  topics_unsupported: "Dieser Server unterstützt Themen auf diesem Gerät noch nicht.",
};

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function filled(value: unknown): string {
  check(typeof value === "string" && value !== "");
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, max: number): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= max);
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
// The host sends a revision as text, because JavaScript would round it.
function digits(value: unknown): string {
  const found = filled(value);
  check(/^(0|[1-9]\d{0,19})$/.test(found));
  return found;
}
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
function hours(value: unknown): number {
  const found = count(value, 720);
  check(found >= 24);
  return found;
}
function mode(value: unknown): Mode {
  const found = modes.find(known => known === value);
  check(found !== undefined);
  return found;
}
function known<T extends object>(names: T, value: unknown): keyof T {
  check(typeof value === "string" && Object.hasOwn(names, value));
  return value as keyof T;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}

// The host leaves an unknown name out.
function optional(value: unknown): string | null {
  return maybe(value ?? null, filled);
}
function readSetting(row: Fields): LookBackSetting {
  return {
    from_minute: count(row.from_minute, 1439), time_zone: filled(row.time_zone), with_topics: flag(row.with_topics),
  };
}
function readOffer(value: unknown): Offer {
  const row = fields(value);
  const offer = {
    id: token(row.id), label: optional(row.label), allowed: flag(row.allowed), muted: flag(row.muted),
    can_allow: flag(row.can_allow), can_withdraw: flag(row.can_withdraw),
  };
  check(!offer.can_allow || (!offer.allowed && !offer.muted && offer.label !== null));
  check(!offer.can_withdraw || offer.allowed);
  return offer;
}
function readLookBack(value: unknown): LookBack {
  const row = fields(value);
  const named = { provider: optional(row.provider), model: optional(row.model) };
  switch (row.kind) {
    case "unknown": return { kind: "unknown" };
    case "other_device": return { kind: "other_device" };
    case "off": return { kind: "off", ...named, can_enable: flag(row.can_enable) };
    case "on": return { kind: "on", ...named, setting: readSetting(fields(row.setting)) };
    default: throw Error();
  }
}

function readChange(value: unknown): Change {
  const change = fields(value);
  switch (change.kind) {
    case "mode": return { kind: "mode", mode: mode(change.mode) };
    case "research": return { kind: "research", enabled: flag(change.enabled) };
    case "interval": return { kind: "interval", hours: hours(change.hours) };
    case "unmute": return { kind: "unmute", topic: token(change.topic) };
    case "allow_topic": return { kind: "allow_topic", topic: token(change.topic) };
    case "withdraw_topic": return { kind: "withdraw_topic", topic: token(change.topic) };
    case "look_back_on": return { kind: "look_back_on", ...readSetting(change) };
    case "look_back_off": return { kind: "look_back_off" };
    default: throw Error();
  }
}

function readTopic(value: unknown): Topic {
  const topic = fields(value);
  const muted = flag(topic.muted);
  const can_unmute = flag(topic.can_unmute);
  check(muted || !can_unmute);
  return { id: token(topic.id), label: maybe(topic.label, filled), muted, can_unmute };
}

function readSource(value: unknown): Source {
  const source = fields(value);
  switch (source.kind) {
    case "unavailable": return { kind: "unavailable" };
    case "memory": return { kind: "memory", label: filled(source.label), revision: digits(source.revision) };
    case "conversation": return { kind: "conversation", recorded_at: date(source.recorded_at) };
    case "web": return {
      kind: "web", name: filled(source.name), url: filled(source.url), observed_at: date(source.observed_at),
    };
    default: throw Error();
  }
}

/** Only an answer about a message names one. */
function about(answer: Fields): { message?: string } {
  return answer.message === undefined ? {} : { message: filled(answer.message) };
}

function readQuiet(value: unknown): Quiet {
  const quiet = fields(value);
  return {
    time_zone: filled(quiet.time_zone),
    from_minute: count(quiet.from_minute, 1439), until_minute: count(quiet.until_minute, 1439),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readContact(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "unchanged":
      case "conflict":
      case "protected":
      case "uncertain":
      case "unavailable":
      case "topics_unsupported":
        return { status: answer.status, ...about(answer) };
      case "applied":
        return {
          status: "applied", withdrawn: maybe(answer.withdrawn, value => count(value, 65_535)), ...about(answer),
        };
      case "reason": {
        const source = readSource(answer.source);
        const topic = maybe(answer.topic, readTopic);
        check(source.kind !== "unavailable" || topic === null);
        return {
          status: "reason", message: filled(answer.message), valid_ms: count(answer.valid_ms, 90_000),
          writable: flag(answer.writable), sharing: digits(answer.sharing), expected: digits(answer.expected),
          contact: known(kindNames, answer.contact), rule: known(ruleNames, answer.rule),
          source, topic, sent_at: date(answer.sent_at),
        };
      }
      case "review":
        return {
          status: "review", valid_ms: count(answer.valid_ms, 90_000),
          sharing: digits(answer.sharing), expected: digits(answer.expected),
          change: readChange(answer.change), review: token(answer.review),
          review_until: date(answer.review_until), handle: token(answer.handle),
        };
      case "topics": {
        const offers: unknown = answer.offers;
        check(Array.isArray(offers) && offers.length <= 16);
        return {
          status: "topics", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), expected: digits(answer.expected),
          offers: offers.map(readOffer), look_back: readLookBack(answer.look_back), next: maybe(answer.next, filled),
        };
      }
      case "rules": {
        const topics = count(answer.topics, 32);
        const muted = count(answer.muted, topics);
        const unmutable: unknown = answer.unmutable;
        check(Array.isArray(unmutable) && unmutable.length <= muted);
        return {
          status: "rules", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), expected: digits(answer.expected),
          mode: mode(answer.mode), research: flag(answer.research), interval_hours: hours(answer.interval_hours),
          daily_limit: maybe(answer.daily_limit, value => count(value, 255)),
          weekly_limit: maybe(answer.weekly_limit, value => count(value, 255)),
          quiet: maybe(answer.quiet, readQuiet), paused_until: maybe(answer.paused_until, date),
          topics, muted, unmutable: unmutable.map(token), next: maybe(answer.next, filled),
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

function raises(rules: Rules, change: Change): boolean {
  switch (change.kind) {
    case "mode": return modes.indexOf(change.mode) > modes.indexOf(rules.mode);
    case "research": return change.enabled && !rules.research;
    case "interval": return change.hours < rules.interval_hours;
    case "unmute": return true;
    // Every change of the topics is previewed.
    case "allow_topic": case "withdraw_topic": case "look_back_on": case "look_back_off": return true;
  }
}

function clock(minute: number): string {
  return `${String(Math.floor(minute / 60)).padStart(2, "0")}:${String(minute % 60).padStart(2, "0")}`;
}

/** The exact effect, shown before the confirmation. */
function effect(change: Change): string {
  switch (change.kind) {
    case "mode": return change.mode === "personal"
      ? "Der Assistent darf zu den von dir erlaubten Themen selbst ein Gespräch beginnen."
      : change.mode === "follow_ups"
        ? "Der Assistent darf zu einzeln freigegebenen Themen nachfragen."
        : "Der Assistent meldet sich nur auf Anfrage.";
    case "research": return change.enabled
      ? "Der Assistent darf eigene Recherche ohne Anfrage teilen. Er erhält dadurch keinen neuen Zugriff."
      : "Der Assistent teilt eigene Recherche nur auf Anfrage.";
    case "interval": return `Der Assistent darf sich nach ${change.hours} Stunden wieder melden.`;
    case "unmute": return "Der Assistent darf dieses Thema wieder ansprechen. "
      + "Zurückgezogene Nachrichten kommen nicht wieder.";
    case "allow_topic": return "Der Assistent darf dieses Thema für eigene Nachrichten wählen. "
      + "Der Kontaktmodus gilt weiter.";
    case "withdraw_topic": return "Der Assistent wählt dieses Thema nicht mehr. "
      + "Wartende Nachrichten aus dieser Erlaubnis werden zurückgezogen.";
    case "look_back_on": return `Einmal am Tag ab ${clock(change.from_minute)} (${change.time_zone}) erhält das Modell `
      + "für den Rückblick neue Nachrichten aus dem Hauptgespräch und den benannten Gesprächen sowie geprüfte Ergebnisse. "
      + (change.with_topics ? "Er liest auch die erlaubten Themen. " : "")
      + "Der Assistent kann dir danach eine Zusammenfassung schicken. Das gilt, bis du es ausschaltest.";
    case "look_back_off": return "Der Assistent blickt nicht mehr zurück. "
      + "Was der Rückblick für sich notiert hat, wird gelöscht.";
  }
}

function Time({ at }: { at: string }) {
  return <time dateTime={at}>
    {new Date(at).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

function Facts({ rules }: { rules: Rules }) {
  const { quiet, paused_until } = rules;
  return <dl className="assistant-facts">
    <div><dt>Kontakt</dt><dd>{modeNames[rules.mode]}</dd></div>
    <div><dt>Recherche ohne Anfrage</dt><dd>{rules.research ? "erlaubt" : "aus"}</dd></div>
    <div><dt>Mindestabstand</dt><dd>{rules.interval_hours} Stunden</dd></div>
    <div><dt>Nachrichten pro Tag</dt><dd>{rules.daily_limit ?? "nicht festgelegt"}</dd></div>
    <div><dt>Nachrichten pro Woche</dt><dd>{rules.weekly_limit ?? "nicht festgelegt"}</dd></div>
    <div><dt>Ruhezeiten</dt><dd>{quiet === null
      ? "Keine ständigen Ruhezeiten. Lege sie auf dem Server fest."
      : <>{clock(quiet.from_minute)}–{clock(quiet.until_minute)} · <bdi>{quiet.time_zone}</bdi></>}</dd></div>
    {paused_until !== null && <div><dt>Pausiert bis</dt><dd><Time at={paused_until} /></dd></div>}
    <div><dt>Themen</dt><dd>{rules.topics === 0
      ? "Noch keine erlaubt."
      : `${rules.topics}, davon stummgeschaltet: ${rules.muted}`}</dd></div>
  </dl>;
}

function choices(rules: Rules): { label: string; change: Change }[] {
  return [
    ...modes.filter(value => value !== rules.mode)
      .map(value => ({ label: `Kontakt: ${modeNames[value]}`, change: { kind: "mode", mode: value } as const })),
    {
      label: rules.research ? "Recherche ohne Anfrage ausschalten" : "Recherche ohne Anfrage erlauben",
      change: { kind: "research", enabled: !rules.research },
    },
    ...intervals.filter(value => value !== rules.interval_hours)
      .map(value => ({
        label: `Mindestens ${value} Stunden warten`, change: { kind: "interval", hours: value } as const,
      })),
    // The host withholds the names here.
    ...rules.unmutable.map((topic, index) => ({
      label: `Stummes Thema ${index + 1} wieder erlauben`, change: { kind: "unmute", topic } as const,
    })),
  ];
}

/** Whether exactly this answer has ended. */
function useExpired(data: unknown, valid_ms: number | undefined): boolean {
  const [expired, setExpired] = useState<unknown>();
  useEffect(() => {
    if (valid_ms === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid_ms);
    return () => window.clearTimeout(timer);
  }, [data, valid_ms]);
  return data !== undefined && data === expired;
}

function Outcome({ answer }: { answer: Exclude<Answer, Rules | Review | Reason | Topics> }) {
  return <p role="status">{answer.status !== "applied" ? outcomes[answer.status]
    : <>Die Kontaktregeln wurden geändert.
      {answer.withdrawn !== null && ` Zurückgezogene wartende Nachrichten: ${answer.withdrawn}.`}</>}</p>;
}

function SourceText({ source }: { source: Source }) {
  switch (source.kind) {
    case "unavailable": return <>nicht mehr verfügbar</>;
    case "memory": return <>Erinnerung <bdi>{source.label}</bdi>, Revision {source.revision}</>;
    case "conversation": return <>Gespräch vom <Time at={source.recorded_at} /></>;
    case "web": return <><bdi>{source.name}</bdi> · <bdi>{source.url}</bdi>, gelesen <Time at={source.observed_at} /></>;
  }
}

function LookBackText({ state }: { state: LookBack }) {
  switch (state.kind) {
    case "unknown": return <>gerade nicht lesbar</>;
    case "other_device": return <>von einem anderen Gerät eingeschaltet</>;
    case "off": return <>aus</>;
    case "on": return <>ab {clock(state.setting.from_minute)}, <bdi>{state.setting.time_zone}</bdi>
      {state.setting.with_topics && " · liest auch die erlaubten Themen"}</>;
  }
}

function TopicList({ topics, wait, onChange, onMore }: {
  topics: Topics; wait: boolean; onChange: (change: Change, offer?: Offer) => void; onMore: (after: string) => void;
}): JSX.Element {
  const { look_back, next } = topics;
  const named = look_back.kind === "on" || look_back.kind === "off" ? look_back : null;
  return <>
    {topics.offers.length === 0
      && <p>Keine Themen. Gib zuerst auf dem Server einer Erinnerung das Kontaktrecht für dieses Gerät.</p>}
    <ul>{topics.offers.map(offer => <li key={offer.id}>
      <bdi>{offer.label ?? "Thema ohne verfügbare Quelle"}</bdi>
      {offer.muted ? ": stummgeschaltet " : offer.allowed ? ": erlaubt " : ": nicht erlaubt "}
      {offer.can_allow && <button disabled={wait}
        onClick={() => onChange({ kind: "allow_topic", topic: offer.id }, offer)}>Erlauben</button>}
      {offer.can_withdraw && <button disabled={wait}
        onClick={() => onChange({ kind: "withdraw_topic", topic: offer.id }, offer)}>Zurückziehen</button>}
    </li>)}</ul>
    {next !== null && <div className="assistant-bar">
      <button disabled={wait} onClick={() => onMore(next)}>Weitere Themen</button>
    </div>}
    <dl className="assistant-facts">
      <div><dt>Täglicher Rückblick</dt><dd><LookBackText state={look_back} /></dd></div>
      {named !== null && named.model !== null && named.provider !== null && <div>
        <dt>Modell für den Rückblick</dt><dd><bdi>{named.model}</bdi> (<bdi>{named.provider}</bdi>)</dd>
      </div>}
    </dl>
    <div className="assistant-bar">
      {look_back.kind === "off" && look_back.can_enable && <button disabled={wait} onClick={() => onChange({
        kind: "look_back_on", from_minute: 240, with_topics: false,
        time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC",
      })}>Täglich ab {clock(240)} zurückblicken</button>}
      {look_back.kind === "on" && topics.writable && <button disabled={wait}
        onClick={() => onChange({ kind: "look_back_off" })}>Täglichen Rückblick ausschalten</button>}
    </div>
    {!topics.writable && <p>Dieses Gerät darf die Regeln nur ansehen.</p>}
  </>;
}

function Opening({ session, state, busy, run, message }: MessageProps): JSX.Element {
  const data = state.domains?.contact;
  const found = useMemo(() => readContact(data), [data]);
  const answer = found && "message" in found && found.message === message.id ? found : undefined;
  const reason = answer?.status === "reason" ? answer : undefined;
  const expired = useExpired(data, reason?.valid_ms);
  const wait = busy || session.pending;
  const send = (operation: Record<string, unknown>) => {
    void run({ action: "domain", domain: "contact", operation });
  };
  const topic = reason?.topic ?? null;
  return <div role="group" aria-label="Nachricht des Assistenten">
    <div className="assistant-bar">
      <button disabled={wait} onClick={() => send({ op: "why", message: message.id })}>Warum das?</button>
      <button disabled={wait} onClick={() => send({ op: "feedback", message: message.id, wish: "mute" })}>
        Thema stummschalten
      </button>
      <button disabled={wait} onClick={() => send({ op: "feedback", message: message.id, wish: "less_often" })}>
        Seltener melden
      </button>
    </div>
    {answer && answer.status !== "reason" && <Outcome answer={answer} />}
    {reason && expired && <p role="status">Die Ansicht ist nicht mehr aktuell.</p>}
    {reason && !expired && <>
      <dl className="assistant-facts">
        <div><dt>Anlass</dt><dd>{kindNames[reason.contact]}</dd></div>
        <div><dt>Thema</dt><dd>{topic === null || topic.label === null
          ? "nicht mehr verfügbar"
          : <><bdi>{topic.label}</bdi>{topic.muted && " · stummgeschaltet"}</>}</dd></div>
        <div><dt>Quelle</dt><dd><SourceText source={reason.source} /></dd></div>
        <div><dt>Erlaubt durch</dt><dd>{ruleNames[reason.rule]}</dd></div>
        <div><dt>Gesendet</dt><dd><Time at={reason.sent_at} /></dd></div>
      </dl>
      {topic?.can_unmute && reason.writable && <div className="assistant-bar">
        <button disabled={wait} onClick={() => send({
          op: "preview", sharing: reason.sharing, expected: reason.expected,
          change: { kind: "unmute", topic: topic.id },
        })}>Thema wieder erlauben</button>
        <small>Prüfe und bestätige die Änderung danach unter „Kontaktregeln“.</small>
      </div>}
    </>}
  </div>;
}

function ContactMessage(props: MessageProps): JSX.Element | null {
  return props.message.opening ? <Opening {...props} /> : null;
}

function Contact({ session, state, busy, run }: SlotProps): JSX.Element {
  const [chosen, setChosen] = useState<Offer>(); // Only names the topic in the confirmation.
  const data = state.domains?.contact;
  const answer = useMemo(() => readContact(data), [data]);
  const expired = useExpired(
    data, answer?.status === "rules" || answer?.status === "review" || answer?.status === "topics"
      ? answer.valid_ms : undefined,
  );
  const wait = busy || session.pending;
  const send = (operation: Record<string, unknown>, code?: string) => {
    void run({ action: "domain", domain: "contact", operation }, code);
  };
  const read = (sharing: string | null, after: string | null) => send({ op: "inspect", sharing, after });
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={wait} onClick={() => read(null, null)}>{label}</button>
  </div>;

  const readTopics = (sharing: string, after: string | null) => send({ op: "topics", sharing, after });

  if (data === undefined) return load("Kontaktregeln anzeigen");
  if (!answer) return <><p role="status">Die Antwort konnte nicht gelesen werden.</p>{load("Neu laden")}</>;
  // An answer about a message is shown at that message only.
  if (answer.status === "reason" || ("message" in answer && answer.message !== undefined)) {
    return load("Kontaktregeln anzeigen");
  }
  if (answer.status !== "rules" && answer.status !== "review" && answer.status !== "topics") return <>
    <Outcome answer={answer} />
    {load("Neu laden")}
  </>;
  if (expired) return <>
    <p role="status">Die Ansicht ist nicht mehr aktuell.</p>
    {load("Neu laden")}
  </>;
  if (answer.status === "topics") {
    const { sharing, expected } = answer;
    return <>
      <TopicList topics={answer} wait={wait} onMore={after => readTopics(sharing, after)}
        onChange={(change, offer) => {
          setChosen(offer);
          send({ op: "preview", sharing, expected, change });
        }} />
      {load("Zurück zu den Kontaktregeln")}
    </>;
  }
  if (answer.status === "review") {
    const { sharing, expected, change, review, review_until, handle } = answer;
    const less = change.kind === "withdraw_topic" || change.kind === "look_back_off";
    const named = "topic" in change && chosen?.id === change.topic ? chosen.label : null;
    return <div role="group" aria-label={less ? "Änderung bestätigen" : "Mehr Kontakt erlauben"}>
      {named !== null && <p>Thema: <bdi>{named}</bdi></p>}
      <p>{effect(change)}{!less && " Ruhezeiten und Grenzen gelten weiter."}</p>
      <p>Prüfsumme <code>{handle}</code></p>
      <CodeForm review={handle} host={session.host} label={less ? "Übernehmen" : "Erlauben"} disabled={wait}
        onCode={code => send({ op: "apply", sharing, expected, change, review, review_until, handle }, code)} />
      <div className="assistant-bar">
        <button disabled={wait} onClick={() => read(null, null)}>Verwerfen</button>
      </div>
    </div>;
  }
  return <>
    <Facts rules={answer} />
    <p>Gewünschte Erinnerungen kommen unabhängig von diesen Regeln.
      {!answer.writable && " Dieses Gerät darf die Regeln nur ansehen."}</p>
    {answer.writable && <div className="assistant-bar">
      {choices(answer).map(({ label, change }) => <button key={label} disabled={wait} onClick={() => send({
        op: raises(answer, change) ? "preview" : "reduce",
        sharing: answer.sharing, expected: answer.expected, change,
      })}>{label}</button>)}
    </div>}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => read(answer.sharing, answer.next)}>
        Weitere Themen
      </button>}
      <button disabled={wait} onClick={() => readTopics(answer.sharing, null)}>Themen und täglicher Rückblick</button>
      <button disabled={wait} onClick={() => read(null, null)}>Neu laden</button>
    </div>
  </>;
}

export const contact: Slot = {
  message: ContactMessage, section: { label: "Kontaktregeln", View: Contact },
};
