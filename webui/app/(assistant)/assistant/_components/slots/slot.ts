import type { ComponentType } from "react";

import type { Message, Session } from "@/lib/assistant";
import type { Run, State } from "../useAssistant";

export type SlotProps = { session: Session; state: State; busy: boolean; run: Run };
export type MessageProps = SlotProps & { message: Message };
type Panel = { label: string; View: ComponentType<SlotProps> };

// One mounted function. A slot fills only the places it needs. Nothing of it
// is shown while the bridge does not offer the function.
export type Slot = {
  header?: ComponentType<SlotProps>;
  message?: ComponentType<MessageProps>;
  /** The `message` part also works in a named conversation: its bridge names that conversation and the host handles it. */
  named?: boolean;
  tab?: Panel;
  section?: Panel;
  /** Hides the tab until the host has reported this function. Without it an offered tab is always shown. */
  shown?: (state: State) => boolean;
};
