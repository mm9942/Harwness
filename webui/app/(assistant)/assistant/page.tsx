import Link from "next/link";
import type { JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";
import { personalUiaTitle } from "@/components/ui/PersonalUiaLink";
import { findRoute } from "@/lib/webClient";

export default function PersonalUiaPage(): JSX.Element {
  // Registry presence checks deployment capability. The future authenticated
  // bridge must supply the enrolled user's selected, pinned instance before
  // any personal name or conversation can be rendered.
  const route = findRoute("assistant.instances");
  const status = route === undefined
    ? "Diese Webverbindung unterstützt noch keine persönliche UIA."
    : "Für diese Webverbindung ist keine persönliche UIA bestätigt.";

  return (
    <main aria-labelledby="personal-uia-title">
      <h1 id="personal-uia-title">{personalUiaTitle}</h1>
      <div role="status">
        <DataBlock value={status} />
      </div>
      <p><Link href="/">Zu den Sitzungen</Link></p>
    </main>
  );
}
