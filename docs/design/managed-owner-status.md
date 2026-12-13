# Managed Owner Status

Managed Owner Status is an opt-in, read-only status visit for a signed, committed Client Onion successor. It uses the mounted Client publication for the device visit and a separately authenticated Status Hub to confirm Owner placement. The normal chat connection has its own lifecycle.

## Owner configuration

Add the following top-level setting to the existing, private `owner-placement-hub.toml` used by the direct Owner placement listener.

```toml
managed_status = true
```

The setting defaults to `false`. Existing installations keep their current status configuration. A build with managed Onion support and an independently pinned Onion Hub are required. The standard Linux managed publisher supports ordered withdrawal and writes. A protected publisher with an independently cancelable network lifetime currently refuses managed status.

Managed mode uses the existing private `owner-placement-observer.toml` and `owner-placement-observer-checkpoint.json`. The enrollment pins the exact Hub Onion and transport key, Owner transport and process keys, Client scope and controller authority, and independent ML-DSA-87 observer authority. The checkpoint must carry that observer's valid signature and match the current signed Client Commit, including its scope, locator generation and commit digest. A first-generation route has no committed successor and is ineligible.

If the observer enrollment or current signed checkpoint is missing, invalid or withdrawn, Owner Status is unavailable and chat remains available. The managed listener exposes only the managed status path. Previously enrolled static status settings do not provide failover. The pinned Hub node remains excluded from the device registry and has no ordinary session grants.

## Commissioning and restart

1. Follow the [placement listener setup](../planning/99-cloud-hub-mtls-tor/owner-placement-listener.md). Configure the independent Hub's matching `[[owners]]` row with `[owners.managed_observer]`, its own trust anchor and retained floor. Omit the static proof endpoint on this row. Enroll the intended device for the exact session with Hub Observe permission.
2. Coordinate the **next** Owner epoch before applying a pinned configuration change by restarting the Owner. Opening the SessionHost advances its durable epoch. Match the new epoch in the Owner pin, the Hub's Owner trust and assignments, and the placement enrollment. Include an active `report_assignments` entry for the session. A stale Owner pin leaves chat available and prevents proof, status and reporting for that launch. A future pin rejects startup. Restore service by provisioning the correct next epoch through the authorized setup process. Never rewind the stored epoch.
3. Start the Owner and supervise Hub startup. Verify a fresh Owner report for the exact placement and an authenticated Hub visit. A signed Client publication alone cannot authorize Observe.
4. When a watched observer input is replaced, the affected Hub listener exits. Supervise its restart with the retained floor, verify a fresh successor proof and advance the floor if appropriate before retrying a visit. Keep the existing chat attachment. Never discard the retained floor or silently replace a trust anchor to clear a refusal.

## Request and withdrawal behavior

The Client device and the Status Hub authenticate independently. The phone pins the Hub transport and compares its response to the retained Client route. The Hub and Owner check the independent observer authority. The phone has no separate observer enrollment or retained observer checkpoint. The Hub considers one current, exact-session Observe grant for the original enrolled device, checks its independent retained observer floor, and verifies a fresh signature from the exact Owner process. The Owner recomputes policy from its protected files and the accepted physical publication. The listener binds the short-lived reservation and replies to that same launch. The Owner rereads the pinned policy and exact observer artifact before signing and during both placement lookups. The Hub's reply carries only the correlated, verified placement data needed for this read.

A retired publication, changed proof artifact during a request, revoked grant or mismatched checkpoint fails the status visit. A subsequent status visit starts with fresh verification. The status path grants no session control and performs no chat or route updates.
