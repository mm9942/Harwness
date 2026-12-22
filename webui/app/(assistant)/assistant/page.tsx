import type { JSX } from "react";

import { ServerVisibilityNote } from "../../(chat)/chat/_components/ServerVisibilityNote";
import { AssistantWorkspace } from "./_components/AssistantWorkspace";

export default function PersonalUiaPage(): JSX.Element {
  return (
    <>
      <ServerVisibilityNote />
      <AssistantWorkspace />
    </>
  );
}
