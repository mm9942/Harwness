import { useState, type ComponentProps, type JSX } from "react";

import type { Activity, ActivityKind, Model, Session } from "@/lib/assistant";
import { SetupEvidence } from "./Evidence";
import { CodeForm } from "./CodeForm";
import { isOffered } from "./slots";
import { saveActivity, type Run, type State } from "./useAssistant";

type Props = { session: Session; state: State; busy: boolean; run: Run };

function model(row: Model): string {
  return row.provider + " / " + row.model + " · " + (row.effort ?? "Vorgabe");
}

const grants: Record<string, string> = {
  discover: "UIA auswählen", read_conversation: "Verlauf lesen", send_message: "Nachrichten senden",
  configure: "Modell wechseln", manage_lifecycle: "Pausieren und fortsetzen",
  read_persona_revision: "Persona prüfen", observe_activity: "Aufträge verfolgen", delegate_tasks: "Aufträge erteilen",
};

export function Preferences({ session, state, busy, run, ask }:
  Props & { ask?: ComponentProps<typeof SetupEvidence>["ask"] }): JSX.Element {
  const [index, setIndex] = useState(-1);
  const view = session.view!;
  const selected = state.settings?.choices[index];
  const canEdit = view.capabilities.includes("configure");
  const work = state.lifecycle?.work;
  return (
    <section className="assistant-details">
      <h2>Profil von {view.name}</h2>
      <p>Instanz <bdi>{view.instance}</bdi> · Konfiguration {view.revision}</p>
      {view.description && <p>{view.description}</p>}
      <h3>Zugriff dieses Geräts</h3>
      <p>{view.capabilities.map(capability => grants[capability] ?? "Unbekanntes Recht").join(" · ")}</p>
      {view.grant_until_revoked ? <p>Freigabe gültig bis zum Widerruf</p>
        : view.grant_expires_at && <p>Freigabe gültig bis <time dateTime={view.grant_expires_at}>
          {new Date(view.grant_expires_at).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" })}
        </time></p>}
      {view.capabilities.includes("manage_lifecycle") && <>
        <h3>Betrieb</h3>
        <button disabled={busy || session.pending} onClick={() => void run({ action: "lifecycle" })}>Betriebszustand prüfen</button>
        {state.lifecycle && <>
          <p>{state.lifecycle.paused ? "Pausiert" : "Aktiv"}</p>
          <CodeForm key={state.lifecycle.review} review={state.lifecycle.review} host={session.host}
            disabled={busy} label={state.lifecycle.paused ? "Fortsetzen" : "Pausieren"}
            onCode={code => void run({ action: "apply_lifecycle", review: state.lifecycle!.review }, code)} />
          <h4>Neue Arbeit</h4>
          {work ? <>
            <p>{work.paused ? "Pausiert" : "Wird angenommen"}</p>
            <p>Gespräch und laufende Arbeit gehen weiter.</p>
            <CodeForm key={work.review} review={work.review} host={session.host}
              disabled={busy} label={work.paused ? "Neue Arbeit fortsetzen" : "Neue Arbeit pausieren"}
              onCode={code => void run({ action: "apply_lifecycle", review: work.review }, code)} />
          </> : <p>Der Server meldet nicht, ob neue Arbeit pausiert ist.</p>}
        </>}
      </>}
      {session.permissions_supported && view.capabilities.includes("send_message")
        && view.capabilities.includes("read_conversation")
        && <SetupEvidence setup={state.setup} busy={busy} run={run} ask={ask} />}
      <h3>Persönlichkeit</h3>
      {view.capabilities.includes("read_persona_revision") ? <>
        <button disabled={busy} onClick={() => void run({ action: "persona" })}>Aktuelle Revision abrufen</button>
        {state.persona && <p>{state.persona.name} · {state.persona.revision === "0" ? "Basisprofil" : "Revision " + state.persona.revision}</p>}
      </> : <p>Für dieses Gerät ist keine Persona-Revision freigegeben.</p>}
      <p>{isOffered(session, "persona_editor")
        ? "Name und persönliche Angaben änderst du im Abschnitt „Identität und Persönlichkeit“."
        : "Persönliche Angaben und Namensänderungen verwaltest du auf dem Eigentümergerät."}</p>
      <h3>Modell und Rechenaufwand</h3>
      {canEdit ? <>
        <button disabled={busy || session.pending} onClick={() => {
          setIndex(-1);
          void run({ action: "settings" });
        }}>Freigegebene Modelle abrufen</button>
        {state.settings && <>
          <p>Aktiv · {state.settings.current ? model(state.settings.current) : "Vom Profil verwaltet"}</p>
          {state.settings.choices.length > 0 ? <label>Neue Auswahl
            <select disabled={busy} value={index} onChange={event => setIndex(Number(event.currentTarget.value))}>
              <option value={-1}>Modell auswählen</option>
              {state.settings.choices.map(({ value, review }, i) => <option
                key={review} value={i}
                disabled={!!state.settings?.current && model(value) === model(state.settings.current)}
              >{model(value)}</option>)}
            </select>
          </label> : <p>Die Bindung ist fest. Eine Änderung ist nur am Eigentümergerät möglich.</p>}
          {selected && <CodeForm key={selected.review} review={selected.review} host={session.host}
            disabled={busy} label="Modell wechseln"
            onCode={code => void run({ action: "apply_settings", review: selected.review, choice: index }, code)} />}
        </>}
      </> : <p>Für dieses Gerät ist keine Modellwahl freigegeben.</p>}
    </section>
  );
}

const activityNames: Record<string, string> = {
  pending: "Vorgemerkt", ready: "Bereit", running: "Läuft", outcome_unknown: "Ergebnis offen",
  blocked: "Blockiert", completed: "Abgeschlossen", failed: "Fehlgeschlagen",
  timed_out: "Zeitlimit erreicht", cancelled: "Abgebrochen",
};

function Progress({ job }: { job: Activity }) {
  return (
    <article>
      <h3>{activityNames[job.state] ?? "Status nicht unterstützt"}</h3>
      <p><bdi>{job.id}</bdi> · Revision {job.revision} · <time>{job.updated_at}</time></p>
      {job.attempt && <p>Versuch {job.attempt}</p>}
      {job.result && <p>Versuch {job.result.attempt} · {job.result.verified} Kriterien geprüft
        {job.result.owner_acceptance && " · Deine Entscheidung steht unter „Ergebnisse“"}</p>}
    </article>
  );
}

export function Tasks({ session, state, busy, run }: Props): JSX.Element {
  const [kind, setKind] = useState<ActivityKind>("cycle");
  const [invalid, setInvalid] = useState(false);
  const caps = session.view!.capabilities;
  const cycle = state.cycle;
  return (
    <section className="assistant-details">
      <h2>Aufträge</h2>
      {session.exportable && <>
        <p>Zuletzt hier bestätigte Nachricht</p>
        <button disabled={busy} onClick={() => void run({ action: "export_source" })}>Private Quellenreferenz speichern</button>
        {caps.includes("delegate_tasks") && <button disabled={busy} onClick={() => void run({ action: "preview_cycle" })}>Leseauftrag prüfen</button>}
      </>}
      {cycle && <article>
        <h3>Freigabe für <bdi>{cycle.id}</bdi></h3>
        <p>{cycle.read_targets} Leseziele · {cycle.checks} Prüfungen · höchstens {cycle.token_budget} Tokens</p>
        <p>Fällig am {cycle.due_at} · gültig bis {cycle.expires_at}</p>
        <p>Prüfsumme <code>{String(cycle.digest)}</code></p>
        <button onClick={() => saveActivity(cycle)}>Statusreferenz für später sichern</button>
        <CodeForm key={cycle.review} review={cycle.review} host={session.host}
          disabled={busy} label="Auftrag freigeben"
          onCode={code => void run({ action: "start_cycle", review: cycle.review }, code)} />
      </article>}
      {caps.includes("observe_activity") ? <>
        <h3>Status aus einer privaten Referenz</h3>
        <label>Auftragstyp
          <select value={kind} disabled={busy} onChange={e => setKind(e.currentTarget.value as ActivityKind)}>
            <option value="cycle">Leseauftrag</option>
            <option value="work_driver">WorkDriver</option>
          </select>
        </label>
        <label>Referenzdatei öffnen
          <input type="file" accept=".json,application/json" disabled={busy}
            onChange={async event => {
              const input = event.currentTarget;
              const file = input.files?.[0];
              input.value = "";
              if (!file) return;
              setInvalid(false);
              if (file.size > 32_768) { setInvalid(true); return; }
              try {
                const document = await file.text();
                if (input.isConnected && !input.disabled) void run({ action: "watch", kind, document });
              } catch { setInvalid(true); }
            }} />
        </label>
        {invalid && <p role="alert">Diese Datei kann nicht als Referenz gelesen werden.</p>}
        {session.watching && <button disabled={busy} onClick={() => void run({ action: "activity" })}>Auftragsstatus aktualisieren</button>}
        {state.activity && <Progress job={state.activity} />}
      </> : <p>Für dieses Gerät ist kein Auftragsstatus freigegeben.</p>}
      <p>Referenzen enthalten private Kennungen. Bewahre sie nur an einem geschützten Ort auf.</p>
    </section>
  );
}
