"use client";

import Link from "next/link";
import { useEffect, useState, type JSX } from "react";

import { callAssistant } from "@/lib/webClient";

export const personalUiaTitle = "Persönliche UIA";

type Selected = { name: string; unread: number | null };

/**
 * Navigationseintrag der persönlichen UIA.
 *
 * Liest den Namen und die Ungelesen-Zahl der ausgewählten UIA aus der
 * bestehenden Browser-Sitzung (`summary`): ein reiner Lesebefehl, der an der
 * Sitzung nichts ändert, auch keine offene Prüfung in einem zweiten Fenster.
 * Ohne sichere Antwort bleibt die neutrale Bezeichnung stehen, ebenso bei
 * einem älteren Gateway, das diesen Befehl nicht kennt. Wie die Arbeitsfläche
 * verwirft der Eintrag die Angaben beim Verbergen der Seite und beim Ablauf
 * der Freigabe.
 */
export function PersonalUiaLink(): JSX.Element {
  const [uia, setUia] = useState<Selected>();

  useEffect(() => {
    let request: AbortController | undefined;
    let expiry: number | undefined;
    const clear = () => {
      request?.abort();
      request = undefined;
      window.clearTimeout(expiry);
      setUia(undefined);
    };
    const load = async () => {
      // Bei der Rückkehr aus dem Seitenspeicher melden sich `pageshow` und
      // `visibilitychange`: eine zweite Anfrage läse neben der noch laufenden
      // ersten nur dasselbe noch einmal.
      if (document.hidden || request) return;
      const controller = new AbortController();
      request = controller;
      const sentAt = performance.now();
      try {
        const reply = await callAssistant({ action: "summary" }, "bootstrap", null, controller.signal);
        if (controller.signal.aborted || reply.state === "ok" || !reply.summary?.name) return;
        const lifetime = reply.summary.valid_ms - Math.max(0, performance.now() - sentAt);
        if (lifetime <= 0) return;
        expiry = window.setTimeout(clear, lifetime);
        setUia({ name: reply.summary.name, unread: reply.summary.unread });
      } catch {
        // Unbekannt bleibt unbekannt: die neutrale Bezeichnung steht schon.
      }
    };
    const visibility = () => { if (document.hidden) clear(); else void load(); };
    const restored = (event: PageTransitionEvent) => { if (event.persisted) void load(); };
    document.addEventListener("visibilitychange", visibility);
    window.addEventListener("pagehide", clear);
    window.addEventListener("pageshow", restored);
    void load();
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      window.removeEventListener("pagehide", clear);
      window.removeEventListener("pageshow", restored);
      request?.abort();
      window.clearTimeout(expiry);
    };
  }, []);

  return (
    <Link href="/assistant" prefetch={false}>
      <bdi>{uia?.name ?? personalUiaTitle}</bdi>
      {uia?.unread ? <span> · {uia.unread} ungelesen</span> : null}
    </Link>
  );
}
