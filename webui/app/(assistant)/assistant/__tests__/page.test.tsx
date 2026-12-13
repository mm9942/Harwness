import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import PersonalUiaPage from "../page";
import { findRoute } from "@/lib/webClient";
import { PersonalUiaLink } from "@/components/ui/PersonalUiaLink";

vi.mock("@/lib/webClient", () => ({ findRoute: vi.fn() }));

afterEach(() => {
  vi.mocked(findRoute).mockReset();
  vi.restoreAllMocks();
});

describe("Persönliche UIA", () => {
  it("verwendet einen eigenen stabilen Navigationspfad", () => {
    const html = renderToStaticMarkup(<PersonalUiaLink />);
    expect(html).toContain('href="/assistant"');
    expect(html).toContain("Persönliche UIA");
  });

  it("zeigt fehlende Unterstützung als Status ohne Gesprächsansicht", () => {
    const fetch = vi.spyOn(globalThis, "fetch");
    const html = renderToStaticMarkup(<PersonalUiaPage />);
    expect(findRoute).toHaveBeenCalledWith("assistant.instances");
    expect(html).toContain('role="status"');
    expect(html).toContain("unterstützt noch keine persönliche UIA");
    expect(html).not.toContain("<textarea");
    expect(html).not.toContain('href="/chat"');
    expect(fetch).not.toHaveBeenCalled();
  });

  it("behandelt eine registrierte Route alleine noch nicht als bestätigte Auswahl", () => {
    vi.mocked(findRoute).mockReturnValue({
      operation: "assistant.instances",
      path: "/api/assistant-instances",
      method: "GET",
      permission: "Owner",
      approval: "None",
    });
    const fetch = vi.spyOn(globalThis, "fetch");
    const html = renderToStaticMarkup(<PersonalUiaPage />);
    expect(html).toContain("keine persönliche UIA bestätigt");
    expect(html).not.toContain("<textarea");
    expect(fetch).not.toHaveBeenCalled();
  });
});
