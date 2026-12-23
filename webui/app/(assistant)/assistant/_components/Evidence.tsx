import { useEffect, useState, type JSX } from "react";

import {
  actions, advice, answers, approvals, checks, consequences, effects, operations, preferences, progress,
  proposalEffects, proposalTitles, reversibilities, setupPlans, setupQuestion, setupTopologies, sources, stepActions, stepDetails,
  stepReasons, stepStates, stepTargets, stepTitles, uncertainties,
  healthChecks, healthExpiries, healthReasons, healthStates, type ExtendedHealth,
  type Candidate, type Detail, type Incidents, type Operation, type PreparedProposal, type Prior, type Proposal,
  type Reference, type SelectionProposal, type Setup, type SetupStep, type SetupSteps,
  doneSteps, limits, openSteps, protectedTargets, reviewOutcomes, reviewReadings, stepBlocks, targetClasses, type Containment, type PlanStep, type Review,
} from "@/lib/assistantEvidence";
import type { Run } from "./useAssistant";

type Props = { busy: boolean; run: Run };

function Time({ value }: { value: string | number }) {
  const date = new Date(typeof value === "number" ? value * 1000 : value);
  return <time dateTime={date.toISOString()}>{date.toLocaleString("de-DE", {
    dateStyle: "short", timeStyle: "medium",
  })}</time>;
}

/** Copies fixed text for the operator. It starts nothing. */
function Copy({ label, text }: { label: string; text: string }) {
  const [status, setStatus] = useState("");
  return <>
    <button onClick={() => void Promise.resolve().then(() => navigator.clipboard.writeText(text)).then(
      () => setStatus("Kopiert."),
      () => setStatus("Kopieren ist nicht möglich. Markiere den Text und kopiere ihn selbst."),
    )}>{label}</button>
    {status && <span role="status">{status}</span>}
  </>;
}

/** The deadline ends only the display of this one proposal. */
function useExpired(value: SelectionProposal | PreparedProposal): boolean {
  const [expired, setExpired] = useState<SelectionProposal | PreparedProposal>();
  useEffect(() => {
    const timer = window.setTimeout(() => setExpired(value), value.valid_ms);
    return () => window.clearTimeout(timer);
  }, [value]);
  return expired === value;
}

function Expired() {
  return <p role="status">Der Vorschlag wird nicht mehr angezeigt. Prüfe die Übergabe erneut.</p>;
}

/** Comparison values for the local operator. There is no action here, and the
 * identifier is never interpolated into the command. */
function SetupProposal({ value, copy }: { value: SelectionProposal; copy: boolean }) {
  if (useExpired(value)) return <Expired />;
  return <>
    <h4>Diese UIA ab dem nächsten Start als Profilstandard verwenden?</h4>
    <dl className="assistant-facts">
      {(Object.keys(effects) as (keyof typeof effects)[]).map(key =>
        <div key={key}><dt>{effects[key]}</dt><dd>{value[key] ? "Ja" : "Nein"}</dd></div>)}
      <div><dt>Gültig bis</dt><dd><Time value={value.expires_at} /></dd></div>
    </dl>
    <p>Der lokale Operator muss einen neuen Plan mit beiden Werten prüfen und die Änderung gesondert freigeben. Diese Ansicht kann das Profil nicht ändern.</p>
    <p><code>harw setup plan --step select-uia</code></p>
    <dl className="assistant-facts">
      <div><dt><code>--definition</code></dt><dd><code><bdi>{value.definition}</bdi></code></dd></div>
      <div><dt><code>--expect-proposal</code></dt><dd><code>{value.review_key}</code></dd></div>
    </dl>
    {copy && <div className="assistant-bar"><Copy label="Vergleichswert kopieren" text={value.review_key} /></div>}
  </>;
}

function preparedEffect(value: PreparedProposal): string {
  switch (value.kind) {
    case "select_model": return "Gilt ab dem nächsten Start. Startet nichts neu.";
    case "check_provider":
    case "check_gateway": return "Nur eine Prüfung. Ändert nichts und startet nichts neu.";
    case "repair_step": return stepDetails[value.repair];
  }
}

function preparedFlags(value: PreparedProposal): [string, boolean][] {
  switch (value.kind) {
    case "select_model": return [
      [proposalEffects.replaces_selection, value.replaces_selection],
      [proposalEffects.remote_processor, value.remote_processor],
    ];
    case "check_provider": return [
      [proposalEffects.remote_processor, value.remote_processor],
      [proposalEffects.sends_credential, value.sends_credential],
    ];
    case "check_gateway":
    case "repair_step": return [];
  }
}

/** A model switch, a check or a repair for the local operator. Like above, the
 * values stay separate from the command and nothing here runs it. */
