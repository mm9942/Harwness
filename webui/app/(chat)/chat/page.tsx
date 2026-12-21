import type { JSX } from "react";

import { ChatView } from "./_components/ChatView";

export default function MasterChatPage(): JSX.Element {
  return <ChatView scope={{ kind: "master" }} title="Persönliche UIA" />;
}
