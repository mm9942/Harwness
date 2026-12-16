import Link from "next/link";
import type { JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";
import { personalUiaTitle } from "@/components/ui/PersonalUiaLink";

export default function PersonalUiaPage(): JSX.Element {
  return (
    <main aria-labelledby="personal-uia-title">
      <h1 id="personal-uia-title">{personalUiaTitle}</h1>
      <div role="status">
        <DataBlock value="Für diese Ansicht liegt keine autorisierte UIA-Auswahl vor." />
      </div>
      <p><Link href="/">Zu den Sitzungen</Link></p>
    </main>
  );
}