function PreparedSetupProposal({ value }: { value: PreparedProposal }) {
  if (useExpired(value)) return <Expired />;
  const title = proposalTitles[value.kind];
  return <>
    <h4>{value.kind === "repair_step" ? `${title}: ${stepTitles[value.repair]}` : title}</h4>
    <dl className="assistant-facts">
      {preparedFlags(value).map(([name, enabled]) =>
        <div key={name}><dt>{name}</dt><dd>{enabled ? "Ja" : "Nein"}</dd></div>)}
      <div><dt>Gültig bis</dt><dd><Time value={value.expires_at} /></dd></div>
    </dl>
    <p>{preparedEffect(value)}</p>
    <p>Der Operator führt diesen Befehl auf dem Rechner mit den Werten darunter aus, prüft den neuen Plan und gibt ihn gesondert frei. Eine geänderte Konfiguration macht den Schlüssel ungültig. Diese Ansicht führt nichts aus.</p>
    <p><code>{value.command}</code></p>
    <dl className="assistant-facts">
      {"provider" in value && <>
        <div><dt><code>--provider</code></dt><dd><code><bdi>{value.provider}</bdi></code></dd></div>
        <div><dt><code>--model-id</code></dt><dd><code><bdi>{value.model}</bdi></code></dd></div>
      </>}
      <div><dt><code>--expect-proposal</code></dt><dd><code>{value.review_key}</code></dd></div>
    </dl>
    <div className="assistant-bar">
      <Copy label="Befehl kopieren" text={value.command} />
      <Copy label="Vergleichswert kopieren" text={value.review_key} />
    </div>
  </>;
}

function OfferedProposal({ value, copy }: { value: Proposal; copy: boolean }) {
  if (value.kind === undefined) return <SetupProposal value={value} copy={copy} />;
  if (value.kind === "unsupported") return <p>Diese Version unterstützt diesen Vorschlag nicht.</p>;
  return <PreparedSetupProposal value={value} />;
}

function StepCard({ step, busy, run }: Props & { step: SetupStep }) {
  const title = stepTitles[step.id];
  const drift = step.reason === "drift";
  // A changed step is open again, never ready or confirmed.
  const reopened = drift && (step.state === "ready" || step.state === "verified");
  return <article>
    <h5>{title}</h5>
    <p>{stepDetails[step.id]}</p>
    <dl className="assistant-facts">
      <div><dt>Bedarf</dt><dd>{step.required ? "Erforderlich" : "Optional"}</dd></div>
      <div><dt>Betrifft</dt><dd>{stepTargets[step.target]}</dd></div>
      <div><dt>Stand</dt><dd>{reopened ? "Wieder offen" : stepStates[step.state]}</dd></div>
      {step.reason && <div><dt>Grund</dt><dd>{stepReasons[step.reason]}</dd></div>}
      {step.observed_at && <div><dt>Beleg vom</dt><dd><Time value={step.observed_at} /></dd></div>}
    </dl>
    <p>{stepActions[step.action]}</p>
    {step.command && <p><code>{step.command}</code></p>}
    {(step.command || step.recheckable) && <div className="assistant-bar">
      {step.command && <Copy label="Befehl kopieren" text={step.command} />}
      {step.recheckable && <button disabled={busy} aria-label={`${title}: Erneut prüfen`}
        onClick={() => void run({ action: "setup", recheck: step.id })}>Erneut prüfen</button>}
    </div>}
    {!step.recheckable && <p>Eine neue Prüfung braucht das Netzwerk oder Zugangsdaten und läuft nur auf dem Rechner.</p>}
  </article>;
}

/** The plan of the assistant's computer. Every change stays with its operator. */
function Steps({ value, busy, run }: Props & { value: SetupSteps }) {
  return <section>
    <h4>Einrichtungsplan</h4>
    <p>{value.topology && `${setupTopologies[value.topology]} · `}{setupPlans[value.state]}</p>
    {value.command && <>
      <p><code>{value.command}</code></p>
      <div className="assistant-bar"><Copy label="Befehl kopieren" text={value.command} /></div>
    </>}
    {value.done !== null && value.total !== null
      && <p>{value.done} von {value.total} erforderlichen Schritten bestätigt</p>}
    <p>Auf dem Rechner gelesen am <Time value={value.observed_at} /></p>
    {value.steps.length > 0 && <p>Jeder Plan wird auf dem Rechner geprüft und bestätigt. Diese Ansicht führt nichts aus.</p>}
    {value.steps.map(step => <StepCard key={step.id} step={step} busy={busy} run={run} />)}
  </section>;
}

/** The unsent text of the main conversation. `take` replaces it and sends nothing. */
type Ask = { draft: string; take: (text: string) => void };

