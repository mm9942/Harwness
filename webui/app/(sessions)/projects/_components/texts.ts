// Texte der Projektansicht. Hier steht, was ein Zustand für den Besitzer
// bedeutet; die Komponenten formulieren nichts selbst.
import type {
  ChangeKind,
  Effect,
  FolderDecision,
  MemoryState,
  PlainState,
  SwitchName,
} from "@/lib/projects";

export const NORMAL_MEMORY = "Normales Gedächtnis – Wissen wird wie üblich geteilt";
export const OWN_MEMORY =
  "Eigenes, getrenntes Gedächtnis – neues Wissen bleibt in diesem Projekt";
export const CHOICE_HINT =
  "Diese Wahl gibt es nur beim Anlegen. Ein bestehendes Projekt lässt sich nicht umstellen.";
export const UPDATE_SERVICES =
  "Bitte vorher alle Harwness-Dienste aktualisieren und neu starten: Ältere Versionen kennen diese Trennung nicht.";
export const RELEASE_ENDS =
  "Andere Projekte können ab sofort nicht mehr lesen. Bereits Gesendetes lässt sich nicht zurückholen. Nach einer neuen Freigabe muss dieses Projekt neu ausgewählt werden.";
export const NO_LONGER_AVAILABLE = "Nicht mehr verfügbar";
export const DELETE_EFFECT =
  "Das eigene Gedächtnis wird endgültig gelöscht. Das Projekt bleibt getrennt. Ein neues, leeres startest du danach auf dem Computer im Projektordner mit „harw project new --own-memory“. Sicherungen und Kopien bei Anbietern werden nicht erreicht.";
export const DELETE_CHATS = "Auch die Chats dieses Projekts löschen";
export const READ_AGAIN = "Aktuellen Stand lesen";

export const SWITCH_TEXTS: Readonly<Record<SwitchName, string>> = {
  read_general: "Darf allgemeines Gedächtnis lesen (auch Angaben über dich)",
  include_unknown_origin:
    "Auch ältere Einträge unbekannter Herkunft lesen. Sie können Wissen aus anderen Projekten enthalten.",
  read_projects: "Darf Wissen anderer Projekte lesen",
  released: "Andere Projekte dürfen dieses Projekt lesen",
};

export const STATE_TEXTS: Readonly<Record<MemoryState, string>> = {
  ordinary: "Normales Gedächtnis",
  isolated: "Eigenes Gedächtnis",
  locked: "Gesperrt: Der Ordner passt nicht mehr zum Projekt.",
  deleting: "Wird gelöscht",
  deleted: "Gedächtnis gelöscht",
  unavailable: "Zurzeit nicht prüfbar",
  unknown: "Zustand unbekannt",
};

export const DECISION_TEXTS: Readonly<Record<FolderDecision, string>> = {
  moved: "Der Ordner wurde verschoben",
  part_of: "Der Unterordner gehört zum getrennten Projekt",
  separate: "Der Ordner ist ein eigenes, normales Projekt",
};

/** Was eine Vorschau oder Bestätigung ohne weitere Angaben bedeutet. */
const CHANGE_TEXTS: Readonly<Record<PlainState, string>> = {
  no_host: "Es läuft kein Sitzungs-Host.",
  offline: "Der Sitzungs-Host antwortet nicht. Es wurde nichts geändert.",
  denied: "Der Host hat das abgelehnt. Es wurde nichts geändert.",
  not_found: "Der Host kennt dieses Projekt nicht. Es wurde nichts geändert.",
  busy: "Ein Chat dieses Projekts läuft noch, oder der Host ist beschäftigt. Es wurde nichts geändert.",
  invalid: "Diese Angaben sind nicht möglich, oder es gibt nichts zu ändern.",
  changed: "Das Projekt wurde inzwischen geändert. Bitte neu lesen.",
  unavailable: "Das ist gerade nicht möglich. Es wurde nichts geändert.",
  unknown:
    "Das Ergebnis ist unbekannt. Die Änderung kann wirksam sein. Sie wird nicht noch einmal gesendet.",
  review_expired: "Diese Vorschau gilt nicht mehr. Bitte zuerst den aktuellen Stand lesen.",
  unsupported: "Der Sitzungs-Host bietet das zurzeit nicht an. Es wurde nichts geändert.",
};

