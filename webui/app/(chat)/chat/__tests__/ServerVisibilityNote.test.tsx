import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { ServerVisibilityNote } from "../_components/ServerVisibilityNote";

describe("ServerVisibilityNote", () => {
  it("nennt Server und Modellanbieter ohne Ende-zu-Ende-Versprechen", () => {
    const html = renderToStaticMarkup(<ServerVisibilityNote />);
    expect(html).toContain("Der Server entschlüsselt, verarbeitet und speichert");
    expect(html).toContain("Modellanbieter erhält");
    expect(html).toContain("nur den Transportweg");
    expect(html).not.toMatch(/Ende-zu-Ende|end-to-end/i);
    expect(html).not.toContain("<textarea");
  });
});
