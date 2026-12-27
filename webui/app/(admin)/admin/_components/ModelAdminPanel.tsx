// Modellverwaltung je Anbieter, nur lesend (Paket 13 des Plans
// `docs/planning/model-management/README.md`).
//
// Die Daten haben die Form von `harw_ops::model_admin::ModelsView::to_json`.
// Ändern lässt sich hier nichts; das geschieht im Terminal.
//
// Unbekannt bleibt „unbekannt“, nie „nein“ oder 0. Eine nicht lesbare Antwort
// ist ein Fehler, nie eine leere Liste.
"use client";

import { useEffect, useState } from "react";
import type { JSX } from "react";

import { callOperation, findRoute, type OperationResult } from "@/lib/webClient";

/** Operationsname der lesenden Route. */
export const MODELS_VIEW_OPERATION = "models.view";

export interface UsageData {
  readonly name: string;
  readonly place: string;
}

export interface ModelData {
  readonly provider: string;
  readonly id: string;
  readonly name: string | null;
  readonly aliases: readonly string[];
  readonly context_window: number | null;
  readonly image_input: boolean | null;
  readonly reasoning: boolean | null;
  readonly tool_calling: boolean | null;
  readonly stored_uses: readonly UsageData[];
  readonly implied_uses: readonly UsageData[];
  readonly lifecycle: string;
  readonly favorite: boolean;
  readonly new: boolean;
  readonly hidden_by_rule: boolean;
  readonly visible_because_used: boolean;
}

export interface ProviderData {
  readonly name: string;
  readonly enabled: boolean;
  readonly logged_in: boolean;
  readonly total: number;
  readonly visible: number;
  readonly hidden: number;
  readonly new: number;
  readonly models: readonly ModelData[];
}

export interface ModelsData {
  readonly providers: readonly ProviderData[];
  readonly unreadable: readonly string[];
}

type Check = (value: unknown) => boolean;

const isString: Check = (value) => typeof value === "string";
const isBoolean: Check = (value) => typeof value === "boolean";
const isCount: Check = (value) => typeof value === "number" && Number.isInteger(value) && value >= 0;
const orNull =
  (check: Check): Check =>
  (value) =>
    value === null || check(value);
const listOf =
  (check: Check): Check =>
  (value) =>
    Array.isArray(value) && value.every(check);
const shape =
  (fields: Readonly<Record<string, Check>>): Check =>
  (value) =>
    typeof value === "object" &&
    value !== null &&
    Object.entries(fields).every(([key, check]) => check((value as Record<string, unknown>)[key]));

const isUsage = shape({ name: isString, place: isString });
const isModel = shape({
  provider: isString,
  id: isString,
  name: orNull(isString),
  aliases: listOf(isString),
  context_window: orNull(isCount),
  image_input: orNull(isBoolean),
  reasoning: orNull(isBoolean),
  tool_calling: orNull(isBoolean),
  stored_uses: listOf(isUsage),
  implied_uses: listOf(isUsage),
  lifecycle: isString,
  favorite: isBoolean,
  new: isBoolean,
  hidden_by_rule: isBoolean,
  visible_because_used: isBoolean,
});
const isModelsData = shape({
  providers: listOf(
    shape({
      name: isString,
      enabled: isBoolean,
      logged_in: isBoolean,
      total: isCount,
      visible: isCount,
      hidden: isCount,
      new: isCount,
      models: listOf(isModel),
    }),
  ),
  unreadable: listOf(isString),
});

/** Liest die Textantwort; `null`, wenn sie nicht die erwartete Form hat. */
export function parseModelsView(text: string): ModelsData | null {
  try {
    const value: unknown = JSON.parse(text);
    return isModelsData(value) ? (value as ModelsData) : null;
  } catch {
    return null;
  }
}

