import { useEffect, useMemo, useRef, useState, type JSX, type ReactNode } from "react";

import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Adding, updating or retiring an assistant of the same owner. The bridge
// previews every change and sends it once. An unknown outcome is shown as
// unknown and can only be checked. Names, descriptions and values of a
// definition are foreign text and only ever rendered as text.

const areas = [
  "device_grants", "peer_grants", "groups", "triggers", "outreach",
  "defense", "shared", "exports", "recovery",
] as const;
type Area = (typeof areas)[number];
const states = ["queued", "running", "waiting", "uncertain"] as const;
type WorkState = (typeof states)[number];
const reasons = [
  "definition_not_installed", "name_not_allowed", "model_not_offered", "not_paused",
  "inventory_incomplete", "too_many_instances", "not_supported",
] as const;
type Reason = (typeof reasons)[number];
const storages = ["primary", "independent"] as const;
type Storage = (typeof storages)[number];
const personaFields = [
  "name", "self_description", "gender", "pronouns", "form_of_address", "user_form_of_address",
  "language", "age", "traits", "humor", "communication_style", "working_style", "interests",
  "relationship_style", "initiative", "anniversary",
] as const;
type PersonaField = (typeof personaFields)[number];
const initiatives = ["reactive", "proactive"] as const;
const anniversaries = ["off", "notify"] as const;
const leaps = ["february_28", "march_1"] as const;
type Leap = (typeof leaps)[number];
const effects = ["created", "updated", "retired", "changed"] as const;
type Effect = (typeof effects)[number];

type Definition = { definition: string; id: string; name: string; description: string | null };
type Assistant = {
  assistant: string; name: string | null; instance: string; paused: boolean;
  // The speaking assistant can only be updated here. `update` names the
  // definition with the new content.
  current: boolean; update: string | null;
};
type Age =
  | { mode: "unspecified" }
  | { mode: "fixed"; years: number }
  | { mode: "birth_date"; birth_date: string; time_zone: string; leap_day: Leap }
  | {
    mode: "anchored"; years: number; as_of_local_date: string;
    birthday: { month: number; day: number } | null; time_zone: string; leap_day: Leap;
  };
type PersonaValue =
  | { kind: "text"; text: string }
  | { kind: "labels"; labels: string[] }
  | { kind: "age"; age: Age }
  | { kind: "initiative"; initiative: (typeof initiatives)[number] }
  | { kind: "anniversary"; anniversary: (typeof anniversaries)[number] };
// Null means that the definition does not state the value.
type PersonaRow = {
  field: PersonaField; language: string | null; previous: PersonaValue | null; current: PersonaValue | null;
};
type PolicyRow = { name: string; previous: string | null; current: string | null };
type Update = {
  kind: "update"; assistant: string; from: string; to: string; persona: PersonaRow[]; policy: PolicyRow[];
  tools_added: string[]; tools_removed: string[]; disclosures_ended: number; grants_ended: number;
};
type Work = { work: string | null; state: WorkState; keep_only: boolean };
type Inventory = {
  // Null is an unknown number, never zero.
  open_work: Work[]; open_work_total: number | null;
  areas: { area: Area; count: number | null }[]; complete: boolean;
};
type Change =
  | { kind: "create"; definition: string; name: string; storage: Storage }
  | Update
  | ({ kind: "retire"; assistant: string; end: string[] } & Inventory);
type View = {
  status: "view"; valid_ms: number; definitions: Definition[]; next: string | null;
  assistants: Assistant[]; pending: boolean;
};
type Loss = { status: "inventory"; valid_ms: number; assistant: string } & Inventory;
type Review = { status: "review"; valid_ms: number; review: string; fingerprint: string; change: Change };
type Interrupted = { status: "interrupted"; valid_ms: number; review: string; fingerprint: string };
const plain = [
  "in_progress", "stopped", "unknown", "changed", "protected", "update_right", "uncertain",
  "no_right", "not_offered", "unavailable",
] as const;
export type Provisioning =
  | View | Loss | Review | Interrupted
  | { status: "applied"; instance: string; effect: Effect }
  | { status: "refused"; reason: Reason }
  | { status: (typeof plain)[number] };

type Wish =
  | { kind: "create"; definition: string; name: string }
  | { kind: "update"; assistant: string; definition: string }
  | { kind: "retire"; assistant: string; end: string[] };