/** The host does not report whether the model may see the results. */
function SetupQuestion({ approval, busy, ask }: { approval: string; busy: boolean; ask?: Ask }) {
  const text = ask && setupQuestion(ask.draft);
  return <section>
    {ask && <div className="assistant-bar">
      <button disabled={busy || text === undefined}
        onClick={() => { if (text !== undefined) ask.take(text); }}>Frage zur Einrichtung</button>
    </div>}
    {ask && text === undefined
      && <p>Dein Entwurf beginnt mit einem anderen Befehl oder ist zu lang. Er bleibt unverändert.</p>}
    <p>Das Modell deines Assistenten erhält diese Prüfergebnisse erst, wenn du es für dieses Gerät auf dem Rechner mit diesem Befehl freigibst; bis dahin siehst du sie nur hier.</p>
    <p><code>{approval}</code></p>
    <div className="assistant-bar"><Copy label="Befehl kopieren" text={approval} /></div>
  </section>;
}

/** Further rows of a recurring check. Missing rows are never shown as healthy. */
function FurtherChecks({ value, observed }: { value?: ExtendedHealth; observed: string }) {
  if (!value) return <p>Weitere Prüfungen: Es wurde nichts geprüft oder nichts übertragen.</p>;
  return <section>
    <h4>Weitere Prüfungen vom <Time value={observed} /></h4>
    <dl className="assistant-facts">
      {value.rows.map(row => <div key={row.check}>
        <dt>{healthChecks[row.check]}</dt>
        <dd>
          {healthStates[row.state]} · {healthReasons[row.reason]}
          {row.check === "access_expiry" && value.expires_within
            && ` · Ein Zugriff endet ${healthExpiries[value.expires_within]}.`}
          {row.check === "update" && value.latest_version
            && <> · Neuere Version: <bdi>{value.latest_version}</bdi></>}
          {row.command && <> · <code>{row.command}</code></>}
        </dd>
      </div>)}
    </dl>
  </section>;
}

export function SetupEvidence({ setup, busy, run, ask }: Props & { setup?: Setup; ask?: Ask }): JSX.Element {
  const handoff = setup?.status === "ready" ? setup.handoff : undefined;
  const health = handoff?.health;
  return (
    <>
      <h3>Einrichtung</h3>
      <button disabled={busy} onClick={() => void run({ action: "setup" })}>Übergabe prüfen</button>
      {setup?.status === "unavailable" && <p>Der Einrichtungsstand ist auf diesem Gerät nicht verfügbar.</p>}
      {handoff === null && <p>Keine Einrichtung geteilt.</p>}
      {handoff && <article>
        <p>Übergeben am <Time value={handoff.handed_off_at} /></p>
        {handoff.proposal && <OfferedProposal value={handoff.proposal} copy={handoff.steps !== undefined} />}
        {handoff.steps && <Steps value={handoff.steps} busy={busy} run={run} />}
        {handoff.steps?.question_approval !== undefined
          && <SetupQuestion approval={handoff.steps.question_approval} busy={busy} ask={ask} />}
        {health ? <>
          <h4>Lokale Momentaufnahme vom <Time value={health.observed_at} /></h4>
          <dl className="assistant-facts">
            {(Object.keys(checks) as (keyof typeof checks)[]).map(key =>
              <div key={key}><dt>{checks[key]}</dt><dd>{health[key] ? "Ja" : "Nein"}</dd></div>)}
          </dl>
          <p>Die lokale Prüfung gibt keine Auskunft über die aktuelle Verbindung zum Anbieter oder Gateway.</p>
          <FurtherChecks value={health.extended} observed={health.observed_at} />
        </> : <p>Keine lokalen Prüfergebnisse geteilt.</p>}
      </article>}
    </>
  );
}

function Finding({ row }: {
  row: { sentinel: string; sequence: string; finding: string; digest: string };
}) {
  return <dl className="assistant-facts">
    <div><dt>Fund</dt><dd><bdi>{row.finding}</bdi></dd></div>
    <div><dt>Sentinel</dt><dd><bdi>{row.sentinel}</bdi></dd></div>
    <div><dt>Folgenummer</dt><dd>{row.sequence}</dd></div>
    <div><dt>Prüfsumme</dt><dd><code>{row.digest}</code></dd></div>
  </dl>;
}

function operationText(operation: Operation) {
  switch (operation.kind) {
    case "reconcile_receipt": return `Originalbeleg zu „${actions[operation.action]}“ klären`;
    case "enforcement_proposal": return `Schutzmaßnahme „${actions[operation.action]}“ erwägen`;
    default: return operations[operation.kind];
  }
}

function reasonText(reasons: (keyof typeof uncertainties)[]) {
  return reasons.map(reason => uncertainties[reason]).join(", ");
}

