// No File object, name, path or URL crosses this boundary. Only explicitly
// selected text is decoded. Reference drafts contain the exact length and
// digest of the original bytes, independent of browser-provided media types.
export type ArtifactKind = "file" | "image" | "text";

export const maxReferenceBytes = 8 * 1024 * 1024;
export const maxExcerptBytes = 2048;
export const maxMessageBytes = 4096;

const unsafe = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\u061c\u200b-\u200f\u2028-\u202e\u2066-\u2069\ufeff]/u;
const imageMagic = {
  PNG: [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
  JPEG: [0xff, 0xd8, 0xff],
};

export type DraftIssue = "unsupported" | "size" | "format" | "text" | "read" | "control" | "message";

export function fitDraft(existing: string, literal: string): { issue: DraftIssue } | { text: string } {
  if (unsafe.test(existing) || /^[!/:]/u.test(existing.trimStart())) return { issue: "control" };
  const text = existing ? existing + "\n\n" + literal : literal;
  if (new TextEncoder().encode(text).length > maxMessageBytes) return { issue: "message" };
  return { text };
}

export async function localArtifact(
  file: Pick<File, "size" | "arrayBuffer">, kind: ArtifactKind,
): Promise<{ literal: string } | { issue: DraftIssue }> {
  if (globalThis.isSecureContext !== true || !globalThis.crypto?.subtle?.digest) return { issue: "unsupported" };
  if (!Number.isSafeInteger(file.size) || file.size < 1 ||
      file.size > (kind === "text" ? maxExcerptBytes : maxReferenceBytes)) return { issue: "size" };
  let bytes: Uint8Array<ArrayBuffer> | undefined;
  try {
    bytes = new Uint8Array(await file.arrayBuffer());
    if (bytes.length !== file.size) return { issue: "read" };
    let label: string = kind;
    let message = "Reference only. File contents stay on this device.";
    if (kind === "image") {
      const match = Object.entries(imageMagic).find(([, prefix]) => prefix.every((byte, i) => bytes![i] === byte));
      if (!match) return { issue: "format" };
      label = match[0];
    } else if (kind === "text") {
      let text: string;
      try {
        // Preserve the BOM so that the same policy as the issuer rejects it.
        text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
      } catch {
        return { issue: "text" };
      }
      if (!text.trim() || unsafe.test(text)) return { issue: "text" };
      message = "Quoted text for discussion only\n" + text;
    } else if (kind !== "file") {
      return { issue: "format" };
    }
    const hash = new Uint8Array(await globalThis.crypto.subtle.digest("SHA-256", bytes));
    if (hash.length !== 32) return { issue: "unsupported" };
    const digest = Array.from(hash, byte => byte.toString(16).padStart(2, "0")).join("");
    return { literal: "[Local " + label + " · " + bytes.length + " bytes · SHA-256 " + digest + "]\n" + message };
  } catch {
    return { issue: "read" };
  } finally {
    bytes?.fill(0);
  }
}
