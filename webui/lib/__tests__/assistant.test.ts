import { afterEach, describe, expect, it, vi } from "vitest";

import { appendPart, directory, readLifecycle, readPage, readReply } from "../assistant";
import { callAssistant, findRoute } from "../webClient";

const token = "a".repeat(64);
const view = {
  instance: "one", name: "Test", description: null, revision: "4", availability: "available",
  capabilities: ["discover", "read_conversation"], unread: 2,
};
const session = {
  state: "ok", view, selection: token, host: "trusted",
  csrf: token, expires_in: 899, pending: false, exportable: false, watching: false,
};
const message = { id: "m", role: "assistant", text: "eins", truncated: true, more: token };
const first = { messages: [message], head: token, older: token };

afterEach(() => vi.unstubAllGlobals());

describe("authenticated personal browser client", () => {
  it("only sends the one-time proof as a header on the registered same-origin route", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: session })));
    vi.stubGlobal("fetch", fetch);
    const code = "c".repeat(64);
    const signal = new AbortController().signal;
    expect(await callAssistant({ action: "login" }, "bootstrap", null, signal, code)).toEqual(session);
    expect(fetch).toHaveBeenCalledWith(findRoute("assistant.client")?.path, expect.objectContaining({
      method: "POST", cache: "no-store", credentials: "same-origin", mode: "same-origin",
      redirect: "error", signal,
      body: JSON.stringify({ selection: null, command: { action: "login" } }),
      headers: expect.objectContaining({ "x-harw-assistant-code": code, "x-harw-assistant-csrf": "bootstrap" }),
    }));
  });

  it("treats a forbidden or unsupported browser endpoint as a withdrawal, never another room", async () => {
    const fetch = vi.fn().mockResolvedValueOnce(new Response(null, { status: 403 }))
      .mockResolvedValueOnce(new Response(null, { status: 501 }));
    vi.stubGlobal("fetch", fetch);
    const signal = new AbortController().signal;
    expect(await callAssistant({ action: "history" }, token, token, signal)).toEqual({ state: "withdrawn" });
    expect(await callAssistant({ action: "history" }, token, token, signal)).toEqual({ state: "unsupported" });
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("returns a summary as its three navigation fields, never as a session", () => {
    for (const unread of [null, 0, 3]) {
      const summary = { name: "Ada", unread, valid_ms: 900_000 };
      expect(readReply({ state: "summary", ...summary, csrf: token, selection: token }))
        .toEqual({ state: "unsupported", summary });
    }
    const unselected = { name: null, unread: null, valid_ms: 0 };
    expect(readReply({ state: "summary", ...unselected })).toEqual({ state: "unsupported", summary: unselected });
  });

  it("drops an invalid or misplaced summary", () => {
    const summary = { name: "Ada", unread: 1, valid_ms: 1_000 };
    for (const wrong of [
      { name: "" }, { name: undefined }, { name: null }, { unread: -1 }, { unread: 1.5 }, { unread: undefined },
      { valid_ms: -1 }, { valid_ms: 900_001 }, { valid_ms: undefined },
    ]) {
      expect(readReply({ state: "summary", ...summary, ...wrong })).toEqual({ state: "unsupported" });
    }
    expect(readReply({ state: "busy", summary })).toEqual({ state: "unsupported" });
  });

  it("reports the unknown summary command of an older gateway as a plain failure", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(null, { status: 400 })));
    expect(await callAssistant({ action: "summary" }, "bootstrap", null, new AbortController().signal))
      .toEqual({ state: "offline" });
  });

  it("requires a coherent selection and distinguishes two identically named entries", () => {
    expect(readReply({ ...session, selection: null }).state).toBe("unsupported");
    expect(readReply({ ...session, view: null }).state).toBe("unsupported");
    const reduced = { ...view, capabilities: ["discover"], unread: null };
    expect(() => directory({ items: [{ view, choice: token }] })).toThrow();
    const one = { view: reduced, choice: token };
    const two = { view: { ...reduced, instance: "two" }, choice: "b".repeat(64) };
    expect(directory({ items: [one, two] })).toHaveLength(2);
    expect(() => directory({ items: [one, one] })).toThrow();
  });

  it("accepts 64 entries but rejects repeated choices and excess or duplicate instances", () => {
    const items = Array.from({ length: 64 }, (_, n) => ({
      choice: n.toString(16).padStart(64, "0"),
      view: { ...view, instance: "uia-" + n, unread: null, capabilities: ["discover"] },
    }));
    expect(directory({ items }).at(-1)?.view.instance).toBe("uia-63");
    expect(() => directory({ items: [...items, {
      choice: token, view: { ...items[0]!.view, instance: "uia-extra" },
    }] })).toThrow();
    expect(() => directory({ items: [items[0], { ...items[1], choice: items[0]!.choice }] })).toThrow();
    expect(() => directory({ items: [items[0], { ...items[0], choice: items[1]!.choice }] })).toThrow();
  });

  it("keeps precise capture times across text fragments and orders by transcript after clock rollback", () => {
    const stamp = "2030-01-02T03:04:05.123456789Z";
    const page = readPage({ ...first, messages: [{ ...message, recorded_at: stamp }] });
    const text = appendPart({ id: "m", text: " zwei", more: null, truncated: false, recorded_at: null }, page, token);
    expect(text.messages[0]?.recorded_at).toBe(stamp);
    const earlier = { ...message, id: "older", recorded_at: "2030-01-02T04:05:06Z" };
    expect(readPage({ ...first, messages: [earlier] }, text).messages.map(m => m.id)).toEqual(["older", "m"]);
    expect(() => readPage({ ...first, messages: [message, earlier] })).toThrow();
    expect(() => readPage({ ...first, messages: [{ ...message, recorded_at: "29" }] })).toThrow();
    expect(readPage(first).messages[0]?.recorded_at).toBeUndefined();
  });

  it("binds permissions to a complete expiry and refuses leaking them in discovery", () => {
    const approved = { ...view, grant_ms: 1000, grant_expires_at: "2030-01-01T10:00:00Z" };
    const grant = { ...session, view: approved, permissions_supported: true };
    expect(readReply(grant)).toEqual(grant);
    expect(readReply({ ...grant, view }).state).toBe("unsupported");
    expect(readReply({ ...grant, view: { ...approved, grant_ms: -1 } }).state).toBe("unsupported");
    expect(readReply({ ...grant, view: { ...approved, grant_expires_at: "?" } }).state).toBe("unsupported");
    expect(() => directory({ items: [{ choice: token, view: {
      ...approved, unread: null, capabilities: ["discover"],
    } }] })).toThrow();
  });

  it("keeps a grant until revoked and a timed grant beyond one day", () => {
    const approved = { ...view, grant_ms: 251_000_000_000_000,
      grant_expires_at: "9999-12-30T22:00:00.999999999Z", grant_until_revoked: true };
    const grant = { ...session, view: approved, permissions_supported: true };
    expect(readReply(grant)).toEqual(grant);
    const timed = { ...grant, view: { ...view, grant_ms: 172_800_000, grant_expires_at: "2030-01-03T10:00:00Z" } };
    expect(readReply(timed)).toEqual(timed);
    expect(readReply({ ...grant, view: { ...approved, grant_until_revoked: false } }).state).toBe("unsupported");
    expect(readReply({ ...grant, view: { ...approved, grant_ms: 2 ** 53 } }).state).toBe("unsupported");
    expect(readReply({ ...session, view: { ...view, grant_until_revoked: true } }).state).toBe("unsupported");
  });

  it("reads the work state separately and never guesses an unreported one", () => {
    const state = { paused: true, review: token };
    const work = { paused: false, review: "b".repeat(64) };
    expect(readLifecycle({ ...state, work })).toEqual({ ...state, work });
    expect(readLifecycle({ ...state, work: null })).toEqual({ ...state, work: null });
    expect(readLifecycle(state)).toEqual({ ...state, work: null });
    for (const wrong of [
      { paused: "yes" }, { review: "x" }, { work: true }, { work: { paused: false } },
      { work: { ...work, paused: null } }, { work: { ...work, review: token } },
    ]) {
      expect(() => readLifecycle({ ...state, work, ...wrong })).toThrow();
    }
  });

  it("appends only a correlated continuation and never guesses through a gap", () => {
    const page = readPage(first);
    const part = { id: "m", text: " zwei", more: null, truncated: false };
    const complete = appendPart(part, page, token);
    expect(complete.messages[0]?.text).toBe("eins zwei");
    expect(() => appendPart(part, complete, token)).toThrow();
    expect(() => appendPart({ ...part, id: "other" }, page, token)).toThrow();
    expect(() => readPage(first, complete)).toThrow();
    expect(() => readPage({ ...first, head: "b".repeat(64) }, complete)).toThrow();
    const earlier = { ...first, messages: [{ ...message, id: "earlier" }] };
    expect(readPage(earlier, complete).messages.map(m => m.id)).toEqual(["earlier", "m"]);
  });
});
