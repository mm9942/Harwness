// Redacted, explicitly granted context data. Rebuild only the closed fields
// the panel displays. Never retain a server-supplied label, prompt or path.
type Row = Record<string, unknown>;
function row(value: unknown): Row {
  if (!value || typeof value !== "object" || Array.isArray(value)) throw Error();
  return value as Row;
}

function counter(value: unknown, small = false): bigint {
  if (typeof value !== "string" || !/^(?:0|[1-9]\d{0,19})$/.test(value)) throw Error();
  const number = BigInt(value);
  if (number > (small ? 0xffff_ffffn : 0xffff_ffff_ffff_ffffn)) throw Error();
  return number;
}

const optional = (value: unknown) => value == null ? null : counter(value);
function flag(value: unknown) {
  if (typeof value !== "boolean") throw Error();
  return value;
}

function alias(value: unknown) {
  if (typeof value !== "string" || !/^[0-9a-f]{16}$/.test(value)) throw Error();
  return value;
}

function aliases(value: unknown) {
  if (!Array.isArray(value) || value.length > 32) throw Error();
  return value.map(alias);
}

function label(value: unknown, allowed: Record<string, string>) {
  if (typeof value !== "string" || !Object.hasOwn(allowed, value)) throw Error();
  return allowed[value]!;
}

function inspector(value: unknown) {
  const item = row(value);
  const ceiling = item.ceiling == null ? null : row(item.ceiling);
  const omitted = row(item.omissions);
  const estimate = row(item.estimated);
  return {
    round: counter(item.round, true),
    mode: label(item.mode, { chat: "Gespräch", plan: "Plan", explore: "Erkundung", work: "Arbeit", shell: "Shell" }),
    role: label(item.role, { user: "Nutzer", assistant: "Assistenz", system: "System", tool: "Werkzeug", agent: "Agent" }),
    model: item.modelId == null ? null : alias(item.modelId),
    revision: item.revision == null ? null : alias(item.revision),
    tools: aliases(item.toolIds),
    skills: aliases(item.skillIds),
    skillCount: counter(item.skillCount, true),
    compacted: flag(item.preflightCompaction),
    ceiling: ceiling && {
      spent: counter(ceiling.spent, true), limit: counter(ceiling.limit, true), granted: counter(ceiling.granted, true),
    },
    estimated: [estimate.system, estimate.instructions, estimate.data, estimate.history, estimate.media, estimate.toolSchemas]
      .map(value => counter(value)),
    omissions: [
      ["Budget", counter(omitted.overBudget, true)], ["Obergrenze", counter(omitted.belowCeiling, true)],
      ["Programm", counter(omitted.excludedByProgram, true)], ["Ersetzt", counter(omitted.superseded, true)],
      ["Andere", counter(omitted.other, true)],
    ] as const,
  };
}

function request(value: unknown, observation: Row) {
  const item = row(value);
  const size = row(item.size);
  const usage = item.observedUsage == null ? null : row(item.observedUsage);
  const estimated = counter(item.estimatedPromptTokens);
  const measured = optional(observation.measured);
  const residual = measured === null ? null : measured - estimated;
  if ((measured === null) !== (usage === null)
    || (residual === null ? observation.residual !== null : observation.residual !== residual.toString())) throw Error();
  return {
    estimated, measured, residual,
    offered: counter(item.offeredTools, true),
    included: counter(item.includedFragments, true),
    omitted: counter(item.omittedFragments, true),
    dropped: counter(item.historyItemsDropped, true),
    bytes: [size.systemBytes, size.instructionBytes, size.dataBytes, size.historyBytes, size.mediaBytes, size.toolSchemaBytes]
      .map(value => counter(value)),
    legacy: counter(size.legacyContextBytes),
    usage: usage && {
      output: counter(usage.outputTokens), reasoning: optional(usage.reasoningTokens),
      cacheRead: optional(usage.cachedTokens), cacheWrite: optional(usage.cacheWriteTokens),
    },
    inspector: item.inspector == null ? null : inspector(item.inspector),
  };
}

export function readSessionContext(value: unknown) {
  const payload = row(value);
  const session = payload.session;
  const valid = payload.valid_ms;
  if (typeof session !== "string" || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(session)
    || typeof valid !== "number" || !Number.isInteger(valid) || valid <= 0 || valid > 30_000) throw Error();
  const data = row(payload.observation);
  const round = data.round === null ? null : row(data.round);
  const compact = data.compaction === null ? null : row(data.compaction);
  const diagnosed = round?.diagnostics == null ? null : request(round.diagnostics, data);
  // Hosts send zero when a provider reported no usage or no window is known.
  const used = round && counter(round.used_tokens);
  const capacity = round && counter(round.window_tokens);
  return {
    session, valid,
    round: round && {
      used: used !== null && (diagnosed ? diagnosed.usage !== null : used > 0n) ? used : null,
      window: capacity !== null && capacity > 0n ? capacity : null,
      dropped: counter(round.history_items_dropped, true), next: optional(round.estimated_next_tokens),
      threshold: optional(round.threshold_tokens), reserve: optional(round.reserve_tokens),
      request: diagnosed,
    },
    compact: compact && {
      before: counter(compact.items_before, true), after: counter(compact.items_after, true),
      prior: optional(compact.tokens_before), current: optional(compact.tokens_after),
      summarized: flag(compact.summarized), elided: counter(compact.elided_results, true),
    },
  };
}

export type SessionContext = ReturnType<typeof readSessionContext>;
