// Sicherheitstests für die Bestätigungsfläche (Knoten UI-06).
//
// Die statischen Tests prüfen die gerenderte Auszeichnung, die Tests der
// Liste klicken in einem echten React-Baum (`createRoot` + `act`) gegen ein
// ersetztes `fetch`:
// - eine irreversible Aktion ist sichtbar und textlich anders markiert als
//   eine umkehrbare;
// - ein Befundtext mit `<img src=x onerror=...>` erscheint als Text, nie
//   als Markup;
// - fehlt die Route, erscheint eine Lücken-Meldung statt eines
//   funktionslosen oder täuschend aktiven Knopfes;
// - es gibt genau drei Entscheidungsknöpfe, keinen versteckten vierten
//   Weg, eine Aktion ohne Entscheidung auszulösen;
// - eine Entscheidung geht genau einmal hinaus, auch bei ungewissem
//   Ergebnis;
// - ohne lesbaren Fragetext ist nur eine Ablehnung möglich;
// - Anfragen laufender Chats zeigen nur die Knöpfe, die der Host erlaubt, und
//   eine unvollständige Liste sagt das.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { ApprovalRequestPanel, PendingApprovalsPanel } from "../_components/ApprovalRequestPanel";
import type { PendingApprovalView } from "../_lib/approvalTypes";

function irreversibleView(rationale: string): PendingApprovalView {
  return {
    record: {
      request: "approval-1",
      session: "session-1",
      callId: "call-1",
      actor: { kind: "operator", id: "alice" },
      issuedAt: "2026-09-01T00:00:00Z",
    },
    actionKind: "warden.kill_process_tree",
    irreversible: true,
    rationale,
  };
}

function reversibleView(rationale: string): PendingApprovalView {
  return {
    ...irreversibleView(rationale),
    actionKind: "warden.freeze_cgroup",
    irreversible: false,
  };
}

describe("ApprovalRequestPanel", () => {
  it("markiert eine irreversible Aktion sichtbar und unterscheidbar von einer umkehrbaren", () => {
    const irreversibleHtml = renderToStaticMarkup(
      <ApprovalRequestPanel view={irreversibleView("Prozessbaum verhält sich verdächtig")} />,
    );
    const reversibleHtml = renderToStaticMarkup(
      <ApprovalRequestPanel view={reversibleView("cgroup zeigt Anomalie")} />,
    );

    const irreversibleDom = new DOMParser().parseFromString(irreversibleHtml, "text/html");
    const reversibleDom = new DOMParser().parseFromString(reversibleHtml, "text/html");

    expect(
      irreversibleDom.querySelector('[data-testid="approval-irreversible-warning"]'),
    ).not.toBeNull();
    expect(
      irreversibleDom.querySelector('[data-testid="approval-reversible-notice"]'),
    ).toBeNull();

    expect(
      reversibleDom.querySelector('[data-testid="approval-reversible-notice"]'),
    ).not.toBeNull();
    expect(
      reversibleDom.querySelector('[data-testid="approval-irreversible-warning"]'),
    ).toBeNull();

    expect(irreversibleHtml).toContain("Nicht umkehrbar");
    expect(irreversibleHtml).not.toContain("Umkehrbar");
    expect(reversibleHtml).toContain("Umkehrbar");
    expect(reversibleHtml).not.toContain("Nicht umkehrbar");
  });

  it("zeigt einen bösartigen Befundtext als reinen Text, nie als <img>-Markup", () => {
    const payload = "<img src=x onerror=alert(1)>";
    const html = renderToStaticMarkup(<ApprovalRequestPanel view={irreversibleView(payload)} />);
    const dom = new DOMParser().parseFromString(html, "text/html");

    expect(dom.querySelectorAll("img").length).toBe(0);
    expect(html).toContain("&lt;img");
    const pres = Array.from(dom.querySelectorAll("pre")).map((el) => el.textContent);
    expect(pres).toContain(payload);
  });

  it("bietet genau drei Entscheidungsknöpfe an, solange eine Route erwartet werden könnte", () => {
    const html = renderToStaticMarkup(
      <ApprovalRequestPanel view={irreversibleView("Befund")} />,
    );
    const dom = new DOMParser().parseFromString(html, "text/html");
    const buttons = Array.from(dom.querySelectorAll("button"));
    expect(buttons.length).toBe(3);
    expect(dom.querySelector('[data-testid="approval-decision-approved"]')).not.toBeNull();
    expect(dom.querySelector('[data-testid="approval-decision-rejected"]')).not.toBeNull();
    expect(dom.querySelector('[data-testid="approval-decision-approved_once"]')).not.toBeNull();
  });

  it("zeigt die Anfrage-ID und Sitzung als Text, nie interpretiert", () => {
    const html = renderToStaticMarkup(
      <ApprovalRequestPanel view={irreversibleView("Befund")} />,
    );
    expect(html).toContain("approval-1");
    expect(html).toContain("session-1");
  });
});

