import { describe, expect, it } from "vitest";
import { readSessionContext } from "../sessionContext";

const inspector = {
  round: "2", mode: "plan", role: "assistant", modelId: "0123456789abcdef", revision: null,
  skillIds: [], skillCount: "0", toolIds: ["a".repeat(16)], preflightCompaction: true,
  ceiling: { limit: "100", spent: "0", granted: "0" },
  estimated: { system: "50", instructions: "30", data: "2", history: "10", media: "0", toolSchemas: "8" },
  omissions: { overBudget: "1", belowCeiling: "0", excludedByProgram: "2", superseded: "0", other: "0" },
};
const diagnostics = {
  inspector, observedUsage: { outputTokens: "3", reasoningTokens: "0" }, estimatedPromptTokens: "100",
  offeredTools: "1", includedFragments: "2", omittedFragments: "3", historyItemsDropped: "1",
  size: {
    systemBytes: "1", instructionBytes: "1", dataBytes: "2", historyBytes: "10", mediaBytes: "0",
    toolSchemaBytes: "8", legacyContextBytes: "18446744073709551615",
  },
};
const round = { diagnostics, used_tokens: "93", window_tokens: "1000", history_items_dropped: "1" };
const mock = (changes: object) => ({
  session: "creator", valid_ms: 20_000,
  observation: { round, compaction: null, measured: "93", residual: "-7", ...changes },
});

describe("authorized session context", () => {
  it("preserves exact counters, signed residuals and unknown measurements", () => {
    const row = readSessionContext(mock({})).round?.request;
    expect(row?.residual).toBe(-7n);
    expect(row?.legacy).toBe(18_446_744_073_709_551_615n);
    expect(row?.inspector?.ceiling?.granted).toBe(0n);
    expect(row?.usage?.reasoning).toBe(0n);
    expect(row?.usage?.cacheRead).toBeNull();
    const legacy = { ...diagnostics, inspector: undefined, observedUsage: null };
    expect(readSessionContext(mock({ round: { ...round, diagnostics: legacy }, measured: null, residual: null }))
      .round?.request?.measured).toBeNull();
    expect(() => readSessionContext(mock({ residual: "7" }))).toThrow();
    expect(() => readSessionContext({ ...mock({}), valid_ms: 30_001 })).toThrow();
  });

  it("rejects uncontrolled labels, alias overflow and invalid limits, drops unrelated text", () => {
    for (const invalid of [
      { role: "__proto__" }, { mode: "controller" }, { modelId: "private-name" }, { round: "01" },
      { skillIds: ["raw-name"] }, { toolIds: Array(33).fill("a".repeat(16)) },
    ]) {
      const current = { ...diagnostics, inspector: { ...inspector, ...invalid } };
      expect(() => readSessionContext(mock({ round: { ...round, diagnostics: current } }))).toThrow();
    }
    const clean = readSessionContext(mock({ round: { ...round, prompt: "must not survive" } }));
    expect(clean.round).not.toHaveProperty("prompt");
  });

  it("keeps unmeasured usage and an unknown window distinct from zero", () => {
    const read = (changes: object, observation: object = {}) =>
      readSessionContext(mock({ round: { ...round, ...changes }, ...observation })).round;
    const unmeasured = { measured: null, residual: null };
    const silent = { ...diagnostics, observedUsage: null };
    expect(read({ diagnostics: silent, used_tokens: "0" }, unmeasured)?.used).toBeNull();
    expect(read({ used_tokens: "0" }, { measured: "0", residual: "-100" })?.used).toBe(0n);
    expect(read({ diagnostics: null, used_tokens: "0" }, unmeasured)?.used).toBeNull();
    expect(read({ diagnostics: null, used_tokens: "7" }, unmeasured)?.used).toBe(7n);
    expect(read({ window_tokens: "0" })?.window).toBeNull();
    expect(() => read({ used_tokens: "01" })).toThrow();
  });
});