const de = {
  title: "Modelle je Anbieter",
  terminal: "Diese Seite zeigt nur an. Änderungen werden im Terminal vorgenommen (/models manage).",
  search: "Modelle suchen",
  showHidden: "Ausgeblendete Modelle zeigen",
  loading: "Lädt…",
  routeMissing: "Dieser Server bietet die Modellübersicht noch nicht an.",
  error: "Die Modelle konnten nicht geladen werden:",
  badResponse: "Die Antwort des Servers ist nicht lesbar.",
  noProviders: "Es ist kein Anbieter eingerichtet.",
  noModels: "Dieser Anbieter hat keine Modelle.",
  noMatch: "Kein angezeigtes Modell passt. Ausgeblendete Modelle zählen nur mit dem Schalter.",
  unreadable: "Die Verwendungen sind vielleicht unvollständig. Nicht lesbar:",
  signedIn: "angemeldet",
  signedOut: "nicht angemeldet",
  enabled: "eingeschaltet",
  disabled: "ausgeschaltet",
  counts: "{visible} von {total} sichtbar, {hidden} ausgeblendet, {new} neu",
  model: "Modell",
  state: "Zustand",
  context: "Kontext",
  image: "Bilder",
  tools: "Werkzeuge",
  reasoning: "Denken",
  lifecycle: "Lebenszyklus",
  uses: "Verwendet von",
  visible: "sichtbar",
  hidden: "ausgeblendet",
  becauseUsed: "sichtbar, weil benutzt",
  new: "neu",
  favorite: "Favorit",
  yes: "ja",
  no: "nein",
  unknown: "unbekannt",
  active: "aktiv",
  deprecated: "abgekündigt",
  retirement_window: "wird bald abgeschaltet",
  retired: "abgeschaltet",
  unused: "nicht benutzt",
  implied: "abgeleitet",
  incomplete: "vielleicht unvollständig",
};

type Texts = typeof de;

const en: Texts = {
  title: "Models per provider",
  terminal: "This page is read-only. Changes are made in the terminal (/models manage).",
  search: "Search models",
  showHidden: "Show hidden models",
  loading: "Loading…",
  routeMissing: "This server does not offer the model overview yet.",
  error: "The models could not be loaded:",
  badResponse: "The server response cannot be read.",
  noProviders: "No provider is set up.",
  noModels: "This provider has no models.",
  noMatch: "No listed model matches. Hidden models only count with the switch on.",
  unreadable: "Usage may be incomplete. Not readable:",
  signedIn: "signed in",
  signedOut: "not signed in",
  enabled: "enabled",
  disabled: "disabled",
  counts: "{visible} of {total} visible, {hidden} hidden, {new} new",
  model: "Model",
  state: "State",
  context: "Context",
  image: "Images",
  tools: "Tools",
  reasoning: "Reasoning",
  lifecycle: "Life cycle",
  uses: "Used by",
  visible: "visible",
  hidden: "hidden",
  becauseUsed: "visible because used",
  new: "new",
  favorite: "favorite",
  yes: "yes",
  no: "no",
  unknown: "unknown",
  active: "active",
  deprecated: "deprecated",
  retirement_window: "retiring soon",
  retired: "retired",
  unused: "not used",
  implied: "derived",
  incomplete: "may be incomplete",
};

const es: Texts = {
  title: "Modelos por proveedor",
  terminal: "Esta página es de solo lectura. Los cambios se hacen en la terminal (/models manage).",
  search: "Buscar modelos",
  showHidden: "Mostrar modelos ocultos",
  loading: "Cargando…",
  routeMissing: "Este servidor todavía no ofrece la vista de modelos.",
  error: "No se pudieron cargar los modelos:",
  badResponse: "La respuesta del servidor no se puede leer.",
  noProviders: "No hay ningún proveedor configurado.",
  noModels: "Este proveedor no tiene modelos.",
  noMatch: "Ningún modelo mostrado coincide. Los ocultos solo cuentan con el interruptor activado.",
  unreadable: "El uso puede estar incompleto. No se puede leer:",
  signedIn: "sesión iniciada",
  signedOut: "sin sesión",
  enabled: "activado",
  disabled: "desactivado",
  counts: "{visible} de {total} visibles, {hidden} ocultos, {new} nuevos",
  model: "Modelo",
  state: "Estado",
  context: "Contexto",
  image: "Imágenes",
  tools: "Herramientas",
  reasoning: "Razonamiento",
  lifecycle: "Ciclo de vida",
  uses: "Usado por",
  visible: "visible",
  hidden: "oculto",
  becauseUsed: "visible porque se usa",
  new: "nuevo",
  favorite: "favorito",
  yes: "sí",
  no: "no",
  unknown: "desconocido",
  active: "activo",
  deprecated: "obsoleto",
  retirement_window: "se retira pronto",
  retired: "retirado",
  unused: "sin uso",
  implied: "deducido",
  incomplete: "puede estar incompleto",
};