describe("PendingApprovalsPanel", () => {
  const QUESTION = `tool 'agent.grant' requires approval; ${"langer Grund ".repeat(80)}\n<img src=x onerror=alert(1)>`;
  const item = {
    request: "approval-1",
    session: "session-1",
    call_id: "call-1",
    actor: { kind: "operator", id: "owner" },
    issued_at: "2026-09-01T00:00:00Z",
    summary: QUESTION as string | null,
  };
  const { summary: _summary, ...withoutText } = item;

  let container: HTMLDivElement;
  let root: Root;
  /** Gesendete Entscheidungen, in Reihenfolge. */
  let sent: unknown[];
  let listed: number;

  beforeEach(() => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    sent = [];
    listed = 0;
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
  });

  /** Bestätigt eine Entscheidung so, wie `approval.resolve` es tut. */
  async function confirm(body: { session: string; request: string; decision: string }) {
    return Response.json({
      text: JSON.stringify({
        id: body.request,
        session: body.session,
        decision: body.decision,
        resolved_at: "2026-09-01T00:01:00Z",
        actor: item.actor,
      }),
    });
  }

  async function open(
    pending: readonly object[],
    resolve: (body: { session: string; request: string; decision: string }) => Promise<Response> = confirm,
    limit = 200,
    host?: object,
  ): Promise<void> {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (path: string, init: RequestInit) => {
        if (path === "/api/approval-pending") {
          listed += 1;
          return Response.json({ text: JSON.stringify({ pending, limit, host }) });
        }
        expect(path).toBe("/api/approval-resolve");
        const body = JSON.parse(String(init.body));
        sent.push(body);
        return resolve(body);
      }),
    );
    await act(async () => root.render(<PendingApprovalsPanel />));
  }

  function find(testId: string): HTMLElement | null {
    return container.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
  }

  function decisions(): (string | undefined)[] {
    return Array.from(
      container.querySelectorAll<HTMLElement>('[data-testid^="approval-decision-"]'),
    ).map((button) => button.dataset.testid);
  }

  async function click(testId: string): Promise<void> {
    await act(async () => find(testId)?.click());
  }

  it("zeigt den ganzen Fragetext als Text und behauptet nichts über die Umkehrbarkeit", async () => {
    await open([item]);
    const pres = Array.from(container.querySelectorAll("pre")).map((el) => el.textContent);
    expect(pres).toEqual(expect.arrayContaining([QUESTION, "approval-1", "call-1", "owner"]));
    expect(container.querySelector("img")).toBeNull();
    expect(find("approval-reversibility-unknown")).not.toBeNull();
    expect(find("approval-irreversible-warning")).toBeNull();
    expect(find("approval-reversible-notice")).toBeNull();
    expect(decisions()).toHaveLength(3);
  });

  it.each(["approved", "approved_once", "rejected"])(
    "sendet %s genau einmal für genau diese Anfrage",
    async (decision) => {
      await open([item]);
      await click(`approval-decision-${decision}`);
      expect(sent).toEqual([
        { session: "session-1", request: "approval-1", decision, comment: null },
      ]);
      expect(find("approval-resolved-notice")).not.toBeNull();
      expect(decisions()).toEqual([]);
    },
  );

  it("zeigt eine abgelaufene Anfrage als geschlossen", async () => {
    await open([item], async () =>
      Response.json({ error: "Anfrage ist abgelaufen" }, { status: 400 }),
    );
    await click("approval-decision-approved");
    expect(find("approval-closed-notice")?.textContent).toContain("Anfrage ist abgelaufen");
    expect(decisions()).toEqual([]);
    expect(sent).toHaveLength(1);
  });

  it("lässt nach einer sicheren Ablehnung einen neuen Versuch zu", async () => {
    await open([item], async () =>
      Response.json({ error: "abweichender Genehmiger" }, { status: 503 }),
    );
    await click("approval-decision-approved");
    expect(find("approval-submit-error")?.textContent).toContain("abweichender Genehmiger");
    expect(decisions()).toHaveLength(3);
  });

  it("wiederholt eine ungewisse Entscheidung nie, auch nicht beim Neuladen", async () => {
    await open([item], () => Promise.reject(new TypeError("offline")));
    await click("approval-decision-approved");
    expect(find("approval-uncertain-notice")).not.toBeNull();
    expect(decisions()).toEqual([]);

    await click("approval-reload");
    expect(listed).toBe(2);
    expect(sent).toHaveLength(1);
    expect(find("approval-uncertain-notice")).toBeNull();
  });

  it("bietet ohne lesbaren Fragetext nur die Ablehnung an", async () => {
    await open([withoutText]);
    expect(find("approval-question-missing")?.textContent).toContain(
      "Zu dieser Anfrage ist kein Fragetext gespeichert.",
    );
    expect(decisions()).toEqual(["approval-decision-rejected"]);
    expect(container.textContent).toContain("call-1");
  });

  it("nennt einen unlesbaren Fragetext nicht fehlend", async () => {
    await open([{ ...item, summary: null }]);
    expect(find("approval-question-missing")?.textContent).toContain(
      "Der gespeicherte Fragetext ist nicht lesbar.",
    );
    expect(decisions()).toEqual(["approval-decision-rejected"]);
  });

  it.each(["", " \n\t"])("behandelt einen leeren Fragetext (%j) nicht als Frage", async (summary) => {
    await open([{ ...item, summary }]);
    expect(find("approval-question-missing")?.textContent).toContain(
      "Der gespeicherte Fragetext ist leer.",
    );
    expect(container.textContent).toContain("ist nur eine Ablehnung möglich");
    expect(decisions()).toEqual(["approval-decision-rejected"]);
  });

  const hosted = {
    ...item,
    hosted: true,
    decisions: ["approved", "rejected"],
    expires_at: "2026-09-01T00:05:00Z",
    question: false,
  };

  it("zeigt für einen laufenden Chat nur die erlaubten Entscheidungen", async () => {
    await open([hosted]);
    expect(decisions()).toEqual(["approval-decision-approved", "approval-decision-rejected"]);
    expect(container.textContent).toContain("Aus einem laufenden Chat");
    expect(container.textContent).toContain("2026-09-01T00:05:00Z");
    await click("approval-decision-approved");
    expect(sent).toEqual([
      { session: "session-1", request: "approval-1", decision: "approved", comment: null },
    ]);
  });

  it("lässt eine Frage des Agenten nur ablehnen", async () => {
    await open([{ ...hosted, question: true }]);
    expect(find("approval-needs-answer")).not.toBeNull();
    expect(decisions()).toEqual(["approval-decision-rejected"]);
  });

  it("nennt eine Anfrage ohne mögliche Entscheidung als hier nicht beantwortbar", async () => {
    await open([{ ...hosted, decisions: ["approved"], question: true }]);
    expect(find("approval-no-decision")).not.toBeNull();
    expect(decisions()).toEqual([]);
    expect(container.querySelector("textarea")).toBeNull();
  });

  it.each([
    [{ state: "unavailable" }, "antwortet nicht"],
    [{ state: "not_permitted" }, "nur der lokale Zugang"],
    [{ state: "running", complete: false, unsearched_chats: 3 }, "Nicht geprüfte Chats: 3"],
  ])("behauptet bei %j nicht, dass nichts offen ist", async (host, text) => {
    await open([], confirm, 200, host);
    expect(find("approval-host-notice")?.textContent).toContain(text);
    expect(find("approval-list-empty")?.textContent).toBe("Keine Anfragen gefunden");
  });

  it("zeigt den Hinweis zum Host auch über einer gefüllten Liste", async () => {
    await open([item], confirm, 200, { state: "unavailable" });
    expect(find("approval-host-notice")).not.toBeNull();
    expect(decisions()).toHaveLength(3);
  });

  it.each([
    [undefined, null],
    [{ state: "running", complete: true, unsearched_chats: 0 }, null],
    [{ state: "no_host" }, "Es läuft kein Sitzungs-Host."],
  ])("nennt eine vollständig gelesene Liste leer: %j", async (host, notice) => {
    await open([], confirm, 200, host);
    expect(find("approval-host-notice")?.textContent ?? null).toBe(notice);
    expect(find("approval-list-empty")?.textContent).toBe("Keine offenen Genehmigungsanfragen");
  });

  it("gibt jedem Kommentarfeld eine eigene Kennung und nennt die Obergrenze", async () => {
    await open([item, { ...item, request: "approval-2" }], confirm, 2);
    const ids = Array.from(container.querySelectorAll("textarea")).map((el) => el.id);
    expect(ids).toHaveLength(2);
    expect(new Set(ids).size).toBe(2);
    expect(find("approval-list-limit")?.textContent).toContain("höchstens 2 Anfragen");
  });

  it("unterscheidet eine leere Liste von einer unlesbaren Antwort", async () => {
    await open([]);
    expect(find("approval-list-empty")).not.toBeNull();
    await open([{}]);
    await click("approval-reload");
    expect(find("approval-list-empty")).toBeNull();
    expect(find("approval-list-error")).not.toBeNull();
  });
});
