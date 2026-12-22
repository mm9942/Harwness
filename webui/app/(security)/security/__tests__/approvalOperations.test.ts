import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as webClient from "@/lib/webClient";

import {
  APPROVAL_OPERATIONS,
  fetchPendingApprovals,
  submitApprovalDecision,
} from "../_lib/approvalOperations";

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

  it("fetchPendingApprovals meldet route-missing und ruft kein fetch auf", async () => {
    expect(await fetchPendingApprovals()).toEqual({
      status: "route-missing",
      operation: APPROVAL_OPERATIONS.pending,
    });
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});

const ACTOR = { kind: "operator", id: "owner" } as const;
const CONFIRMED = {
  id: "approval-1",
  session: "session-1",
  decision: "approved_once",
  resolved_at: "2026-09-01T00:01:00Z",
  actor: ACTOR,
};
const ITEM = {
  request: "approval-1",
  session: "session-1",
  call_id: "call-1",
  actor: ACTOR,
  issued_at: "2026-09-01T00:00:00Z",
};

/** Antwort von `harw-web`: das JSON der Operation steht als Text im Rumpf. */
function answer(value: unknown): Response {
  return Response.json({ text: typeof value === "string" ? value : JSON.stringify(value) });
}

function stubFetch(reply: () => Promise<Response>) {
  const spy = vi.fn(reply);
  vi.stubGlobal("fetch", spy);
  return spy;
}

