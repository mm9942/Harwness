import Link from "next/link";
import type { JSX } from "react";

export const personalUiaTitle = "Persönliche UIA";

export function PersonalUiaLink(): JSX.Element {
  return <Link href="/assistant" prefetch={false}>{personalUiaTitle}</Link>;
}