const t = {
  intro: "Lege eine weitere persönliche UIA an, stelle eine auf die neue Fassung ihrer Definition um oder lege eine pausierte endgültig still.",
  open: "Ansehen",
  again: "Erneut öffnen",
  back: "Zurück",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  stale: "Dieser Stand ist nicht mehr ganz aktuell. Vor jeder Änderung wird neu geprüft.",
  add: "Neue UIA",
  noDefinitions: "Auf dem Server ist keine Definition für eine persönliche UIA installiert.",
  more: "Weitere Definitionen",
  choose: "Mit dieser Definition anlegen",
  name: "Name",
  check: "Auf dem Server prüfen",
  noModel: "Die neue UIA hat noch kein Modell, und kein Gerät darf mit ihr sprechen. Beides gibst du danach einzeln auf dem Server frei.",
  afterRestart: "Die neue UIA erscheint erst nach dem nächsten Start des Gateways.",
  speaking: "Diese UIA",
  manage: "Zum Umbenennen oder Pausieren öffnest du die UIA. Der Name steht in ihrer Persönlichkeit, das Pausieren in ihren Details.",
  update: "Aktualisierung ansehen",
  updateReady: "Auf dem Server ist eine neue Fassung ihrer Definition installiert.",
  revision: "Fassung",
  before: "Vorher",
  after: "Danach",
  persona: "Persönlichkeit in der Definition",
  policy: "Einstellungen in der Definition",
  notSet: "Nicht gesetzt",
  emptyList: "Bewusst leer",
  toolsAdded: "Neue Werkzeuge",
  toolsRemoved: "Entfernte Werkzeuge",
  memoriesEnded: "Freigaben für Erinnerungen, die enden",
  grantsEnded: "Andere Freigaben, die enden",
  atLeast: "Mindestens",
  approveAgain: "Diese Freigaben musst du neu erteilen.",
  updateKeeps: "Gespräch, Verlauf, Notizen, deine Änderungen an der Persönlichkeit und Gelerntes bleiben.",
  updateEffect: "Danach ist die UIA bis zum nächsten Start des Gateways nicht erreichbar. Eine laufende Antwort kann abbrechen.",
  previousUnknown: "Der Server hat den früheren Inhalt dieser Definition nicht mehr. Er kann nicht zeigen, was sich ändert, und unbekannt heißt nicht unverändert.",
  others: "Deine anderen UIAs",
  noOthers: "Du hast keine weitere UIA.",
  noName: "Ohne Namen",
  paused: "Pausiert",
  active: "Aktiv. Pausiere sie zuerst, wenn du sie stilllegen willst.",
  retire: "Stilllegung ansehen",
  loss: "Davon ist betroffen",
  openWork: "Offene Arbeit",
  unknownCount: "Unbekannt",
  noWork: "Keine offene Arbeit.",
  partial: "Nicht alles davon kann hier gezeigt werden.",
  incomplete: "Der Server konnte nicht alles lesen. Unbekannt gilt nicht als leer. Deshalb ist die Stilllegung gesperrt.",
  keep: "Offen lassen",
  end: "Beenden",
  keepOnly: "Dieser Server kann diese Arbeit nicht beenden.",
  keepEffect: "Offen gelassene Arbeit bleibt unverändert. Ein laufender Prozess wird nicht gestoppt.",
  final: "Die Stilllegung ist endgültig. Gerätezugriffe, Freigaben, Zeitpläne und Aufgaben enden. Verlauf, Notizen, Persönlichkeit, Gelerntes, gespeicherte Erinnerungen und Belege bleiben auf dem Server. Es wird nichts gelöscht.",
  review: "Vorschau",
  definition: "Definition",
  storage: "Speicher",
  fingerprint: "Prüfsumme",
  confirm: "Bestätigen",
  expired: "Die Vorschau ist abgelaufen. Prüfe erneut.",
  progress: "Der Server arbeitet noch daran.",
  interrupted: "Die Änderung ist unterbrochen und nicht fertig. Es geht nur weiter, wenn du es bestätigst.",
  resume: "Fortsetzen",
  effect: {
    created: "Die neue UIA ist angelegt. Sie erscheint nach dem nächsten Start des Gateways. Modell und Gerätezugriff gibst du danach einzeln auf dem Server frei.",
    updated: "Die UIA wurde aktualisiert. Nach dem nächsten Start des Gateways ist sie wieder erreichbar.",
    retired: "Die UIA ist endgültig stillgelegt.",
    changed: "Die bestätigte Änderung ist erledigt.",
  } as Record<Effect, string>,
  instance: "Instanz",
  changed: "Der Stand auf dem Server hat sich geändert. Diese Änderung wurde nicht ausgeführt. Öffne die Ansicht erneut.",
  protected: "Der Server erlaubt das gerade nicht. Es wurde nichts geändert.",
  uncertain: "Es ist nicht bestätigt, ob die Änderung angekommen ist. Prüfe den Status. Sende sie nicht erneut.",
  unknown: "Der Server kennt diese Änderung nicht. Sie kann noch ankommen. Prüfe später erneut.",
  status: "Status prüfen",
  last: "Letzte Änderung prüfen",
  updateRight: "Das Recht dieses Geräts umfasst Aktualisierungen noch nicht. Es wurde nichts geändert. Erteile es neu: Führe das auf dem Server aus, prüfe die Vorschau und wiederhole den Befehl mit dem angezeigten --confirm-Wert:",
  noRight: "Dieses Gerät darf keine UIAs anlegen, aktualisieren oder stilllegen. Führe das auf dem Server aus, prüfe die Vorschau und wiederhole den Befehl mit dem angezeigten --confirm-Wert:",
  rightEnd: "Das Recht gilt bis zum Widerruf. Mit „off“ statt „allow“ endet es.",
  deviceId: "<Geräte-ID>",
  notOffered: "Dieser Server bietet diese Funktion nicht an. Er braucht eine neuere harw-Version und ein laufendes Gateway.",
  unavailable: "Die Funktion ist gerade nicht erreichbar.",
  area: {
    device_grants: "Gerätezugriffe", peer_grants: "Freigaben zwischen UIAs", groups: "Gruppen",
    triggers: "Zeitpläne und Auslöser", outreach: "Eigene Kontaktaufnahme",
    defense: "Schutzaufgaben", shared: "Geteilte Erinnerungen",
    exports: "Gespeicherte Daten", recovery: "Daten zur Wiederherstellung",
  } as Record<Area, string>,
  state: {
    queued: "Wartet auf den Start", running: "Läuft", waiting: "Wartet auf eine Antwort",
    uncertain: "Ausgang unklar",
  } as Record<WorkState, string>,
  store: {
    primary: "Erster Speicher dieses Profils", independent: "Eigener Speicher",
  } as Record<Storage, string>,
  reason: {
    definition_not_installed: "Diese Definition ist auf dem Server nicht mehr installiert.",
    name_not_allowed: "Dieser Name ist nicht erlaubt. Wähle einen anderen.",
    model_not_offered: "Ein Modell kann hier nicht gewählt werden.",
    not_paused: "Nur eine andere, pausierte UIA kann stillgelegt werden.",
    inventory_incomplete: "Der Server konnte nicht alles lesen, was betroffen ist.",
    too_many_instances: "Dieses Profil hat keinen Platz für eine weitere UIA.",
    not_supported: "Der Server unterstützt diese Änderung noch nicht.",
  } as Record<Reason, string>,
  field: {
    name: "Name", self_description: "Selbstbeschreibung", gender: "Geschlecht", pronouns: "Pronomen",
    form_of_address: "Anrede der UIA", user_form_of_address: "Anrede für dich", language: "Sprache",
    age: "Alter", traits: "Eigenschaften", humor: "Humor", communication_style: "Kommunikationsstil",
    working_style: "Arbeitsstil", interests: "Interessen", relationship_style: "Beziehungsstil",
    initiative: "Initiative", anniversary: "Jahrestag",
  } as Record<PersonaField, string>,
  initiative: {
    reactive: "Wartet auf deine Anfrage", proactive: "Macht eigene Vorschläge",
  } as Record<(typeof initiatives)[number], string>,
  anniversary: {
    off: "Kein Hinweis", notify: "Hinweis gewünscht",
  } as Record<(typeof anniversaries)[number], string>,
  leap: {
    february_28: "29. Februar zählt am 28. Februar", march_1: "29. Februar zählt am 1. März",
  } as Record<Leap, string>,
  noAge: "Kein Alter",
  years: "Jahre",
  born: "Geburtsdatum",
  birthday: "Geburtstag",
  asOf: "Stichtag",
  setting: {
    reasoning_effort: "Denkaufwand", max_depth: "Höchste Tiefe weitergegebener Arbeit",
    max_tokens: "Token-Grenze", max_tool_calls: "Grenze für Werkzeugaufrufe",
    max_wall_seconds: "Zeitgrenze in Sekunden", effort_cap: "Höchster erlaubter Denkaufwand",
    skills: "Fähigkeiten", delegation_targets: "Erlaubte Ziele für weitergegebene Arbeit",
    forbidden_tools: "Verbotene Werkzeuge", learning: "Lernregeln",
    evolution: "Regeln für Änderungen der Persönlichkeit", reflection: "Regeln für Reflexion",
    instructions: "Anweisungen (Prüfsumme)", tools: "Werkzeuge",
    tools_not_listed: "Geänderte Werkzeuge, die hier nicht stehen",
    persona_not_listed: "Änderungen der Persönlichkeit, die hier nicht stehen",
    other_content: "Anderer Inhalt der Definition (Prüfsumme)",
  } as Record<string, string>,
};

