// Projekte und ihr Gedächtnis — Anfragen und Antworten von `project.client`.
//
// # Auflage
// Der einzige Aufruf geht über `findRoute`/`callOperation` aus
// `@/lib/webClient`. Kennt `WEB_ROUTES` die Operation nicht, wird nichts
// gesendet und die Antwort ist `unsupported`.
//
// # Strenge Prüfung der Antwort
// Eine Antwort, die sich nicht vollständig lesen lässt, ist nie eine leere
// Liste. `null` heißt überall „nicht bekannt" und bleibt `null`: unbekannte
// Einstellungen sind nicht aus, eine unbekannte Anzahl ist nicht 0.
//
// # Nichts geht zweimal hinaus
// Nach `confirm` ist alles, was keine sichere Ablehnung ist, `unknown`. Diese
// Datei wiederholt keinen Aufruf.
import { callOperation, findRoute } from "@/lib/webClient";

/** Operationsname aus `harw-ops`. */
export const PROJECT_OPERATION = "project.client";

const MEMORY_STATES = [
  "ordinary",
  "isolated",
  "locked",
  "deleting",
  "deleted",
  "unavailable",
  "unknown",
] as const;
export type MemoryState = (typeof MEMORY_STATES)[number];

const SWITCHES = ["read_general", "include_unknown_origin", "read_projects", "released"] as const;
export type SwitchName = (typeof SWITCHES)[number];
export type MemorySettings = Readonly<Record<SwitchName, boolean>>;

const DECISIONS = ["moved", "part_of", "separate"] as const;
export type FolderDecision = (typeof DECISIONS)[number];

const KINDS = ["create", "update", "relink", "delete"] as const;
export type ChangeKind = (typeof KINDS)[number];

/** Zustände ohne weitere Angaben. */
const PLAIN_STATES = [
  "no_host",
  "denied",
  "offline",
  "not_found",
  "busy",
  "invalid",
  "changed",
  "unavailable",
  "unknown",
  "review_expired",
  "unsupported",
] as const;
export type PlainState = (typeof PLAIN_STATES)[number];

export interface IsolatedMemory {
  readonly read_general: boolean;
  readonly read_projects: boolean;
  readonly released: boolean;
}

export interface ProjectRow {
  readonly key: string;
  readonly label: string;
  readonly pathHint: string | null;
  readonly chats: number;
  readonly lastActivity: string;
  /** `null`: der Host sagt nichts dazu. */
  readonly memory: MemoryState | null;
}

/** Eine Freigabe in genau der gezeigten Fassung. */
export interface SourcePin {
  readonly id: string;
  readonly epoch: string;
}

export interface MemorySource extends SourcePin {
  readonly label: string;
}

export interface SelectedSource extends SourcePin {
  /** `null`: diese Freigabe steht nicht (mehr) in der gelesenen Liste. */
  readonly label: string | null;
}

export interface Project {
  readonly key: string;
  readonly label: string;
  readonly state: MemoryState;
  readonly revision: string;
  readonly registered: boolean;
  readonly hasPart: boolean;
  readonly settings: MemorySettings | null;
  readonly selected: readonly SelectedSource[];
  readonly unknownOriginEntries: number | null;
}

export type Effect =
  | { readonly kind: "create"; readonly name: string; readonly isolated: IsolatedMemory | null }
  | {
      readonly kind: "update";
      readonly label: string;
      readonly switches: readonly { readonly name: SwitchName; readonly to: boolean }[];
      readonly added: readonly string[];
      readonly removed: readonly (string | null)[];
    }
  | { readonly kind: "relink"; readonly label: string; readonly decision: FolderDecision }
  | { readonly kind: "delete"; readonly label: string; readonly deleteChats: boolean };

export interface MemoryChange extends Partial<Record<SwitchName, boolean>> {
  /** Ersetzt die ganze Auswahl. */
  readonly sources?: readonly SourcePin[];
}

export type PreviewRequest =
  | { readonly action: "preview_create"; readonly name: string; readonly isolated?: IsolatedMemory }
  | {
      readonly action: "preview_update";
      readonly project: string;
      readonly revision: string;
      readonly change: MemoryChange;
    }
  | {
      readonly action: "preview_relink";
      readonly project: string;
      readonly revision: string;
      readonly decision: FolderDecision;
    }
  | {
      readonly action: "preview_delete";
      readonly project: string;
      readonly revision: string;
      readonly name: string;
      readonly delete_chats: boolean;
    };