function Recommendation({ value }: { value: Candidate }) {
  switch (value.state) {
    case "not_granted": return <p>Empfehlung: nicht freigegeben</p>;
    case "unreadable": return <p>Empfehlung: unbekannt, das Vorfallprotokoll ist nicht lesbar</p>;
    case "none_stored": return <p>Empfehlung: keine gespeichert</p>;
    case "stored": return <>
      <dl className="assistant-facts">
        <div><dt>Empfehlung</dt><dd>{operationText(value.operation)}</dd></div>
        <div><dt>Wirkung</dt><dd>{consequences[value.consequence]} · {reversibilities[value.reversibility]}</dd></div>
        <div><dt>Erforderlich</dt><dd>{approvals[value.approval]}</dd></div>
        <div><dt>Erstellt</dt><dd><Time value={value.created_unix} /></dd></div>
        <div><dt>Frist</dt><dd><Time value={value.deadline_unix} /></dd></div>
        <div><dt>Stand</dt><dd>{progress[value.progress]}</dd></div>
        {!!value.uncertainty?.length && <div><dt>Unsicher</dt><dd>{reasonText(value.uncertainty)}</dd></div>}
      </dl>
      {value.stale && <p>Veraltet: Fakten oder Frist haben sich geändert.</p>}
    </>;
  }
}

/** Withheld answers are unknown, so the list never claims that there are none. */
function References({ title, rows = [], withheld = false }: {
  title: string; rows?: Reference[]; withheld?: boolean;
}) {
  return <>
    <h5>{title}</h5>
    {rows.length > 0 && <ul>{rows.map(({ reference, stale }, index) => <li key={index}>
      {sources[reference.source]} · {reference.observed_unix == null
        ? "Zeit unbekannt" : <Time value={reference.observed_unix} />}
      {reference.incomplete && " · unvollständig"}{stale && " · veraltet"}
    </li>)}</ul>}
    {withheld ? <p>Operatorantworten sind in dieser Ansicht nicht sichtbar.</p>
      : rows.length === 0 && <p>keine bekannt</p>}
  </>;
}

function PriorDecisions({ value }: { value: Prior }) {
  if (value.state !== "compared") {
    return <p>{value.state === "not_granted" ? "Frühere Entscheidungen: nicht freigegeben"
      : "Frühere Entscheidungen: mit den aktuellen Belegen nicht vergleichbar"}</p>;
  }
  const { decisions = [], omitted = 0, preferences: reviewed = [] } = value;
  return <>
    {decisions.length || omitted ? <>
      <h5>Frühere Entscheidungen in vergleichbaren Fällen</h5>
      <ul>
        {decisions.map((row, index) => <li key={index}>
          {answers[row.answer]} · <Time value={row.decided_unix} />{row.pinned && " · angeheftet"}
        </li>)}
        {omitted > 0 && <li>{omitted} weitere nicht gezeigt</li>}
      </ul>
    </> : <p>Frühere Entscheidungen: kein vergleichbarer Fall</p>}
    {reviewed.length > 0 && <p>Deine geprüften Vorlieben: {reviewed.map(key => preferences[key]).join(", ")}</p>}
  </>;
}

// The colour only repeats the words.
const good = "🟢", look = "🟡", open = "⚪";

function stepLine({ action, status }: PlanStep, done: string): [string, string] {
  if (status.state === "applied") return [done, doneSteps[action]];
  if (status.state === "blocked") return [look, `nicht möglich, ${stepBlocks[status.reason]}`];
  return [status.state === "waiting" ? open : look, openSteps[status.state]];
}

/** What the last readback shows. Unknown and outdated are never marked as good. */
function Protection({ value, observed }: { value: Containment; observed: number }) {
  const outdated = observed >= value.deadline_unix;
  const done = outdated ? open : good;
  const rows = (Object.keys(limits) as (keyof typeof limits)[]).map(key => {
    const row = value.dimensions.find(item => item.dimension === key);
    return { name: limits[key] + (row?.partial ? " (nur teilweise)" : ""), state: row?.state ?? "unknown" };
  });
  const names = (state: string) => rows.filter(row => row.state === state).map(row => row.name).join(", ");
  const applied = names("applied"), missing = names("not_applied"), unknown = names("unknown");
  const times = value.dimensions.filter(row => row.state !== "unknown").map(row => row.observed_unix ?? 0);
  const oldest = Math.min(...times);
  return <>
    <h5>Schutz des Ziels</h5>
    {outdated && <p>Veraltet: Fakten oder Frist haben sich geändert.</p>}
    <p>Ziel: {value.class ? targetClasses[value.class] : "unbekannt"} · Laufende Aufgaben: {value.tasks ?? "unbekannt"}</p>
    <p>{!!value.protected?.length && `${look} `}Muss weiterlaufen: {value.protected === null ? "unbekannt"
      : value.protected.map(key => protectedTargets[key]).join(", ") || "nichts bekannt"}</p>
    <p>{applied ? done : open} Aktiv: {applied || "nichts bestätigt"}</p>
    {missing && <p>{look} Nicht aktiv: {missing}</p>}
    {unknown && <p>{open} Unbekannt: {unknown}</p>}
    {times.length > 0 && <p>Stand gelesen: {oldest > 0 ? <Time value={oldest} /> : "Zeit unbekannt"}</p>}
    {value.steps.map((step, index) => {
      const [mark, text] = stepLine(step, done);
      return <p key={step.action}>{mark} Schritt {index + 1}, {actions[step.action]}: {text}</p>;
    })}
  </>;
}