const POLL_MS = 2_000;
const POLLS = 30;
const MAX_U32 = 4_294_967_295;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Record<string, unknown> {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Record<string, unknown>;
}
function text(value: unknown, max = 4_096): string {
  check(typeof value === "string" && value.length > 0 && value.length <= max);
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, max = MAX_U32): number {
  check(typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= max);
  return value;
}
function optional<T>(value: unknown, read: (value: unknown) => T): T | null {
  return value === null || value === undefined ? null : read(value);
}
function list<T>(value: unknown, max: number, read: (value: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(read);
}
function known<T extends string>(names: readonly T[]): (value: unknown) => T {
  return value => {
    const found = names.find(name => name === value);
    check(found !== undefined);
    return found;
  };
}
function handle(value: unknown): string {
  const found = text(value, 64);
  check(/^[a-f0-9]{64}$/.test(found));
  return found;
}

function readInventory(answer: Record<string, unknown>): Inventory {
  const rows = list(answer.areas, areas.length, value => {
    const row = fields(value);
    return { area: known(areas)(row.area), count: optional(row.count, value => count(value)) };
  });
  check(new Set(rows.map(row => row.area)).size === rows.length);
  return {
    open_work: list(answer.open_work, 64, value => {
      const row = fields(value);
      return {
        work: optional(row.work, handle), state: known(states)(row.state), keep_only: flag(row.keep_only),
      };
    }),
    open_work_total: optional(answer.open_work_total, value => count(value)),
    areas: rows,
    complete: flag(answer.complete),
  };
}

function revision(value: unknown): string {
  const found = text(value, 20);
  check(/^[1-9]\d*$/.test(found));
  return found;
}

function readAge(value: unknown): Age {
  const age = fields(value);
  const { mode } = age;
  const years = () => count(age.years, 9_999);
  const zone = () => ({ time_zone: text(age.time_zone), leap_day: known(leaps)(age.leap_day) });
  switch (mode) {
    case "unspecified": return { mode };
    case "fixed": return { mode, years: years() };
    case "birth_date": return { mode, birth_date: text(age.birth_date), ...zone() };
    default:
      check(mode === "anchored");
      return {
        mode, years: years(), as_of_local_date: text(age.as_of_local_date), ...zone(),
        birthday: optional(age.birthday, value => {
          const day = fields(value);
          return { month: count(day.month, 12), day: count(day.day, 31) };
        }),
      };
  }
}

function readPersonaValue(value: unknown): PersonaValue {
  const found = fields(value);
  const { kind } = found;
  switch (kind) {
    case "text": return { kind, text: text(found.text) };
    case "labels": return { kind, labels: list(found.labels, 16, value => text(value)) };
    case "age": return { kind, age: readAge(found.age) };
    case "initiative": return { kind, initiative: known(initiatives)(found.initiative) };
    default:
      check(kind === "anniversary");
      return { kind, anniversary: known(anniversaries)(found.anniversary) };
  }
}

function readUpdate(change: Record<string, unknown>): Update {
  const tools = (value: unknown) => list(value, 64, value => text(value));
  return {
    kind: "update", assistant: handle(change.assistant), from: revision(change.from), to: revision(change.to),
    persona: list(change.persona, 1_024, value => {
      const row = fields(value);
      return {
        field: known(personaFields)(row.field), language: optional(row.language, value => text(value)),
        previous: optional(row.previous, readPersonaValue), current: optional(row.current, readPersonaValue),
      };
    }),
    policy: list(change.policy, 32, value => {
      const row = fields(value);
      return {
        name: text(row.name), previous: optional(row.previous, value => text(value)),
        current: optional(row.current, value => text(value)),
      };
    }),
    tools_added: tools(change.tools_added), tools_removed: tools(change.tools_removed),
    disclosures_ended: count(change.disclosures_ended), grants_ended: count(change.grants_ended),
  };
}

function readChange(value: unknown): Change {
  const change = fields(value);
  if (change.kind === "create") {
    return {
      kind: "create", definition: handle(change.definition), name: text(change.name),
      storage: known(storages)(change.storage),
    };
  }
  if (change.kind === "update") return readUpdate(change);
  check(change.kind === "retire");
  return {
    kind: "retire", assistant: handle(change.assistant), end: list(change.end, 64, handle),
    ...readInventory(change),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readProvisioning(value: unknown): Provisioning | undefined {
  try {
    const answer = fields(value);
    const { status } = answer;
    const valid = () => count(answer.valid_ms, 90_000);
    switch (status) {
      case "view": return {
        status, valid_ms: valid(), next: optional(answer.next, handle), pending: flag(answer.pending),
        definitions: list(answer.definitions, 16, value => {
          const row = fields(value);
          return {
            definition: handle(row.definition), id: text(row.id), name: text(row.name),
            description: optional(row.description, value => text(value)),
          };
        }),
        // The speaking assistant can come on top of the others.
        assistants: list(answer.assistants, 65, value => {
          const row = fields(value);
          return {
            assistant: handle(row.assistant), instance: text(row.instance), paused: flag(row.paused),
            name: optional(row.name, value => text(value)),
            current: optional(row.current, flag) ?? false, update: optional(row.update, handle),
          };
        }),
      };
      case "inventory": return {
        status, valid_ms: valid(), assistant: handle(answer.assistant), ...readInventory(answer),
      };
      case "review": return {
        status, valid_ms: valid(), review: handle(answer.review),
        fingerprint: handle(answer.fingerprint), change: readChange(answer.change),
      };
      case "interrupted": return {
        status, valid_ms: valid(), review: handle(answer.review), fingerprint: handle(answer.fingerprint),
      };
      case "applied": return { status, instance: text(answer.instance), effect: known(effects)(answer.effect) };
      case "refused": return { status, reason: known(reasons)(answer.reason) };
      default: return { status: known(plain)(status) };
    }
  } catch {
    return undefined;
  }
}

// A view that is opened again must not restart the clock of its answer.
const seen = new WeakMap<object, number>();

function remaining(data: unknown, valid: number): number {
  if (typeof data !== "object" || data === null) return 0;
  const now = performance.now();
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return valid - (now - since);
}

function useProvisioning(data: unknown): { answer: Provisioning | undefined; fresh: boolean } {
  const answer = useMemo(() => readProvisioning(data), [data]);
  const [expired, setExpired] = useState<unknown>();
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  const fresh = valid === undefined || (expired !== data && remaining(data, valid) > 0);
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, valid)));
    return () => window.clearTimeout(timer);
  }, [data, valid]);
  return { answer, fresh };
}