export type ProjectRequest =
  | { readonly action: "support" }
  | { readonly action: "list" }
  | { readonly action: "open"; readonly project: string }
  | PreviewRequest
  | { readonly action: "confirm"; readonly review: string }
  | { readonly action: "discard"; readonly review: string };

export interface ProjectReview {
  readonly state: "review";
  /** `host`: der Host verlangt eine zweite Bestätigung. */
  readonly step: "preview" | "host";
  readonly review: string;
  readonly effect: Effect;
}

/**
 * Antwort auf eine Anfrage. Das `ok` des Servers heißt nach `list` und `open`
 * hier `projects` und `project`, damit der Typ den Inhalt nennt.
 */
export type ProjectReply =
  | { readonly state: "ok" }
  | {
      readonly state: "projects";
      readonly projects: readonly ProjectRow[];
      readonly truncated: boolean;
    }
  | {
      readonly state: "project";
      readonly project: Project;
      /** `null`: die Liste ist nicht lesbar, nicht leer. */
      readonly sources: readonly MemorySource[] | null;
    }
  | ProjectReview
  | { readonly state: "done"; readonly kind: ChangeKind; readonly project: Project }
  | { readonly state: "refused"; readonly reason: string; readonly existing: string | null }
  | { readonly state: PlainState };

type JsonObject = Readonly<Record<string, unknown>>;

/** Nennt nur das Feld, nie dessen Wert. */
function invalid(field: string): Error {
  return new Error(`Ungültige Antwort: Feld "${field}"`);
}

function asObject(value: unknown, field: string): JsonObject {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw invalid(field);
  }
  return value as JsonObject;
}

function asList<T>(value: unknown, field: string, read: (item: unknown) => T): T[] {
  if (!Array.isArray(value)) {
    throw invalid(field);
  }
  return value.map((item) => read(item));
}

function asText(value: unknown, field: string): string {
  if (typeof value !== "string") {
    throw invalid(field);
  }
  return value;
}

function asFlag(value: unknown, field: string): boolean {
  if (typeof value !== "boolean") {
    throw invalid(field);
  }
  return value;
}

function asCount(value: unknown, field: string): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw invalid(field);
  }
  return value;
}

/** Nur ein ausdrückliches `null` ist „nicht bekannt"; ein fehlendes Feld nicht. */
function orNull<T>(value: unknown, field: string, read: (value: unknown, field: string) => T): T | null {
  return value === null ? null : read(value, field);
}

function oneOf<T extends string>(words: readonly T[], value: unknown, field: string): T {
  const word = words.find((known) => known === value);
  if (word === undefined) {
    throw invalid(field);
  }
  return word;
}

/** Ein neues Zustandswort eines neueren Hosts ist `unknown`. */
function asMemoryState(value: unknown, field: string): MemoryState {
  const text = asText(value, field);
  return MEMORY_STATES.find((known) => known === text) ?? "unknown";
}

function parseSettings(value: unknown, field: string): MemorySettings {
  const source = asObject(value, field);
  return {
    read_general: asFlag(source.read_general, "read_general"),
    include_unknown_origin: asFlag(source.include_unknown_origin, "include_unknown_origin"),
    read_projects: asFlag(source.read_projects, "read_projects"),
    released: asFlag(source.released, "released"),
  };
}

function parseRow(value: unknown): ProjectRow {
  const source = asObject(value, "projects");
  return {
    key: asText(source.key, "key"),
    label: asText(source.label, "label"),
    pathHint: orNull(source.path_hint, "path_hint", asText),
    chats: asCount(source.chats, "chats"),
    lastActivity: asText(source.last_activity, "last_activity"),
    memory: orNull(source.memory, "memory", asMemoryState),
  };
}

function parseSource(value: unknown): MemorySource {
  const source = asObject(value, "sources");
  return {
    id: asText(source.id, "id"),
    epoch: asText(source.epoch, "epoch"),
    label: asText(source.label, "label"),
  };
}

function parseSelected(value: unknown): SelectedSource {
  const source = asObject(value, "selected");
  return {
    id: asText(source.id, "id"),
    epoch: asText(source.epoch, "epoch"),
    label: orNull(source.label, "label", asText),
  };
}

function parseProject(value: unknown): Project {
  const source = asObject(value, "project");
  return {
    key: asText(source.key, "key"),
    label: asText(source.label, "label"),
    state: asMemoryState(source.state, "state"),
    revision: asText(source.revision, "revision"),
    registered: asFlag(source.registered, "registered"),
    hasPart: asFlag(source.has_part, "has_part"),
    settings: orNull(source.settings, "settings", parseSettings),
    selected: asList(source.selected, "selected", parseSelected),
    unknownOriginEntries: orNull(source.unknown_origin_entries, "unknown_origin_entries", asCount),
  };
}

