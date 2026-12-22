// Navigationseintrag der persönlichen UIA: Name und Ungelesen-Zahl nur aus
// einer sicheren Antwort, sonst die neutrale Bezeichnung.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { callAssistant } from "@/lib/webClient";
import { PersonalUiaLink, personalUiaTitle } from "../PersonalUiaLink";

vi.mock("@/lib/webClient", () => ({ callAssistant: vi.fn() }));

const call = vi.mocked(callAssistant);
let container: HTMLDivElement;
let root: Root;

function reply(unread: number | null, valid_ms = 900_000) {
  return { state: "unsupported" as const, summary: { name: "Ada", unread, valid_ms } };
}

async function render() {
  await act(async () => root.render(<PersonalUiaLink />));
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  call.mockReset();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("PersonalUiaLink", () => {
  it("zeigt Name und Ungelesen-Zahl der ausgewählten UIA", async () => {
    call.mockResolvedValue(reply(3));
    await render();
    expect(container.querySelector("a")?.getAttribute("href")).toBe("/assistant");
    expect(container.textContent).toBe("Ada · 3 ungelesen");
    expect(call).toHaveBeenCalledTimes(1);
    expect(call.mock.calls[0]?.slice(0, 3)).toEqual([{ action: "summary" }, "bootstrap", null]);
  });

  it("zeigt bei unbekannter oder leerer Zahl kein Abzeichen", async () => {
    for (const unread of [null, 0]) {
      call.mockResolvedValue(reply(unread));
      await render();
      expect(container.textContent).toBe("Ada");
      await act(async () => root.unmount());
      root = createRoot(container);
    }
  });

  it("bleibt ohne sichere Antwort neutral", async () => {
    call.mockResolvedValue({ state: "login_required" });
    await render();
    expect(container.textContent).toBe(personalUiaTitle);
  });

  it("bleibt ohne ausgewählte UIA neutral", async () => {
    call.mockResolvedValue({ state: "unsupported", summary: { name: null, unread: null, valid_ms: 900_000 } });
    await render();
    expect(container.textContent).toBe(personalUiaTitle);
  });

  it("bleibt bei einem älteren Gateway neutral und weicht nicht auf resume aus", async () => {
    call.mockResolvedValue({ state: "offline" });
    await render();
    expect(container.textContent).toBe(personalUiaTitle);
    expect(call.mock.calls.map(([command]) => command)).toEqual([{ action: "summary" }]);
  });

  it("bleibt bei einem Netzwerkfehler neutral", async () => {
    call.mockRejectedValue(new Error("offline"));
    await render();
    expect(container.textContent).toBe(personalUiaTitle);
  });

  it("lädt nach der Rückkehr aus dem Seitenspeicher genau einmal neu", async () => {
    call.mockResolvedValue(reply(3));
    await render();
    await act(async () => { window.dispatchEvent(new Event("pagehide")); });
    expect(container.textContent).toBe(personalUiaTitle);
    call.mockResolvedValue(reply(4));
    await act(async () => {
      window.dispatchEvent(Object.assign(new Event("pageshow"), { persisted: true }));
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(call).toHaveBeenCalledTimes(2);
    expect(container.textContent).toBe("Ada · 4 ungelesen");
  });

  it("verwirft die Angaben mit dem Ablauf der Freigabe", async () => {
    vi.useFakeTimers();
    call.mockResolvedValue(reply(2, 5_000));
    await render();
    expect(container.textContent).toContain("Ada");
    await act(async () => { vi.advanceTimersByTime(5_000); });
    expect(container.textContent).toBe(personalUiaTitle);
  });
});