const fr: Texts = {
  title: "Modèles par fournisseur",
  terminal: "Cette page est en lecture seule. Les changements se font dans le terminal (/models manage).",
  search: "Rechercher des modèles",
  showHidden: "Afficher les modèles masqués",
  loading: "Chargement…",
  routeMissing: "Ce serveur ne propose pas encore la vue des modèles.",
  error: "Impossible de charger les modèles :",
  badResponse: "La réponse du serveur est illisible.",
  noProviders: "Aucun fournisseur n'est configuré.",
  noModels: "Ce fournisseur n'a aucun modèle.",
  noMatch: "Aucun modèle affiché ne correspond. Les modèles masqués ne comptent qu'avec l'interrupteur.",
  unreadable: "Les utilisations sont peut-être incomplètes. Illisible :",
  signedIn: "connecté",
  signedOut: "non connecté",
  enabled: "activé",
  disabled: "désactivé",
  counts: "{visible} sur {total} visibles, {hidden} masqués, {new} nouveaux",
  model: "Modèle",
  state: "État",
  context: "Contexte",
  image: "Images",
  tools: "Outils",
  reasoning: "Raisonnement",
  lifecycle: "Cycle de vie",
  uses: "Utilisé par",
  visible: "visible",
  hidden: "masqué",
  becauseUsed: "visible car utilisé",
  new: "nouveau",
  favorite: "favori",
  yes: "oui",
  no: "non",
  unknown: "inconnu",
  active: "actif",
  deprecated: "obsolète",
  retirement_window: "bientôt retiré",
  retired: "retiré",
  unused: "non utilisé",
  implied: "déduit",
  incomplete: "peut-être incomplet",
};

const TEXTS: Record<"de" | "en" | "es" | "fr", Texts> = { de, en, es, fr };

function language(): keyof typeof TEXTS {
  const lang = typeof document === "undefined" ? "" : document.documentElement.lang.slice(0, 2);
  return lang === "en" || lang === "es" || lang === "fr" ? lang : "de";
}

function capability(value: boolean | null, t: Texts): string {
  return value === null ? t.unknown : value ? t.yes : t.no;
}

function lifecycleText(value: string, t: Texts): string {
  switch (value) {
    case "active":
    case "deprecated":
    case "retirement_window":
    case "retired":
      return t[value];
    default:
      return t.unknown;
  }
}

function usesText(model: ModelData, incomplete: boolean, t: Texts): string {
  const uses = [
    ...model.stored_uses.map((use) => `${use.name} (${use.place})`),
    ...model.implied_uses.map((use) => `${use.name} (${use.place}, ${t.implied})`),
  ];
  // Fehlt eine Quelle, heißt „keine Verwendung gefunden“ nicht „unbenutzt“.
  if (uses.length === 0) {
    return incomplete ? t.unknown : t.unused;
  }
  return incomplete ? `${uses.join(", ")} (${t.incomplete})` : uses.join(", ");
}

function isHidden(model: ModelData): boolean {
  return model.hidden_by_rule && !model.visible_because_used;
}

function stateText(model: ModelData, t: Texts): string {
  const visibility = model.visible_because_used ? t.becauseUsed : isHidden(model) ? t.hidden : t.visible;
  return [visibility, model.new ? t.new : null, model.favorite ? t.favorite : null]
    .filter((word) => word !== null)
    .join(", ");
}

function matches(model: ModelData, needle: string): boolean {
  return [model.provider, model.id, `${model.provider}/${model.id}`, model.name ?? "", ...model.aliases].some(
    (text) => text.toLowerCase().includes(needle),
  );
}

interface ProviderTableProps {
  readonly provider: ProviderData;
  readonly models: readonly ModelData[];
  readonly incomplete: boolean;
  readonly lang: string;
  readonly t: Texts;
}