function parseIsolated(value: unknown, field: string): IsolatedMemory {
  const source = asObject(value, field);
  return {
    read_general: asFlag(source.read_general, "read_general"),
    read_projects: asFlag(source.read_projects, "read_projects"),
    released: asFlag(source.released, "released"),
  };
}

function parseEffect(value: unknown): Effect {
  const source = asObject(value, "effect");
  const kind = oneOf(KINDS, source.kind, "kind");
  switch (kind) {
    case "create":
      return {
        kind,
        name: asText(source.name, "name"),
        isolated: orNull(source.isolated, "isolated", parseIsolated),
      };
    case "update":
      return {
        kind,
        label: asText(source.label, "label"),
        switches: asList(source.switches, "switches", (item) => {
          const entry = asObject(item, "switches");
          return { name: oneOf(SWITCHES, entry.name, "name"), to: asFlag(entry.to, "to") };
        }),
        added: asList(source.added, "added", (item) => asText(item, "added")),
        removed: asList(source.removed, "removed", (item) => orNull(item, "removed", asText)),
      };
    case "relink":
      return {
        kind,
        label: asText(source.label, "label"),
        decision: oneOf(DECISIONS, source.decision, "decision"),
      };
    case "delete":
      return {
        kind,
        label: asText(source.label, "label"),
        deleteChats: asFlag(source.delete_chats, "delete_chats"),
      };
  }
}

/**
 * Liest die Antwort auf genau diese Anfrage.
 *
 * # Errors
 * Wirft bei jeder Abweichung, auch bei einer Antwort, die zu einer anderen
 * Anfrage gehört.
 */
function parseReply(action: ProjectRequest["action"], text: string): ProjectReply {
  const source = asObject(JSON.parse(text), "text");
  const plain = PLAIN_STATES.find((known) => known === source.state);
  if (plain !== undefined) {
    return { state: plain };
  }
  switch (action) {
    case "support":
    case "discard":
      return { state: oneOf(["ok"] as const, source.state, "state") };
    case "list":
      oneOf(["ok"] as const, source.state, "state");
      return {
        state: "projects",
        projects: asList(source.projects, "projects", parseRow),
        truncated: asFlag(source.truncated, "truncated"),
      };
    case "open":
      oneOf(["ok"] as const, source.state, "state");
      return {
        state: "project",
        project: parseProject(source.project),
        sources: orNull(source.sources, "sources", (value, field) =>
          asList(value, field, parseSource),
        ),
      };
    case "confirm":
      if (source.state === "done") {
        return {
          state: "done",
          kind: oneOf(KINDS, source.kind, "kind"),
          project: parseProject(source.project),
        };
      }
      if (source.state === "refused") {
        return {
          state: "refused",
          reason: asText(source.reason, "reason"),
          existing: orNull(source.existing, "existing", asText),
        };
      }
      break;
    default:
      break;
  }
  return {
    state: oneOf(["review"] as const, source.state, "state"),
    step: oneOf(["preview", "host"] as const, source.step, "step"),
    review: asText(source.review, "review"),
    effect: parseEffect(source.effect),
  };
}

const NOT_OFFERED: readonly number[] = [401, 403, 404, 405, 501, 503];
const NOT_SENT: readonly number[] = [401, 403, 404, 405];

/**
 * Stellt eine Anfrage an `project.client`.
 *
 * # Returns
 * Immer eine [`ProjectReply`], nie ein geworfener Fehler. Bei `confirm` ist
 * jede Störung nach dem Absenden `unknown`.
 */
export async function callProjects(request: ProjectRequest): Promise<ProjectReply> {
  const route = findRoute(PROJECT_OPERATION);
  if (route === undefined) {
    return { state: "unsupported" };
  }
  const confirming = request.action === "confirm";
  try {
    const result = await callOperation(route, request);
    if (result.ok) {
      return parseReply(request.action, result.text);
    }
    if (confirming) {
      return { state: NOT_SENT.includes(result.status) ? "denied" : "unknown" };
    }
    return { state: NOT_OFFERED.includes(result.status) ? "unsupported" : "offline" };
  } catch {
    // Der Fehlertext könnte den Inhalt der Antwort zitieren.
    return { state: confirming ? "unknown" : "offline" };
  }
}