function SecondOpinions({ rows }: { rows: Review[] }) {
  return <>
    <h5>Zweite Meinungen</h5>
    {rows.map((row, index) => <p key={index}>
      {row.stale ? open : row.outcome === "agrees" ? good : row.outcome === "disagrees" ? look : open}{" "}
      <bdi>{row.author}</bdi>: {reviewOutcomes[row.outcome]} · {reviewReadings[row.reading]} · <Time value={row.created_unix} />
      {row.conclusion_included && " · kannte die erste Einschätzung"}{row.stale && " · veraltet"}
    </p>)}
  </>;
}

// What the assistant has stored about a case. An older server leaves it out,
// and every part has its own reason for being absent.
const leanings = {
  likely_harmful: "wahrscheinlich schädlich",
  likely_legitimate: "wahrscheinlich berechtigt",
  inconclusive: "nicht entscheidbar",
};
const hypotheses = {
  harmful_activity: "Schädliche Aktivität",
  legitimate_activity: "Berechtigte Aktivität",
  incomplete_observation: "Unvollständige Beobachtung",
};
const questions = {
  activity_expected: "War diese Aktivität erwartet?",
  recent_change_approved: "War eine kürzliche Änderung freigegeben?",
  target_owner_known: "Wer ist für das Ziel zuständig?",
  sensor_coverage_restored: "Ist die Sensorabdeckung wiederhergestellt?",
  receipt_reconciled: "Ist der Originalbeleg geklärt?",
  similar_findings_elsewhere: "Gibt es anderswo ähnliche Befunde?",
};
const linkKinds = { session: "Chat", terminal: "Terminal", work: "Auftrag" };
const opened = "geöffnet oder verbunden", closed = "geschlossen oder getrennt", withdrawn = "Zugriff entzogen",
  refused = "abgelehnt", allowed = "zugelassen", noResult = "kein sichtbares Ergebnis";
// Only the outcome matters here, not the exact event.
const linkEvents = {
  device_admitted: opened, terminal_opened: opened, terminal_open_replayed: opened, terminal_attached: opened,
  terminal_detached: closed, terminal_close_accepted: closed, terminal_exited: closed, terminal_channel_ended: closed,
  device_revoked: withdrawn, device_policy_invalidated: withdrawn, terminal_revoked: withdrawn,
  device_refused: refused, terminal_control_refused: refused, command_refused: refused, tool_refused: refused,
  sandbox_refused: refused,
  command_admitted: allowed, tool_admitted: allowed,
  terminal_lost: noResult, command_receipt_only: noResult, command_unavailable: noResult,
  tool_result_withheld: noResult,
};
const checkStates = {
  running: "läuft",
  complete: "vollständig",
  partial: "nur teilweise vollständig",
  not_allowed: "nicht erlaubt",
  budget_used: "Grenze ausgeschöpft",
  permission_busy: "Erlaubnis wird von einer anderen Prüfung benutzt",
  withdrawn: "Erlaubnis entzogen",
  outcome_unknown: "Ausgang unbekannt",
};
const planTexts = {
  planned: "",
  recovered: "Wiederherstellung bestätigt, ",
  reopened: "wieder offen, weil sich nach der letzten Bestätigung etwas geändert hat. ",
};

type Source = keyof typeof sources;
type Absent = "not_granted" | "unreadable" | "none";
type Part<T extends object> = Absent | T;
type Limited<T> = { rows: T[]; omitted: number };
type Held = { source: Source; observed?: number; incomplete: boolean };
type Assessed = {
  leaning: keyof typeof leanings; model: string; created: number; stale: boolean;
  hypotheses: { kind: keyof typeof hypotheses; supporting: Source[]; contradicting: Source[] }[];
  counterevidence: Source[]; uncertainty: (keyof typeof uncertainties)[]; questions: (keyof typeof questions)[];
};
type Link = {
  kind: keyof typeof linkKinds; reference: string; event: keyof typeof linkEvents; observed: number;
  certain: boolean; incomplete: boolean; current: boolean;
};
type Check = { state: keyof typeof checkStates; started: number; observed?: number; recording: boolean };
type Analysis = { state: "reserved" | "submitted" | "finished"; succeeded?: boolean; reference?: Held };
type Plan = { state: keyof typeof planTexts; revision: number; steps: number; done: number; blockers: number };
type Work = {
  assessment: Part<Assessed>; links: Part<Limited<Link>>; checks: Part<Limited<Check>>;
  evidence: Part<Limited<Held>>; analysis: Part<Analysis>; recovery: Part<Plan>;
};
type Fields = Record<string, unknown>;