function amount(value: number | null): string {
  return value === null ? t.unknownCount : value.toLocaleString("de");
}

/** Every area is named. One that the host left out is unknown as well. */
function InventoryFacts({ inventory }: { inventory: Inventory }) {
  return <>
    <h5>{t.loss}</h5>
    <dl className="assistant-facts">
      {areas.map(area => <div key={area}><dt>{t.area[area]}</dt>
        <dd>{amount(inventory.areas.find(row => row.area === area)?.count ?? null)}</dd></div>)}
      <div><dt>{t.openWork}</dt><dd>{amount(inventory.open_work_total)}</dd></div>
    </dl>
  </>;
}

function CreateForm({ row, disabled, onCheck }: {
  row: Definition; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  const [name, setName] = useState(row.name);
  const chosen = name.trim();
  return <>
    <h4><bdi>{row.name}</bdi></h4>
    {row.description && <p><bdi>{row.description}</bdi></p>}
    <p>{t.noModel}</p>
    <p>{t.afterRestart}</p>
    <label>{t.name}
      <input type="text" autoComplete="off" value={name} disabled={disabled}
        onChange={event => setName(event.currentTarget.value)} />
    </label>
    <button className="primary" disabled={disabled || !chosen}
      onClick={() => onCheck({ kind: "create", definition: row.definition, name: chosen })}>{t.check}</button>
  </>;
}

function RetireForm({ loss, disabled, onCheck }: {
  loss: Loss; disabled: boolean; onCheck: (wish: Wish) => void;
}) {
  // Without a choice all work stays open.
  const [end, setEnd] = useState<string[]>([]);
  return <>
    <InventoryFacts inventory={loss} />
    {loss.open_work.length === 0 && loss.open_work_total === 0 && <p>{t.noWork}</p>}
    {loss.open_work.map((row, index) => <fieldset key={row.work ?? index} disabled={disabled}>
      <legend>{t.openWork} {index + 1}: {t.state[row.state]}</legend>
      {row.keep_only || row.work === null ? <p>{t.keep}. {t.keepOnly}</p> : <>
        <label><input type="radio" checked={!end.includes(row.work)}
          onChange={() => setEnd(end.filter(work => work !== row.work))} />{t.keep}</label>
        <label><input type="radio" checked={end.includes(row.work)}
          onChange={() => setEnd([...end, row.work!])} />{t.end}</label>
      </>}
    </fieldset>)}
    {loss.open_work.length > 0 && <p>{t.keepEffect}</p>}
    {loss.open_work_total !== null && loss.open_work_total > loss.open_work.length && <p>{t.partial}</p>}
    <p>{t.final}</p>
    {!loss.complete ? <p role="alert">{t.incomplete}</p>
      : <button className="primary" disabled={disabled}
        onClick={() => onCheck({ kind: "retire", assistant: loss.assistant, end })}>{t.check}</button>}
  </>;
}

function day(value: string): string {
  const [year, month, date] = value.split("-");
  return year && month && date ? `${date}.${month}.${year}` : value;
}

function ageText(age: Age): string {
  switch (age.mode) {
    case "unspecified": return t.noAge;
    case "fixed": return `${age.years} ${t.years}`;
    case "birth_date": return `${t.born} ${day(age.birth_date)} · ${age.time_zone} · ${t.leap[age.leap_day]}`;
    case "anchored": {
      const own = age.birthday ? ` · ${t.birthday} ${age.birthday.day}.${age.birthday.month}.` : "";
      return `${age.years} ${t.years} · ${t.asOf} ${day(age.as_of_local_date)}${own} · ${age.time_zone} · ${t.leap[age.leap_day]}`;
    }
  }
}

function PersonaText({ value }: { value: PersonaValue | null }) {
  if (value === null) return t.notSet;
  switch (value.kind) {
    case "text": return <bdi>{value.text}</bdi>;
    case "labels": return value.labels.length === 0 ? t.emptyList : <bdi>{value.labels.join(" · ")}</bdi>;
    case "age": return <bdi>{ageText(value.age)}</bdi>;
    case "initiative": return t.initiative[value.initiative];
    case "anniversary": return t.anniversary[value.anniversary];
  }
}

/** The host uses the word "unknown" for a value that it no longer has. */
function PolicyText({ value }: { value: string | null }) {
  if (value === null) return t.notSet;
  return value === "unknown" ? t.unknownCount : <bdi>{value}</bdi>;
}

function PolicyFacts({ row }: { row: PolicyRow }) {
  // A name from a newer host is shown as it is.
  const name = Object.hasOwn(t.setting, row.name) ? t.setting[row.name] : <bdi>{row.name}</bdi>;
  const total = row.name === "tools_not_listed" || row.name === "persona_not_listed";
  return <div><dt>{name}</dt>
    {total ? <dd><PolicyText value={row.current} /></dd> : <>
      <dd>{t.before}: <PolicyText value={row.previous} /></dd>
      <dd>{t.after}: <PolicyText value={row.current} /></dd>
    </>}
  </div>;
}

function UpdateFacts({ change, row }: { change: Update; row: Assistant | undefined }) {
  const policy = change.policy.filter(row => row.name !== "previous_definition");
  return <>
    <h4><bdi>{row?.name ?? t.noName}</bdi></h4>
    {row && <p>{t.instance}: <bdi>{row.instance}</bdi></p>}
    <p>{t.revision}: {change.from} → {change.to}</p>
    {policy.length < change.policy.length && <p role="alert">{t.previousUnknown}</p>}
    {change.persona.length > 0 && <>
      <h5>{t.persona}</h5>
      <dl className="assistant-facts">
        {change.persona.map(row => <div key={JSON.stringify([row.field, row.language])}>
          <dt>{t.field[row.field]}{row.language !== null && <> (<bdi>{row.language}</bdi>)</>}</dt>
          <dd>{t.before}: <PersonaText value={row.previous} /></dd>
          <dd>{t.after}: <PersonaText value={row.current} /></dd>
        </div>)}
      </dl>
    </>}
    {policy.length > 0 && <>
      <h5>{t.policy}</h5>
      <dl className="assistant-facts">{policy.map(row => <PolicyFacts key={row.name} row={row} />)}</dl>
    </>}
    {([[t.toolsAdded, change.tools_added], [t.toolsRemoved, change.tools_removed]] as const).map(
      ([label, tools]) => tools.length > 0 && <div key={label}>
        <h5>{label}</h5>
        <ul>{tools.map(tool => <li key={tool}><bdi>{tool}</bdi></li>)}</ul>
      </div>)}
    <dl className="assistant-facts">
      <div><dt>{t.memoriesEnded}</dt><dd>{t.atLeast} {amount(change.disclosures_ended)}</dd></div>
      <div><dt>{t.grantsEnded}</dt><dd>{t.atLeast} {amount(change.grants_ended)}</dd></div>
    </dl>
    <p>{t.approveAgain}</p>
    <p>{t.updateKeeps}</p>
    <p role="alert">{t.updateEffect}</p>
  </>;
}

/** Only what the server has previewed, never the form. */
function ChangeFacts({ change, view }: { change: Change; view: View | undefined }) {
  if (change.kind === "create") {
    const row = view?.definitions.find(row => row.definition === change.definition);
    return <>
      <h4>{t.add}</h4>
      <dl className="assistant-facts">
        <div><dt>{t.name}</dt><dd><bdi>{change.name}</bdi></dd></div>
        {row && <div><dt>{t.definition}</dt><dd><bdi>{row.id}</bdi></dd></div>}
        <div><dt>{t.storage}</dt><dd>{t.store[change.storage]}</dd></div>
      </dl>
      <p>{t.noModel}</p>
      <p>{t.afterRestart}</p>
    </>;
  }
  const row = view?.assistants.find(row => row.assistant === change.assistant);
  if (change.kind === "update") return <UpdateFacts change={change} row={row} />;
  return <>
    <h4><bdi>{row?.name ?? t.noName}</bdi></h4>
    {row && <p>{t.instance}: <bdi>{row.instance}</bdi></p>}
    <InventoryFacts inventory={change} />
    {change.open_work.length > 0 && <>
      <ul>{change.open_work.map((row, index) => <li key={row.work ?? index}>
        {t.openWork} {index + 1}: {t.state[row.state]} · {row.work !== null && change.end.includes(row.work) ? t.end : t.keep}
      </li>)}</ul>
      <p>{t.keepEffect}</p>
    </>}
    <p>{t.final}</p>
  </>;
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.provisioning;
  const { answer, fresh } = useProvisioning(data);
  // The last view stays behind a form and holds its names.
  const [kept, setKept] = useState<{ data: unknown; view: View }>();
  if (answer?.status === "view" && kept?.data !== data) setKept({ data, view: answer });
  const view = answer?.status === "view" ? answer : kept?.view;
  const [chosen, setChosen] = useState<Definition>();
  const [closed, setClosed] = useState<unknown>();
  const [sent, setSent] = useState<unknown>();
  const polls = useRef(0);
  const disabled = busy || session.pending;
  const waiting = answer?.status === "in_progress" && sent !== data;

  function send(operation: Record<string, unknown>, code?: string) {
    void run({ action: "domain", domain: "provisioning", operation }, code);
  }
  function open() {
    setChosen(undefined);
    send({ op: "open" });
  }
  function status() {
    polls.current = 0;
    send({ op: "status" });
  }
  function confirm(op: "apply" | "resume", review: string, code: string) {
    // One confirmation per review, whatever becomes of the answer.
    setSent(data);
    setChosen(undefined);
    polls.current = 0;
    send({ op, review }, code);
  }

  // Only asks, only while this view is open, and only for a limited time.
  useEffect(() => {
    if (!waiting || disabled || polls.current >= POLLS) return;
    const timer = window.setTimeout(() => {
      if (document.hidden) return;
      polls.current += 1;
      void run({ action: "domain", domain: "provisioning", operation: { op: "status" } });
    }, POLL_MS);
    return () => window.clearTimeout(timer);
  }, [waiting, disabled, data, run]);

  const again = <button disabled={disabled} onClick={open}>{t.again}</button>;
  const ask = <button disabled={disabled} onClick={status}>{t.status}</button>;

  if (data === undefined) {
    return <><p>{t.intro}</p><button disabled={disabled} onClick={open}>{t.open}</button></>;
  }
  if (sent === data) return <>{!busy && <p role="alert">{t.uncertain}</p>}{ask}</>;
  if (!answer) return <><p role="alert">{t.unreadable}</p>{ask}{again}</>;

  function updating(row: Assistant): ReactNode {
    const { assistant, update } = row;
    if (update === null) return null;
    const change: Wish = { kind: "update", assistant, definition: update };
    return <>
      <p>{t.updateReady}</p>
      <button disabled={disabled} onClick={() => send({ op: "preview", change })}>{t.update}</button>
    </>;
  }
  const grant = <>
    <code>harw uia provisioning --device {t.deviceId} --access allow</code>
    <p>{t.rightEnd}</p>
  </>;

  function body(shown: Provisioning): ReactNode {
    switch (shown.status) {
      case "view": return chosen ? <>
        <CreateForm key={chosen.definition} row={chosen} disabled={disabled}
          onCheck={change => send({ op: "preview", change })} />
        <button disabled={disabled} onClick={() => setChosen(undefined)}>{t.back}</button>
      </> : <>
        {!fresh && <p role="status">{t.stale}</p>}
        {shown.pending && <button disabled={disabled} onClick={status}>{t.last}</button>}
        <h4>{t.add}</h4>
        {!shown.definitions.length && <p>{t.noDefinitions}</p>}
        {shown.definitions.map(row => <article key={row.definition}>
          <h5><bdi>{row.name}</bdi></h5>
          {row.description && <p><bdi>{row.description}</bdi></p>}
          <small><bdi>{row.id}</bdi></small>
          <button disabled={disabled} onClick={() => setChosen(row)}>{t.choose}</button>
        </article>)}
        {shown.next !== null && <button disabled={disabled}
          onClick={() => send({ op: "page", page: shown.next })}>{t.more}</button>}
        {shown.assistants.filter(row => row.current).map(row => <article key={row.assistant}>
          <h4>{t.speaking}</h4>
          <h5><bdi>{row.name ?? t.noName}</bdi></h5>
          <small>{t.instance}: <bdi>{row.instance}</bdi></small>
          {updating(row)}
        </article>)}
        <h4>{t.others}</h4>
        <p>{t.manage}</p>
        {shown.assistants.every(row => row.current) && <p>{t.noOthers}</p>}
        {shown.assistants.filter(row => !row.current).map(row => <article key={row.assistant}>
          <h5><bdi>{row.name ?? t.noName}</bdi></h5>
          <small>{t.instance}: <bdi>{row.instance}</bdi></small>
          <p>{row.paused ? t.paused : t.active}</p>
          {updating(row)}
          {row.paused && <button disabled={disabled}
            onClick={() => send({ op: "inventory", assistant: row.assistant })}>{t.retire}</button>}
        </article>)}
        {again}
      </>;
      case "inventory": {
        const row = view?.assistants.find(row => row.assistant === shown.assistant);
        return <>
          <h4><bdi>{row?.name ?? t.noName}</bdi></h4>
          {row && <p>{t.instance}: <bdi>{row.instance}</bdi></p>}
          <RetireForm key={shown.assistant} loss={shown} disabled={disabled}
            onCheck={change => send({ op: "preview", change })} />
          <button disabled={disabled} onClick={open}>{t.back}</button>
        </>;
      }
      case "review": return !fresh || closed === data
        ? <>{!fresh && <p role="status">{t.expired}</p>}{again}</> : <>
          <h4>{t.review}</h4>
          <ChangeFacts change={shown.change} view={view} />
          <p>{t.fingerprint} <code>{shown.fingerprint}</code></p>
          <CodeForm review={shown.review} host={session.host} label={t.confirm} disabled={disabled}
            onCode={code => confirm("apply", shown.review, code)} />
          <button disabled={disabled} onClick={() => setClosed(data)}>{t.back}</button>
        </>;
      case "in_progress": return <><p role="status">{t.progress}</p>{ask}</>;
      case "stopped": return <><p role="alert">{t.interrupted}</p>{ask}</>;
      case "interrupted": return <>
        <p role="alert">{t.interrupted}</p>
        {fresh && <>
          <p>{t.fingerprint} <code>{shown.fingerprint}</code></p>
          <CodeForm review={shown.review} host={session.host} label={t.resume} disabled={disabled}
            onCode={code => confirm("resume", shown.review, code)} />
        </>}
        {ask}{again}
      </>;
      case "applied": return <>
        <p role="status">{t.effect[shown.effect]}</p>
        <p>{t.instance}: <bdi>{shown.instance}</bdi></p>
        {again}
      </>;
      case "refused": return <><p role="alert">{t.reason[shown.reason]}</p>{again}</>;
      case "changed": return <><p role="alert">{t.changed}</p>{again}</>;
      case "protected": return <><p role="alert">{t.protected}</p>{again}</>;
      case "update_right": return <><p role="alert">{t.updateRight}</p>{grant}{again}</>;
      case "uncertain": return <><p role="alert">{t.uncertain}</p>{ask}</>;
      case "unknown": return <><p role="alert">{t.unknown}</p>{ask}{again}</>;
      case "no_right": return <>
        <p>{t.noRight}</p>
        {grant}
        {again}
      </>;
      case "not_offered": return <p>{t.notOffered}</p>;
      case "unavailable": return <><p role="alert">{t.unavailable}</p>{ask}{again}</>;
    }
  }

  return <>{body(answer)}</>;
}

// Another assistant never inherits a draft or a review.
function ProvisioningPanel(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const provisioning: Slot = {
  section: { label: "UIA hinzufügen, aktualisieren oder stilllegen", View: ProvisioningPanel },
};
