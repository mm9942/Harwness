import { webcrypto } from "node:crypto";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fitDraft, localArtifact, maxExcerptBytes, maxReferenceBytes } from "../assistantArtifact";

const abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
function local(bytes: Uint8Array) {
  return { size: bytes.length, arrayBuffer: async () => bytes.slice().buffer };
}
const text = (value: string) => local(new TextEncoder().encode(value));

beforeEach(() => {
  vi.stubGlobal("isSecureContext", true);
  vi.stubGlobal("crypto", webcrypto);
});
afterEach(() => { vi.unstubAllGlobals(); });

describe("explicit local personal chat drafts", () => {
  it("uses the same literal as the Rust renderer and only decodes opt-in excerpts", async () => {
    const file = { ...text("abc"), name: "private-name.txt", type: "image/png" };
    expect(await localArtifact(file, "file")).toEqual({
      literal: "[Local file · 3 bytes · SHA-256 " + abc + "]\nReference only. File contents stay on this device.",
    });
    expect(await localArtifact(file, "text")).toEqual({
      literal: "[Local text · 3 bytes · SHA-256 " + abc + "]\nQuoted text for discussion only\nabc",
    });
    expect(await localArtifact(file, "image")).toEqual({ issue: "format" });
    const exact = "ä\r\n\t \"<script>\" \n\n";
    const draft = await localArtifact(text(exact), "text");
    expect("literal" in draft && draft.literal.endsWith("\n" + exact)).toBe(true);
    for (const [image, prefix] of [["JPEG", [255, 216, 255]], ["PNG", [137, 80, 78, 71, 13, 10, 26, 10]]] as const) {
      const match = await localArtifact(local(new Uint8Array(prefix)), "image");
      expect("literal" in match && match.literal.startsWith("[Local " + image + " · ")).toBe(true);
    }
  });

  it("does not read oversized or insecure inputs and fails on a shorter read", async () => {
    const file = { size: maxReferenceBytes + 1, arrayBuffer: vi.fn(async () => new ArrayBuffer(4)) };
    expect(await localArtifact(file, "file")).toEqual({ issue: "size" });
    file.size = maxExcerptBytes + 1;
    expect(await localArtifact(file, "text")).toEqual({ issue: "size" });
    file.size = 0;
    expect(await localArtifact(file, "file")).toEqual({ issue: "size" });
    file.size = 5;
    vi.stubGlobal("isSecureContext", false);
    expect(await localArtifact(file, "file")).toEqual({ issue: "unsupported" });
    expect(file.arrayBuffer).not.toHaveBeenCalled();
    vi.stubGlobal("isSecureContext", true);
    expect(await localArtifact(file, "file")).toEqual({ issue: "read" });
    vi.stubGlobal("crypto", {});
    expect(await localArtifact(file, "file")).toEqual({ issue: "unsupported" });
    expect(file.arrayBuffer).toHaveBeenCalledTimes(1);
  });

  it("preserves the full text limit and rejects malformed encoding and invisible control characters", async () => {
    expect(await localArtifact(local(new Uint8Array([0xc3, 0x28])), "text")).toEqual({ issue: "text" });
    for (const invalid of [" \n\t", "\ufeffabc", "x\u061c", "a\u200b", "b\u200f", "a\u202e", "x\u2066", "a\0", "b\u0085"]) {
      expect(await localArtifact(text(invalid), "text")).toEqual({ issue: "text" });
    }
    const accepted = await localArtifact(text("ä".repeat(1024)), "text");
    expect("literal" in accepted && accepted.literal.startsWith("[Local text · 2048 bytes")).toBe(true);
  });

  it("never adds a document to a command and measures the combined draft in UTF-8 bytes", () => {
    for (const prefix of ["  /run", "\t!task", "\u2002:config", "text\u200f"]) {
      expect(fitDraft(prefix, "record")).toEqual({ issue: "control" });
    }
    expect(fitDraft("", "first")).toEqual({ text: "first" });
    expect(fitDraft("Draft \n", "literal\r\n")).toEqual({ text: "Draft \n\n\nliteral\r\n" });
    const original = "ä".repeat(2046);
    expect(fitDraft(original, "xy")).toEqual({ text: original + "\n\nxy" });
    expect(fitDraft(original, "xyz")).toEqual({ issue: "message" });
  });
});