function need(condition: boolean): asserts condition {
  if (!condition) throw new Error("unreadable work");
}

function fields(value: unknown): Fields {
  need(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}

function flag(value: unknown): boolean {
  need(typeof value === "boolean");
  return value;
}

function count(value: unknown): number {
  need(typeof value === "number" && Number.isSafeInteger(value) && value >= 0);
  return value;
}

/** Seconds that a date can hold. */
function second(value: unknown): number {
  const at = count(value);
  need(at <= 8_640_000_000_000);
  return at;
}

function named<K extends string>(names: Record<K, string>, value: unknown): K {
  need(typeof value === "string" && Object.hasOwn(names, value));
  return value as K;
}

function list<T>(value: unknown, most: number, read: (row: unknown) => T): T[] {
  need(Array.isArray(value) && value.length <= most);
  return (value as unknown[]).map(row => read(row));
}

function held(value: unknown): Held {
  const row = fields(value);
  return {
    source: named(sources, row.source), incomplete: flag(row.incomplete),
    observed: row.observed_unix == null ? undefined : second(row.observed_unix),
  };
}

function part<T extends object>(value: unknown, none: string, read: (row: Fields) => T): Part<T> {
  const row = fields(value);
  if (row.state === "not_granted" || row.state === "unreadable") return row.state;
  return row.state === none ? "none" : read(row);
}

function some<T>(row: Fields, state: string, most: number, read: (row: unknown) => T): Limited<T> {
  need(row.state === state);
  const rows = list(row.rows, most, read);
  need(rows.length > 0);
  return { rows, omitted: count(row.omitted ?? 0) };
}

function assessed(row: Fields): Assessed {
  need(row.state === "stored" && typeof row.model === "string" && row.model !== "" && row.model.length <= 1024);
  const result = fields(row.result);
  const from = (value: unknown) => list(value, 8, item => named(sources, item));
  const shown = list(result.hypotheses, 3, item => {
    const hypothesis = fields(item);
    return {
      kind: named(hypotheses, hypothesis.kind),
      supporting: from(hypothesis.supporting), contradicting: from(hypothesis.contradicting),
    };
  });
  need(shown.length > 0);
  return {
    leaning: named(leanings, result.assessment), model: row.model,
    created: second(row.created_unix), stale: flag(row.stale), hypotheses: shown,
    counterevidence: from(result.counterevidence),
    uncertainty: list(result.uncertainty, 6, item => named(uncertainties, item)),
    questions: list(result.next_questions, 4, item => named(questions, item)),
  };
}

function link(value: unknown): Link {
  const row = fields(value);
  need(typeof row.reference === "string" && /^[0-9a-f]{12}$/.test(row.reference));
  return {
    kind: named(linkKinds, row.kind), reference: row.reference, event: named(linkEvents, row.event),
    observed: second(row.observed_unix), certain: flag(row.certain), incomplete: flag(row.incomplete),
    current: flag(row.current),
  };
}

function checked(value: unknown): Check {
  const row = fields(value);
  return {
    state: named(checkStates, row.state), started: second(row.started_unix),
    observed: row.observed_unix == null ? undefined : second(row.observed_unix),
    recording: flag(row.recording_proposed),
  };
}

function analysis(row: Fields): Analysis {
  const { state } = row;
  if (state === "reserved" || state === "submitted") return { state };
  need(state === "finished");
  return {
    state: "finished",
    succeeded: row.succeeded == null ? undefined : flag(row.succeeded),
    reference: row.reference == null ? undefined : held(row.reference),
  };
}

function plan(row: Fields): Plan {
  const read = {
    state: named(planTexts, row.state), revision: count(row.revision), steps: count(row.steps),
    done: count(row.done), blockers: count(row.blockers),
  };
  need(read.revision > 0 && read.done <= read.steps);
  return read;
}

/** Undefined if the server did not send it, null if it cannot be read. */
function readWork(value: unknown): Work | null | undefined {
  if (value === undefined) return undefined;
  try {
    const work = fields(value);
    return {
      assessment: part(work.assessment, "none_stored", assessed),
      links: part(work.links, "none_observed", row => some(row, "linked", 4, link)),
      checks: part(work.checks, "none_stored", row => some(row, "stored", 4, checked)),
      evidence: part(work.evidence, "none_stored", row => some(row, "stored", 8, held)),
      analysis: part(work.analysis, "none_stored", analysis),
      recovery: part(work.recovery, "no_plan", plan),
    };
  } catch {
    return null;
  }
}

function Moment({ value }: { value?: number }) {
  return value ? <Time value={value} /> : <>Zeit unbekannt</>;
}

function Missing({ name, why }: { name: string; why: Absent }) {
  return <p>{name}: {why === "not_granted" ? "nicht freigegeben"
    : why === "unreadable" ? "unbekannt, der Eintrag ist nicht lesbar" : "nichts gespeichert"}</p>;
}

function sourceText(rows: Source[]) {
  return rows.map(row => sources[row]).join(", ") || "nichts genannt";
}

/** The answer of the model stays unconfirmed. */
function ModelAssessment({ value, withheld }: { value: Assessed; withheld: boolean }) {
  return <>
    <p>Einschätzung des Modells: {leanings[value.leaning]}, nicht bestätigt</p>
    <p>Modell <bdi>{value.model}</bdi> · <Moment value={value.created} />{value.stale && " · veraltet"}</p>
    <ul>{value.hypotheses.map((row, index) => <li key={index}>
      {hypotheses[row.kind]}: dafür {sourceText(row.supporting)} · dagegen {sourceText(row.contradicting)}
    </li>)}</ul>
    {value.counterevidence.length > 0 && <p>Spricht dagegen: {sourceText(value.counterevidence)}</p>}
    {value.uncertainty.length > 0 && <p>Unsicher: {reasonText(value.uncertainty)}</p>}
    {value.questions.length > 0 && <p>Offene Fragen: {value.questions.map(row => questions[row]).join(" ")}</p>}
    {withheld && <p>Operatorantworten sind in dieser Ansicht nicht sichtbar.</p>}
  </>;
}

function LimitedList<T>({ title, value, show }: {
  title: string; value: Limited<T>; show: (row: T) => JSX.Element;
}) {
  return <>
    <h6>{title}</h6>
    <ul>
      {value.rows.map((row, index) => <li key={index}>{show(row)}</li>)}
      {value.omitted > 0 && <li>{value.omitted} weitere nicht gezeigt</li>}
    </ul>
  </>;
}

/** An analysis without a known report is neither a good nor a bad result. */
function analysisText(value: Analysis): string {
  switch (value.state) {
    case "reserved": return "vorgemerkt, Beginn nicht bestätigt";
    case "submitted": return "übergeben, noch kein Ergebnis";
    case "finished":
      if (value.succeeded === undefined) return "beendet, ob es einen geprüften Bericht gibt, ist unbekannt";
      return value.succeeded ? "beendet, geprüfter Bericht vorhanden" : "beendet, kein geprüfter Bericht";
  }
}

/** Shows no digest of an evidence and has no action. */
function StoredWork({ value, withheld }: { value: Work; withheld: boolean }) {
  const { assessment, links, checks: rows, evidence, analysis: apart, recovery } = value;
  const linked = "Verknüpfungen mit deinen Chats, Terminals und Aufträgen";
  return <>
    <h5>Von diesem Assistenten gespeichert</h5>
    {typeof assessment === "string" ? <Missing name="Einschätzung des Modells" why={assessment} />
      : <ModelAssessment value={assessment} withheld={withheld} />}
    {typeof links !== "string" ? <LimitedList title={linked} value={links} show={row => <>
      {linkKinds[row.kind]} <bdi>{row.reference}</bdi> · {linkEvents[row.event]} · <Moment value={row.observed} />
      {row.certain ? " · sicher" : " · unsicher"}{row.incomplete && " · frühere Beobachtungen fehlen"}
      {!row.current && " · aus einem früheren Start des Servers"}
    </>} /> : links === "none" ? <p>Verknüpfungen: keine beobachtet. Das schließt keine aus.</p>
      : <Missing name={linked} why={links} />}
    {typeof rows === "string" ? <Missing name="Prüfergebnisse" why={rows} />
      : <LimitedList title="Prüfergebnisse" value={rows} show={row => <>
        {checkStates[row.state]} · begonnen <Moment value={row.started} />
        {row.observed !== undefined && <> · Ergebnis <Moment value={row.observed} /></>}
        {row.recording && " · schlägt eine Aufzeichnung vor, die deine gesonderte Freigabe braucht"}
      </>} />}
    {typeof evidence === "string" ? <Missing name={sources.preserved_snapshot} why={evidence} />
      : <LimitedList title={sources.preserved_snapshot} value={evidence} show={row => <>
        {sources[row.source]} · <Moment value={row.observed} />{row.incomplete && " · unvollständig"}
      </>} />}
    {typeof apart === "string" ? <Missing name={sources.isolated_analysis} why={apart} />
      : <p>{sources.isolated_analysis}: {analysisText(apart)}{apart.reference && <>
        {" · "}<Moment value={apart.reference.observed} />{apart.reference.incomplete && " · unvollständig"}
      </>}</p>}
    {typeof recovery === "string" ? <Missing name="Wiederherstellungsplan" why={recovery} />
      : <p>Wiederherstellungsplan, Fassung {recovery.revision}: {planTexts[recovery.state]}{recovery.done} von{" "}
        {recovery.steps} Schritten erledigt, offene Hindernisse: {recovery.blockers}</p>}
  </>;
}

/** Context beside a case. It has no action and preselects no answer. */
function Assessment({ value }: { value: Detail | null }) {
  if (value === null) return <p>Für diesen Vorfall sind keine Details freigegeben oder bestätigt.</p>;
  const { coverage = [], evidence } = value;
  const work = readWork((value as { work?: unknown }).work);
  return <section>
    <h4>Einschätzung zu diesem Vorfall</h4>
    <Recommendation value={value.candidate} />
    {value.containment && <Protection value={value.containment} observed={value.observed_unix} />}
    {!!value.reviews?.length && <SecondOpinions rows={value.reviews} />}
    <References title="Stützende Belege" rows={evidence.supporting} />
    <References title="Widersprechende Belege" rows={evidence.contradicting} withheld={evidence.answers_withheld} />
    <p>{coverage.length ? `Aktuelle Lücken: ${reasonText(coverage)}` : "Keine bekannte Lücke in den aktuellen Daten"}</p>
    {work ? <StoredWork value={work} withheld={evidence.answers_withheld} />
      : <p>Eigene Arbeit zu diesem Vorfall: unbekannt. {work === null ? "Die Angaben sind nicht lesbar."
        : "Der Server hat sie nicht übertragen."}</p>}
    <PriorDecisions value={value.prior} />
    <p>Frühere Entscheidungen sind nur Kontext. Sie wählen keine Antwort vor.</p>
  </section>;
}

export function IncidentEvidence({ view, busy, run }: Props & { view?: Incidents }): JSX.Element {
  return (
    <section className="assistant-details">
      <h2>Zugewiesene Sicherheitsfälle</h2>
      <p>Die DoD-Freigabe gilt unabhängig vom Gespräch. Diese Ansicht ist schreibgeschützt.</p>
      <button disabled={busy} onClick={() => void run({ action: "assigned_incidents" })}>
        {view?.status === "original" ? "Zurück zu den aktuellen Fällen" : "Zuweisungen abrufen"}
      </button>
      {view?.status === "unavailable" && <p>Die DoD-Ansicht ist für dieses Gerät nicht verfügbar.</p>}
      {view?.status === "changed" && <p role="status">Die Zuweisung oder Frage ist nicht mehr aktuell. Rufe die Fälle erneut ab.</p>}
      {view?.status === "ready" && (view.rows.length ? view.rows.map(row => (
        <article key={row.sentinel + "/" + row.sequence}>
          <h3><bdi>{row.rule}</bdi></h3>
          <p>{advice[row.advice]}</p>
          <p>Zuweisung {row.revision} · gültig bis <Time value={row.expires} /></p>
          <Finding row={row} />
          <p>Weitere Arbeit zu einem Befund forderst du unter Verwaltung im Abschnitt Serverschutz an.</p>
          {row.detail !== undefined && <Assessment value={row.detail} />}
          {row.review ? <button disabled={busy}
            onClick={() => void run({ action: "original_question", review: row.review! })}>Originalfrage öffnen</button>
            : <p>Keine aktuelle Frage auf dieser Seite.</p>}
        </article>
      )) : <p>Für diese UIA ist auf der aktuellen Seite kein Sicherheitsfall sichtbar.</p>)}
      {view?.status === "original" && <article>
        <h3>Originalfrage zu <bdi>{view.rule}</bdi></h3>
        <p>Frage {view.revision} vom <Time value={view.asked} /> · offen bis <Time value={view.expires} /></p>
        <p>Sensor <bdi>{view.sensor}</bdi> · Schweregrad <bdi>{view.severity}</bdi></p>
        <Finding row={view} />
        <p>Zuweisung gültig bis <Time value={view.assignment_expires} /></p>
        <p>Prüfe die Frage im DoD-Posteingang auf einem dafür freigegebenen Gerät. Vergleiche Fund, Prüfsumme und Revision vor deiner Entscheidung.</p>
      </article>}
    </section>
  );
}
