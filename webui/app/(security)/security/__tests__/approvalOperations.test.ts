import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as webClient from "@/lib/webClient";

import { APPROVAL_OPERATIONS, submitApprovalDecision } from "../_lib/approvalOperations";

describe("Genehmigungs-Operation ohne deklarierte Route", () => {
  const fetchSpy = vi.fn();

  beforeEach(() => {
    fetchSpy.mockClear();
    vi.stubGlobal("fetch", fetchSpy);
    vi.spyOn(webClient, "findRoute").mockReturnValue(undefined);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("submitApprovalDecision meldet route-missing und ruft kein fetch auf", async () => {
    const result = await submitApprovalDecision("session-1", "approval-1", "approved", null);
    expect(result).toEqual({
      status: "route-missing",
      operation: APPROVAL_OPERATIONS.resolve,
    });
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("meldet route-missing unabhängig von der Entscheidung (rejected)", async () => {
    const result = await submitApprovalDecision(
      "session-1",
      "approval-1",
      "rejected",
      "Kommentar",
    );
    expect(result.status).toBe("route-missing");
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("meldet route-missing unabhängig von der Entscheidung (approved_once)", async () => {
    const result = await submitApprovalDecision("session-1", "approval-1", "approved_once", null);
    expect(result.status).toBe("route-missing");
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});

it("sendet eine Bestätigung über die deklarierte Route mit der exakten Anfrage", async () => {
  const route = webClient.findRoute(APPROVAL_OPERATIONS.resolve);
  expect(route?.method).toBe("POST");
  const resolution = { session: "session-1", request: "approval-1", decision: "approved_once" };
  const fetch = vi.fn().mockResolvedValue(Response.json({ text: JSON.stringify(resolution) }));
  vi.stubGlobal("fetch", fetch);
  try {
    const result = await submitApprovalDecision("session-1", "approval-1", "approved_once", null);
    expect(result).toEqual({ status: "ok", resolution });
    expect(fetch).toHaveBeenCalledExactlyOnceWith(route?.path, expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ ...resolution, comment: null }),
    }));
  } finally {
    vi.unstubAllGlobals();
  }
});
