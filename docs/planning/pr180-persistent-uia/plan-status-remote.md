# U04 remote plan status

The Linux gateway with the `onion` feature supports an explicit, local foreground read grant for one enrolled Owner device on the authenticated client Onion Session channel. The ordinary remote writer must own the fresh human session created by that device. The device must still have its original tenant, current membership and pinned key. Private writers, agents, generic client workspace labels and tenantless sessions are ineligible.

On the gateway, use the active profile and a trusted interactive terminal. Replace the placeholders with local identifiers. Choose at least one of `--goal` and `--plan`. For an unshared host the canonical project root must be the configured working directory. With profile sharing it must match the exact server-side session project, tenant and permitted roots. The selected rows must have the same tenant.

```sh
harw session allow-plan-status --device "$DEVICE" --session "$SESSION" \
  --workspace "$PROJECT" --goal "$GOAL" --plan "$PLAN" --seconds 60
```

Check the operator preview, including membership, device, session, project, selected IDs, revision and expiry interval. Type `freigeben` to approve that exact selection. Leave the command running. Ctrl+C or process exit withdraws the grant. At most one grant can be active per profile. Its lifetime is 1–60 seconds. Never copy or restore the private `.plan-status-v1.*` files.

Reconnect Android or the SDK after confirmation. The client must negotiate `plan_status_v1`, attach to the same session, request a binding at its exact head and inspect with that binding while still attached. A different attachment, head, selection revision, gateway epoch, enrollment, key or project invalidates the read. A changed selection requires fresh operator approval. Existing Chat or Observe permissions alone never issue the grant.

Only pseudonymous IDs, phases, counts and revisions are returned. This read grants no project listing, transcript, file, tool, ledger or mutation capability. Kanban has no independent tenant association in this adapter and remains local.