describe("submitApprovalDecision über die deklarierte Route", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const submit = () =>
    submitApprovalDecision("session-1", "approval-1", "approved_once", null);

  it("sendet eine Bestätigung über die deklarierte Route mit der exakten Anfrage", async () => {
    const route = webClient.findRoute(APPROVAL_OPERATIONS.resolve);
    expect(route?.method).toBe("POST");
    const fetch = stubFetch(async () => answer(CONFIRMED));
    expect(await submit()).toEqual({
      status: "ok",
      resolution: {
        request: "approval-1",
        session: "session-1",
        decision: "approved_once",
        resolvedAt: "2026-09-01T00:01:00Z",
        actor: ACTOR,
      },
    });
    expect(fetch).toHaveBeenCalledExactlyOnceWith(route?.path, expect.objectContaining({
      method: "POST",
      body: JSON.stringify({
        session: "session-1",
        request: "approval-1",
        decision: "approved_once",
        comment: null,
      }),
    }));
  });

  it.each([
    [400, "closed"],
    [403, "error"],
    [503, "error"],
  ])("gibt bei HTTP %i die Servermeldung als %s weiter", async (status, expected) => {
    const fetch = stubFetch(async () => Response.json({ error: "Grund" }, { status }));
    expect(await submit()).toEqual({
      status: expected,
      operation: APPROVAL_OPERATIONS.resolve,
      message: "Grund",
    });
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it.each<[string, () => Promise<Response>]>([
    ["HTTP 500", async () => Response.json({ error: "kaputt" }, { status: 500 })],
    ["einem Netzfehler", () => Promise.reject(new TypeError("offline"))],
    ["einem Rumpf ohne JSON", async () => new Response("<html>")],
    ["einem Rumpf ohne Text", async () => Response.json({})],
    ["Prosa statt JSON", async () => answer("Anfrage aufgelöst")],
    ["einer anderen Anfrage", async () => answer({ ...CONFIRMED, id: "approval-2" })],
    ["einer anderen Sitzung", async () => answer({ ...CONFIRMED, session: "session-2" })],
    ["einer anderen Entscheidung", async () => answer({ ...CONFIRMED, decision: "rejected" })],
  ])("meldet nach %s ein ungewisses Ergebnis und sendet nicht erneut", async (_, reply) => {
    const fetch = stubFetch(reply);
    expect(await submit()).toEqual({
      status: "uncertain",
      operation: APPROVAL_OPERATIONS.resolve,
    });
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});

describe("fetchPendingApprovals", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("liest den ganzen Fragetext und unterscheidet fehlenden von unlesbarem Text", async () => {
    const question = `Zeile 1 ${"lang ".repeat(200)}\n  Zeile 2 <b> `;
    const peer = { kind: "channel_peer", channel: "telegram", peer: "42" };
    const fetch = stubFetch(async () =>
      answer({
        pending: [
          { ...ITEM, summary: question, tenant: "t" },
          { ...ITEM, request: "approval-2", actor: peer },
          { ...ITEM, request: "approval-3", summary: null },
        ],
        limit: 200,
      }),
    );
    const record = {
      request: "approval-1",
      session: "session-1",
      callId: "call-1",
      actor: ACTOR,
      issuedAt: "2026-09-01T00:00:00Z",
    };
    const unknown = { actionKind: null, irreversible: null };
    expect(await fetchPendingApprovals()).toEqual({
      status: "ok",
      limit: 200,
      items: [
        { record, ...unknown, rationale: question },
        {
          record: { ...record, request: "approval-2", actor: peer },
          ...unknown,
          rationale: null,
        },
        {
          record: { ...record, request: "approval-3" },
          ...unknown,
          rationale: null,
          rationaleUnreadable: true,
        },
      ],
    });
    expect(fetch).toHaveBeenCalledExactlyOnceWith(
      webClient.findRoute(APPROVAL_OPERATIONS.pending)?.path,
      { method: "GET" },
    );
  });

  it("liest die Angaben des Sitzungs-Hosts", async () => {
    const hosted = {
      ...ITEM,
      summary: "Welche Datei?",
      hosted: true,
      decisions: ["rejected"],
      expires_at: "2026-09-01T00:05:00Z",
      question: true,
    };
    stubFetch(async () =>
      answer({
        pending: [hosted, { ...hosted, question: false }],
        limit: 200,
        host: { state: "running", complete: false, unsearched_chats: 3 },
      }),
    );
    const result = await fetchPendingApprovals();
    expect(result).toMatchObject({
      status: "ok",
      items: [
        {
          rationale: "Welche Datei?",
          hosted: true,
          decisions: ["rejected"],
          expiresAt: "2026-09-01T00:05:00Z",
          isQuestion: true,
        },
        { hosted: true },
      ],
      host: { state: "running", complete: false, unsearchedChats: 3 },
    });
    expect(result.status === "ok" && result.items[1]?.isQuestion).toBeUndefined();
  });

  it("liest einen Host ohne Zahlen als unbekannt, nicht als vollständig", async () => {
    stubFetch(async () =>
      answer({ pending: [], limit: 200, host: { state: "not_permitted" } }),
    );
    expect(await fetchPendingApprovals()).toEqual({
      status: "ok",
      items: [],
      limit: 200,
      host: { state: "not_permitted", complete: null, unsearchedChats: null },
    });
  });

  it("liefert eine leere Liste nur bei einer lesbaren leeren Antwort", async () => {
    stubFetch(async () => answer({ pending: [], limit: 200 }));
    expect(await fetchPendingApprovals()).toEqual({ status: "ok", items: [], limit: 200 });
  });

  it.each<[string, unknown]>([
    ["Prosa", "Keine offenen Genehmigungsanfragen."],
    ["null", null],
    ["fehlende Liste", { limit: 200 }],
    ["fehlende Grenze", { pending: [] }],
    ["Grenze null", { pending: [], limit: 0 }],
    ["fehlende Kennung", { pending: [{ ...ITEM, request: undefined }], limit: 200 }],
    ["fremder Genehmigertyp", { pending: [{ ...ITEM, actor: { kind: "x" } }], limit: 200 }],
    ["Fragetext als Zahl", { pending: [{ ...ITEM, summary: 7 }], limit: 200 }],
    ["unbekannte Entscheidung", { pending: [{ ...ITEM, decisions: ["later"] }], limit: 200 }],
    ["Frist null", { pending: [{ ...ITEM, expires_at: null }], limit: 200 }],
    ["Herkunft als Text", { pending: [{ ...ITEM, hosted: "ja" }], limit: 200 }],
    ["unbekannter Hostzustand", { pending: [], limit: 200, host: { state: "x" } }],
    ["Host null", { pending: [], limit: 200, host: null }],
    [
      "negative Chatzahl",
      { pending: [], limit: 200, host: { state: "running", unsearched_chats: -1 } },
    ],
  ])("meldet einen Fehler statt einer leeren Liste: %s", async (_, value) => {
    stubFetch(async () => answer(value));
    expect(await fetchPendingApprovals()).toEqual({
      status: "error",
      operation: APPROVAL_OPERATIONS.pending,
      message: "Antwort ließ sich nicht lesen",
    });
  });

  it("gibt die Servermeldung weiter und fängt einen Netzfehler ab", async () => {
    stubFetch(async () => Response.json({ error: "kein Speicher" }, { status: 503 }));
    expect(await fetchPendingApprovals()).toMatchObject({
      status: "error",
      message: "kein Speicher",
    });
    stubFetch(() => Promise.reject(new TypeError("offline")));
    expect(await fetchPendingApprovals()).toMatchObject({ status: "error" });
  });
});
