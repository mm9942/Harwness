import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import PersonalUiaPage from "../page";
import { PersonalUiaLink } from "@/components/ui/PersonalUiaLink";

afterEach(() => {
  vi.restoreAllMocks();
});

describe("Persönliche UIA", () => {
  it("verwendet einen eigenen stabilen Navigationspfad", () => {
    const html = renderToStaticMarkup(<PersonalUiaLink />);
    expect(html).toContain('href="/assistant"');
    expect(html).toContain("Persönliche UIA");
  });

  it("zeigt den fehlenden autorisierten Kontext ohne Gesprächsansicht", () => {
    const fetch = vi.spyOn(globalThis, "fetch");
    const html = renderToStaticMarkup(<PersonalUiaPage />);
    expect(html).toContain('role="status"');
    expect(html).toContain("keine autorisierte UIA-Auswahl");
    expect(html).not.toContain("<textarea");
    expect(html).not.toContain('href="/chat"');
    expect(fetch).not.toHaveBeenCalled();
  });
});
