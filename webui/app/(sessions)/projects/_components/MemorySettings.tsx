// Einstellungen eines bestehenden Projekts: Schalter nur bei eigenem
// Gedächtnis, die Auswahl freigegebener Projekte auch bei normalem.
//
// Gesendet werden nur Werte, die vom gelesenen Stand abweichen, und auch die
// nur als Vorschau.
import { useState, type JSX } from "react";

import type {
  MemoryChange,
  MemorySettings as Settings,
  MemorySource,
  PreviewRequest,
  Project,
  SourcePin,
  SwitchName,
} from "@/lib/projects";

import {
  NO_LONGER_AVAILABLE,
  RELEASE_ENDS,
  SWITCH_TEXTS,
  UPDATE_SERVICES,
} from "./texts";

export interface MemorySettingsProps {
  readonly project: Project;
  readonly sources: readonly MemorySource[] | null;
  readonly disabled: boolean;
  readonly onPreview: (request: PreviewRequest) => void;
}

function samePin(one: SourcePin, other: SourcePin): boolean {
  return one.id === other.id && one.epoch === other.epoch;
}

function changeOf(
  project: Project,
  wanted: Settings | null,
  pins: readonly SourcePin[],
): MemoryChange {
  const change: MemoryChange = {};
  const current = project.settings;
  if (wanted !== null && current !== null) {
    for (const name of Object.keys(current) as SwitchName[]) {
      if (wanted[name] !== current[name]) {
        change[name] = wanted[name];
      }
    }
  }
  const sameSelection =
    pins.length === project.selected.length &&
    pins.every((pin) => project.selected.some((selected) => samePin(pin, selected)));
  return sameSelection
    ? change
    : { ...change, sources: pins.map(({ id, epoch }) => ({ id, epoch })) };
}

export function MemorySettings({
  project,
  sources,
  disabled,
  onPreview,
}: MemorySettingsProps): JSX.Element {
  const current = project.state === "isolated" ? project.settings : null;
  const [wanted, setWanted] = useState<Settings | null>(current);
  const [pins, setPins] = useState<readonly SourcePin[]>(project.selected);

  const change = changeOf(project, wanted, pins);
  const available = sources ?? [];
  // Ohne lesbare Liste ist nicht bekannt, ob eine Auswahl noch gilt.
  const missing = project.selected.filter(
    (selected) => !available.some((source) => samePin(source, selected)),
  );

  const toggle = (name: SwitchName, on: boolean) => {
    if (wanted === null) {
      return;
    }
    setWanted({
      ...wanted,
      [name]: on,
      // Die älteren Einträge gehören zum allgemeinen Gedächtnis.
      ...(name === "read_general" && !on ? { include_unknown_origin: false } : {}),
    });
  };
  const select = (pin: SourcePin, on: boolean) => {
    // Eine neue Freigabe ersetzt die alte desselben Projekts.
    const others = pins.filter((other) => (on ? other.id !== pin.id : !samePin(other, pin)));
    setPins(on ? [...others, pin] : others);
  };
  const box = (name: SwitchName) =>
    wanted !== null ? (
      <p key={name}>
        <label>
          <input
            type="checkbox"
            name={name}
            checked={wanted[name]}
            onChange={(event) => toggle(name, event.target.checked)}
          />{" "}
          {SWITCH_TEXTS[name]}
        </label>
      </p>
    ) : null;

  return (
    <form
      aria-label="Einstellungen"
      onSubmit={(event) => {
        event.preventDefault();
        onPreview({
          action: "preview_update",
          project: project.key,
          revision: project.revision,
          change,
        });
      }}
    >
      <fieldset disabled={disabled}>
        <legend>Einstellungen</legend>
        {box("read_general")}
        {wanted?.read_general ? (
          <>
            {box("include_unknown_origin")}
            <p data-testid="project-older-entries">
              {project.unknownOriginEntries === null
                ? "Anzahl nicht bekannt"
                : `Anzahl: ${project.unknownOriginEntries}`}
            </p>
          </>
        ) : null}
        {box("read_projects")}
        {box("released")}
        {change.released === true ? <p>{UPDATE_SERVICES}</p> : null}
        {change.released === false ? <p>{RELEASE_ENDS}</p> : null}

        <fieldset>
          <legend>Freigegebene Projekte mitlesen</legend>
          {wanted !== null && !wanted.read_projects ? (
            <p>Ohne Wirkung, solange „Darf Wissen anderer Projekte lesen“ aus ist.</p>
          ) : null}
          {sources === null ? (
            <p>Die Liste der freigegebenen Projekte ist gerade nicht lesbar.</p>
          ) : null}
          {sources !== null && sources.length === 0 ? (
            <p>Es ist kein anderes Projekt freigegeben.</p>
          ) : null}
          {available.map((source) => (
            <p key={source.id}>
              <label>
                <input
                  type="checkbox"
                  name="source"
                  checked={pins.some((pin) => samePin(pin, source))}
                  onChange={(event) => select(source, event.target.checked)}
                />{" "}
                <bdi>{source.label}</bdi>
              </label>
            </p>
          ))}
          {missing.map((selected) => (
            <p key={`${selected.id}:${selected.epoch}`}>
              <label>
                <input
                  type="checkbox"
                  name="source"
                  checked={pins.some((pin) => samePin(pin, selected))}
                  onChange={(event) => select(selected, event.target.checked)}
                />{" "}
                {sources === null ? "Name nicht bekannt" : NO_LONGER_AVAILABLE}
              </label>
            </p>
          ))}
        </fieldset>
        <button type="submit" disabled={Object.keys(change).length === 0}>
          Änderung prüfen
        </button>
      </fieldset>
    </form>
  );
}
