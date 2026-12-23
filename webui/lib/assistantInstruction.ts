// The host starts an instruction of the assistant with this marker. Only the
// display replaces it. Use this only for messages of the user side: an answer
// that quotes the marker keeps it.
export const instructionMarker = "[harw-assistant] ";
export const instructionLabel = "Vom Assistenten gesendet";

/** The instruction without its marker, or `undefined` for any other message. */
export function assistantInstruction(text: string): string | undefined {
  return text.startsWith(instructionMarker) ? text.slice(instructionMarker.length) : undefined;
}
