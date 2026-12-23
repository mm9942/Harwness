import { afterEach, describe, expect, it, vi } from "vitest";

import { WEB_ROUTES } from "@/lib/webClient";

import {
  ADMIN_OPERATIONS,
  fetchDefinitionRegistry,
  fetchModelBehaviorProposals,
  fetchModelCatalog,
  resolveDefinitionRegistryRoute,
  resolveModelBehaviorProposalRoute,
  resolveModelCatalogRoute,
} from "../webRoutes";

describe("webRoutes (Verwaltungsfläche)", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("die Verwaltungsoperationen sind noch nicht deklariert", () => {
    const declared = WEB_ROUTES.map((route) => route.operation);
    for (const operation of Object.values(ADMIN_OPERATIONS)) {
      expect(declared).not.toContain(operation);
    }
  });

  it("resolve* liefert überall undefined, solange keine Route deklariert ist", () => {
    expect(resolveModelCatalogRoute()).toBeUndefined();
    expect(resolveModelBehaviorProposalRoute()).toBeUndefined();
    expect(resolveDefinitionRegistryRoute()).toBeUndefined();
  });

  it("fetch* ruft niemals global fetch auf, wenn keine Route existiert", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);

    await Promise.all([fetchModelCatalog(), fetchModelBehaviorProposals(), fetchDefinitionRegistry()]);

    expect(fetchSpy).not.toHaveBeenCalled();
  });
});