/**
 * Was ein misslungenes Lesen bedeutet. Diese Texte sagen nie „nichts
 * geändert": vorher kann eine Änderung ohne Antwort geblieben sein.
 */
const READ_TEXTS: Partial<Readonly<Record<PlainState, string>>> = {
  no_host: "Es läuft kein Sitzungs-Host.",
  denied: "Der Host hat das Lesen abgelehnt.",
  not_found: "Der Host kennt dieses Projekt nicht.",
  busy: "Der Host ist beschäftigt.",
  unsupported: "Der Sitzungs-Host bietet das zurzeit nicht an.",
};

export function readText(state: string): string {
  return READ_TEXTS[state as PlainState] ?? "Der Sitzungs-Host antwortet nicht.";
}

/** Nach diesen Ergebnissen gilt der gezeigte Stand nicht mehr. */
export function isStale(state: PlainState): boolean {
  return state === "unknown" || state === "changed" || state === "review_expired";
}

/** Text zu einem Ergebnis ohne Angaben; `kind` ist die gewünschte Änderung. */
export function changeText(state: PlainState, kind: ChangeKind, deleteChats: boolean): string[] {
  if (state === "unavailable" && kind === "delete") {
    return [
      "Es wurde nichts geändert. Der Name stimmt nicht genau, oder der Host kann das gerade nicht.",
      ...(deleteChats ? ["Vielleicht kann dieser Host Chats noch nicht mitlöschen."] : []),
    ];
  }
  if (state === "unavailable" && kind === "relink") {
    return [
      "Es wurde nichts geändert. Diese Antwort passt nicht zu diesem Ordner, oder der Host kann das gerade nicht.",
    ];
  }
  return [CHANGE_TEXTS[state]];
}

const REFUSALS: ReadonlyMap<string, string> = new Map([
  ["known_project", "Harwness kennt diesen Ordner schon."],
  ["known_repository", "Harwness kennt dieses Repository schon."],
  ["known_subfolder", "Der Ordner enthält ein bekanntes Projekt."],
  ["known_parent", "Der Ordner liegt in einem bekannten Projekt."],
  ["scan_limit", "Der Ordner ist zu groß, um ihn zu prüfen."],
  ["project_limit", "Die Höchstzahl der Projekte ist erreicht."],
  ["request_mismatch", "Diese Anfrage passt nicht zu einer früheren."],
  ["unavailable", "Der Host kann gerade kein Projekt anlegen."],
]);

export function refusalText(reason: string, existing: string | null): string[] {
  return [
    REFUSALS.get(reason) ?? "Der Host nennt einen unbekannten Grund.",
    ...(existing === null ? [] : [`Vorhandenes Projekt: ${existing}`]),
  ];
}

function switchLine(name: SwitchName, on: boolean): string {
  return `${SWITCH_TEXTS[name]}: ${on ? "an" : "aus"}`;
}

/** Die ganze Wirkung einer Vorschau, Zeile für Zeile. */
export function effectLines(effect: Effect): string[] {
  switch (effect.kind) {
    case "create": {
      const { isolated } = effect;
      const name = `Neues Projekt: ${effect.name}`;
      if (isolated === null) {
        return [name, NORMAL_MEMORY];
      }
      return [
        name,
        OWN_MEMORY,
        switchLine("read_general", isolated.read_general),
        switchLine("read_projects", isolated.read_projects),
        switchLine("released", isolated.released),
        UPDATE_SERVICES,
      ];
    }
    case "update": {
      const release = effect.switches.find((change) => change.name === "released");
      return [
        `Projekt: ${effect.label}`,
        ...effect.switches.map((change) => switchLine(change.name, change.to)),
        ...effect.added.map((label) => `Wird mitgelesen: ${label}`),
        ...effect.removed.map(
          (label) => `Wird nicht mehr mitgelesen: ${label ?? NO_LONGER_AVAILABLE}`,
        ),
        ...(release === undefined ? [] : [release.to ? UPDATE_SERVICES : RELEASE_ENDS]),
      ];
    }
    case "relink":
      return [`Projekt: ${effect.label}`, DECISION_TEXTS[effect.decision]];
    case "delete":
      return [
        `Projekt: ${effect.label}`,
        DELETE_EFFECT,
        effect.deleteChats ? DELETE_CHATS : "Die Chats bleiben erhalten.",
      ];
  }
}
