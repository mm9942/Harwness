import type { JSX } from "react";

import { ChatView } from "./_components/ChatView";
import { ServerVisibilityNote } from "./_components/ServerVisibilityNote";

export default function MasterChatPage(): JSX.Element {
  return (
    <>
      <ServerVisibilityNote />
      <ChatView scope={{ kind: "master" }} title="Persönliche UIA" />
    </>
  );
}
