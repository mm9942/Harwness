// Fachliche Typen der Bestätigungsfläche (Knoten UI-06).
//
// Spiegelbild der bereits gelieferten Rust-Typen — jedes Feld hier hat eine
// Entsprechung im gelesenen Quelltext, keines ist erfunden:
// - `harw-session-store/src/approval.rs` → ApprovalRecord,
//   ApprovalResolutionRecord (Felder `request`/`session`/`call_id`/`actor`/
//   `issued_at`). Von der Auflösung sendet `approval.resolve` nur `id`,
//   `session`, `decision`, `resolved_at` und `actor`.
// - `harw-types/src/ids.rs`               → ApprovalActor
//   (`Operator { id }` | `ChannelPeer { channel, peer }`, `tag = "kind"`,
//   `rename_all = "snake_case"`).
// - `harw-types/src/roles.rs`             → ReviewDecision
//   (`Approved` | `Rejected` | `ApprovedOnce`, `rename_all = "snake_case"`).
// - `harw-dod-warden-proto/src/action.rs` → Reversibility, die vier
//   `WardenAction`-Varianten und ihre `kind_name()`-Werte
//   (`warden.freeze_cgroup`, `warden.release_cgroup`,
//   `warden.isolate_network`, `warden.kill_process_tree`).
//
// # Wo der Anzeigeinhalt herkommt
// `approval.pending` (`harw-ops/src/approval.rs`) liefert je offener Anfrage
// den Datensatz und, falls gespeichert, den vollen Fragetext als `summary`.
// Welche Aktion dahinter steht und ob sie umkehrbar ist, sagt die Operation
// nicht: `actionKind` und `irreversible` sind dann `null`. `null` heißt
// überall „nicht bekannt" und wird nie als „umkehrbar" oder als leerer Text
// gelesen.
//
// # Vertrauensklasse
// `rationale` stammt aus Sensordaten/Modellausgabe und ist
// angreiferkontrolliert — sie geht ausnahmslos durch `DataBlock`
// (siehe `_components/ApprovalRequestPanel.tsx`).

/** Wer eine Genehmigung ausstellen/auflösen darf (`harw_types::ApprovalActor`). */
export type ApprovalActor =
  | { readonly kind: "operator"; readonly id: string }
  | { readonly kind: "channel_peer"; readonly channel: string; readonly peer: string };

/** Menschliche Entscheidung über eine Anfrage (`harw_types::ReviewDecision`). */
export type ReviewDecision = "approved" | "rejected" | "approved_once";

/** Maschinenlesbarer Aktionsname (`harw_dod_warden_proto::WardenAction::kind_name`). */
export type WardenActionKind =
  | "warden.freeze_cgroup"
  | "warden.release_cgroup"
  | "warden.isolate_network"
  | "warden.kill_process_tree";

/** Eine durabel gespeicherte, noch offene Anfrage (`ApprovalRecord`). */
export interface ApprovalRecord {
  readonly request: string;
  readonly session: string;
  readonly callId: string;
  readonly actor: ApprovalActor;
  readonly issuedAt: string;
}

/**
 * Anzeigeinhalt einer anstehenden Genehmigungsanfrage.
 *
 * `irreversible` muss der Bedienoberfläche **sichtbar** mitgeteilt werden —
 * „Prozessbaum beenden" und „cgroup einfrieren" sehen als Knopf gleich aus
 * und sind es nicht (siehe Auftrag, Abschnitt „Was sieht der Mensch?").
 */
export interface PendingApprovalView {
  readonly record: ApprovalRecord;
  /** `null`: die Quelle nennt keine Warden-Aktion. */
  readonly actionKind: WardenActionKind | null;
  /** `null`: nicht bekannt — nie als umkehrbar behandeln. */
  readonly irreversible: boolean | null;
  /**
   * Angreiferkontrollierter Befund- oder Fragetext — ausnahmslos über
   * `DataBlock`. `null`: es gibt keinen lesbaren Text.
   */
  readonly rationale: string | null;
  /** Ein Text ist gespeichert, aber nicht lesbar (nur mit `rationale: null`). */
  readonly rationaleUnreadable?: true;
  /** Der Sitzungs-Host hält diese Anfrage; sie gehört zu einem laufenden Chat. */
  readonly hosted?: true;
  /** Nur diese Entscheidungen sind möglich. Fehlt die Angabe, sind es alle. */
  readonly decisions?: readonly ReviewDecision[];
  /** Danach nimmt der Sitzungs-Host keine Antwort mehr an. */
  readonly expiresAt?: string;
  /** Die Anfrage ist eine Frage, die eine Antwort im Chat braucht. */
  readonly isQuestion?: true;
}

/**
 * Was die Liste über den Sitzungs-Host sagt.
 *
 * `complete` und `unsearchedChats` sind `null`, wenn sie nicht bekannt sind —
 * nie `true` oder 0.
 */
export interface ApprovalHostView {
  readonly state: "running" | "no_host" | "unavailable" | "not_permitted";
  readonly complete: boolean | null;
  readonly unsearchedChats: number | null;
}

/** Aufgelöste Anfrage, so wie `approval.resolve` sie bestätigt. */
export interface ApprovalResolutionRecord {
  readonly request: string;
  readonly session: string;
  readonly decision: ReviewDecision;
  readonly resolvedAt: string;
  readonly actor: ApprovalActor;
}

/**
 * Ergebnis eines Auflösungsversuchs.
 *
 * - `route-missing`: es gibt keinen Weg zum Server.
 * - `ok`: die Entscheidung ist gespeichert.
 * - `error`: sicher abgelehnt; ein neuer Versuch ist möglich.
 * - `closed`: die Anfrage ist unbekannt, schon beantwortet oder abgelaufen.
 * - `uncertain`: niemand weiß, ob die Entscheidung gespeichert wurde.
 */
export type ApprovalSubmitResult =
  | { readonly status: "route-missing"; readonly operation: string }
  | { readonly status: "ok"; readonly resolution: ApprovalResolutionRecord }
  | { readonly status: "error"; readonly operation: string; readonly message: string }
  | { readonly status: "closed"; readonly operation: string; readonly message: string }
  | { readonly status: "uncertain"; readonly operation: string };

/** Ladezustand der offenen Anfragen; ein `error` ist nie eine leere Liste. */
export type PendingApprovalsResult =
  | { readonly status: "loading" }
  | { readonly status: "route-missing"; readonly operation: string }
  | { readonly status: "error"; readonly operation: string; readonly message: string }
  | {
      readonly status: "ok";
      readonly items: readonly PendingApprovalView[];
      /** Mehr Anfragen liefert der Server nicht auf einmal. */
      readonly limit: number;
      /** Fehlt bei einem Server, der keinen Sitzungs-Host kennt. */
      readonly host?: ApprovalHostView;
    };