function ProviderTable({ provider, models, incomplete, lang, t }: ProviderTableProps): JSX.Element {
  const counts = t.counts
    .replace("{visible}", String(provider.visible))
    .replace("{total}", String(provider.total))
    .replace("{hidden}", String(provider.hidden))
    .replace("{new}", String(provider.new));
  return (
    <section aria-label={provider.name}>
      <h3>{provider.name}</h3>
      <p>
        {provider.logged_in ? t.signedIn : t.signedOut} · {provider.enabled ? t.enabled : t.disabled} · {counts}
      </p>
      {models.length === 0 ? (
        <p>{provider.total === 0 ? t.noModels : t.noMatch}</p>
      ) : (
        <table>
          <caption>{`${t.title}: ${provider.name}`}</caption>
          <thead>
            <tr>
              {[t.model, t.state, t.context, t.image, t.tools, t.reasoning, t.lifecycle, t.uses].map((label) => (
                <th key={label} scope="col">
                  {label}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {models.map((model) => (
              <tr key={model.id}>
                <th scope="row">
                  {model.id}
                  {model.name === null ? null : <div>{model.name}</div>}
                  {model.aliases.length === 0 ? null : <div>{model.aliases.join(", ")}</div>}
                </th>
                <td>{stateText(model, t)}</td>
                <td>{model.context_window ? model.context_window.toLocaleString(lang) : t.unknown}</td>
                <td>{capability(model.image_input, t)}</td>
                <td>{capability(model.tool_calling, t)}</td>
                <td>{capability(model.reasoning, t)}</td>
                <td>{lifecycleText(model.lifecycle, t)}</td>
                <td>{usesText(model, incomplete, t)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  );
}

/** Ruft die Route auf; `undefined`, solange der Server keine deklariert. */
async function fetchModelsView(): Promise<OperationResult | undefined> {
  const route = findRoute(MODELS_VIEW_OPERATION);
  return route === undefined ? undefined : callOperation(route);
}

type PanelState =
  | { readonly kind: "loading" }
  | { readonly kind: "route-missing" }
  /** `message === null`: die Antwort war nicht lesbar. */
  | { readonly kind: "error"; readonly message: string | null }
  | { readonly kind: "loaded"; readonly data: ModelsData };

export interface ModelAdminPanelProps {
  /** Ersetzt den Abruf in Tests. Muss zwischen zwei Renderläufen gleich bleiben. */
  readonly load?: () => Promise<OperationResult | undefined>;
}

/**
 * Zeigt die Modelle je Anbieter mit Suche und Schalter für ausgeblendete.
 *
 * # Returns
 * Die lesende Übersicht; Laden, fehlende Route und Fehler werden benannt.
 */
export function ModelAdminPanel({ load = fetchModelsView }: ModelAdminPanelProps): JSX.Element {
  const [state, setState] = useState<PanelState>({ kind: "loading" });
  const [query, setQuery] = useState("");
  const [showHidden, setShowHidden] = useState(false);

  useEffect(() => {
    let cancelled = false;
    load()
      .then((result) => {
        if (cancelled) {
          return;
        }
        if (result === undefined) {
          setState({ kind: "route-missing" });
        } else if (!result.ok) {
          setState({ kind: "error", message: result.error });
        } else {
          const data = parseModelsView(result.text);
          setState(data === null ? { kind: "error", message: null } : { kind: "loaded", data });
        }
      })
      .catch((error: unknown) => {
        if (!cancelled) {
          setState({ kind: "error", message: error instanceof Error ? error.message : String(error) });
        }
      });
    return () => {
      cancelled = true;
    };
  }, [load]);

  const lang = language();
  const t = TEXTS[lang];
  const needle = query.trim().toLowerCase();

  return (
    <section className="harw-model-admin" aria-label={t.title}>
      <h2>{t.title}</h2>
      <p>{t.terminal}</p>
      {state.kind === "loading" ? <p role="status">{t.loading}</p> : null}
      {state.kind === "route-missing" ? <p role="status">{t.routeMissing}</p> : null}
      {state.kind === "error" ? (
        <p role="alert">
          {t.error} {state.message ?? t.badResponse}
        </p>
      ) : null}
      {state.kind === "loaded" ? (
        <>
          <label>
            {t.search} <input type="search" value={query} onChange={(event) => setQuery(event.target.value)} />
          </label>
          <label>
            <input
              type="checkbox"
              role="switch"
              checked={showHidden}
              onChange={(event) => setShowHidden(event.target.checked)}
            />{" "}
            {t.showHidden}
          </label>
          {state.data.unreadable.length > 0 ? (
            <p role="alert">
              {t.unreadable} {state.data.unreadable.join(", ")}
            </p>
          ) : null}
          {state.data.providers.length === 0 ? <p>{t.noProviders}</p> : null}
          {state.data.providers.map((provider) => (
            <ProviderTable
              key={provider.name}
              provider={provider}
              models={provider.models.filter(
                (model) => (showHidden || !isHidden(model)) && (needle === "" || matches(model, needle)),
              )}
              incomplete={state.data.unreadable.length > 0}
              lang={lang}
              t={t}
            />
          ))}
        </>
      ) : null}
    </section>
  );
}
