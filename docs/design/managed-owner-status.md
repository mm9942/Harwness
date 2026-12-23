# Managed Owner Status

Managed Owner Status is an opt-in, read-only status visit for a signed, committed Client Onion successor. It uses the mounted Client publication for the device visit and a separately authenticated Status Hub to confirm Owner placement. The normal chat connection has its own lifecycle.

## Owner configuration

Add the following top-level setting to the existing, private `owner-placement-hub.toml` used by the direct Owner placement listener.

```toml
managed_status = true
```

The setting defaults to `false`. Existing installations keep their current status configuration. A build with managed Onion support and an independently pinned Onion Hub are required. The standard Linux managed publisher supports ordered withdrawal and writes. A protected publisher with an independently cancelable network lifetime currently refuses managed status.

Managed mode uses the existing private `owner-placement-observer.toml` and `owner-placement-observer-checkpoint.json`. The enrollment pins the exact Hub Onion and transport key, Owner transport and process keys, Client scope and controller authority, and independent ML-DSA-87 observer authority. The checkpoint must carry that observer's valid signature and match the current signed Client Commit, including its scope, locator generation and commit digest. A first-generation route has no committed successor. The managed lane refuses it in its record, on the Owner, in the gateway and on the phone. The separate lane for that route is described in [Status before the first Commit](#status-before-the-first-commit).

The Hub can separately admit such a route before its first Commit. Set `genesis_proof_file` in the row's `[owners.managed_observer]` table to a private file with the signed genesis proof. The setting is absent by default, which keeps this lane off. It also requires `client_history_file`, because that file announces the first Commit. The history file itself may still be missing. The proof has its own record type and signing domain. The same independent observer authority signs the observer scope, the exact generation-one address and its record, the Owner transport key and the Client controller authority. A proof for another scope, address or key is refused, and neither record is accepted in place of the other.

A genesis proof is valid only while the verified Client history contains no signed Commit. Aborted and pending offers are not Commits. The first Commit closes the lane permanently: the Hub writes `observer-genesis-closed-v1.json` to the retention directory before it acts on the Commit, and an existing retained floor closes the lane as well. A missing or older history file does not reopen it. Do not delete the marker.

On the Hub, admission of a genesis proof opens no floor and dials no Owner. It lets the Hub start, serve its other rows and react to the first Commit. The proof alone grants no visit. For that Owner the Hub serves only the separate genesis lane: a visit still needs a current Owner report that matches the proof, the exact Observe grant and a fresh signature from the Owner process. The managed and static lanes stay closed for it. A changed input, a retained floor or the closing marker ends the lane until a new full admission. The shared types, listener, phone, Owner, gateway and Hub halves are written in the source. None of them has been compiled or run together, so do not rely on generation-one status yet.

If the observer enrollment or current signed checkpoint is missing, invalid or withdrawn, managed Owner Status is unavailable and chat remains available. The listener exposes only the status and proof paths of the enabled signed lanes. Previously enrolled static status settings do not provide failover. The pinned Hub node remains excluded from the device registry and has no ordinary session grants.

## Status before the first Commit

This lane is source only. It has not been compiled or run, and no live fixture covers it.

The Owner offers status on its enrolled generation-one route only with a second top-level setting in the same private `owner-placement-hub.toml`.

```toml
genesis_status = true
```

The setting defaults to `false` and is independent of `managed_status`. Neither setting enables the other lane. The Owner uses the same `owner-placement-observer.toml` enrollment and the same independently pinned Onion Hub as managed mode. It also needs the private file `owner-placement-observer-genesis.json` beside the enrollment, with the same signed content as the Hub's `genesis_proof_file`. The Owner verifies the observer signature and compares the proof with its own accepted publication: Client scope, exact address and enrolled record.

Both sides must opt in: the Owner with `genesis_status`, the Hub with `genesis_proof_file`. The lane has its own paths, stamp and signing domain. A checkpoint is refused as a genesis proof, and a genesis proof is refused as a checkpoint. There is no fallback between the lanes. Static status and static proofs are off while either setting is `true`. A missing or invalid enrollment disables status for that start and does not bring the static lane back. A missing or invalid genesis proof makes status unavailable. Chat remains available in both cases.

The first signed Commit closes the lane for good. An aborted or pending offer does not. After the Commit, status needs `managed_status = true` and a signed checkpoint. Setting both values before the cutover avoids another Owner restart. Editing the pin file withdraws the current trust of a running Owner, so apply the change with the next Owner epoch as described in step 2 below. A phone without support for this lane shows status as unavailable.

## Commissioning and restart

1. Follow the [placement listener setup](../planning/99-cloud-hub-mtls-tor/owner-placement-listener.md). Configure the independent Hub's matching `[[owners]]` row with `[owners.managed_observer]`, its own trust anchor and retained floor. Omit the static proof endpoint on this row. Enroll the intended device for the exact session with Hub Observe permission.
2. Coordinate the **next** Owner epoch before applying a pinned configuration change by restarting the Owner. Opening the SessionHost advances its durable epoch. Match the new epoch in the Owner pin, the Hub's Owner trust and assignments, and the placement enrollment. Include an active `report_assignments` entry for the session. A stale Owner pin leaves chat available and prevents proof, status and reporting for that launch. A future pin rejects startup. Restore service by provisioning the correct next epoch through the authorized setup process. Never rewind the stored epoch.
3. Start the Owner and supervise Hub startup. Verify a fresh Owner report for the exact placement and an authenticated Hub visit. A signed Client publication alone cannot authorize Observe.
4. Replace the Client history and the checkpoint each atomically. The Hub checks its watched inputs every two seconds. After a change it stops admitting visits, waits at most 30 seconds for current reads and its publisher, and repeats the full admission in the same process: pins, policy, signatures, scope, generation, Commit digest, a fresh Owner proof and the retained floor. Links, reservations and tickets of the previous activation are invalid. Verify a fresh Owner report before retrying a visit. Keep the existing chat attachment. Never discard the retained floor or silently replace a trust anchor to clear a refusal.
5. If admission is refused, the Hub stays closed and logs `Owner Hub stays closed until a watched input changes` with a reason class: `hub_configuration`, `input`, `enrollment`, `client_history`, `checkpoint`, `owner_proof`, `retained_floor` or `genesis_proof`. It never returns to the previous inputs and never lowers the floor. It tries again only when an input file is replaced. A half-updated history and checkpoint pair is refused and tried again after the second replacement. Replacing a file with identical bytes also counts, for example when the Owner was not ready to prove its new address.
6. Supervise the process. It still ends for its supervisor when the first admission fails, when the configuration file differs at a renewal, or when the previous activation does not drain in time. Changed trust pins in the configuration always need a restart.

After the first Commit of a route that used a genesis proof, the independent floor does not exist yet and the Hub stays closed for that Owner and its other rows. Stop the Hub, commission the floor once with `provision_once = true` in a configuration with only that Owner, remove the setting, then start the Hub again. A renewal never provisions a floor.

## Request and withdrawal behavior

The Client device and the Status Hub authenticate independently. The phone pins the Hub transport and compares its response to the retained Client route. The Hub and Owner check the independent observer authority. The phone has no separate observer enrollment or retained observer checkpoint. The Hub considers one current, exact-session Observe grant for the original enrolled device, checks its independent retained observer floor, and verifies a fresh signature from the exact Owner process. The Owner recomputes policy from its protected files and the accepted physical publication. The listener binds the short-lived reservation and replies to that same launch. The Owner rereads the pinned policy and exact observer artifact before signing and during both placement lookups. The Hub's reply carries only the correlated, verified placement data needed for this read.

A retired publication, changed proof artifact during a request, revoked grant or mismatched checkpoint fails the status visit. A subsequent status visit starts with fresh verification. The status path grants no session control and performs no chat or route updates.

## Supervised cutover fixture

The ignored Linux case [`live_managed_hub_process_replacement_at_signed_client_cutover`](../../harw-cli/src/session_serve_remote/tests/managed_status_live/publisher_cutover.rs) requires the `owner-placement-hub-onion` feature, explicit `HARW_TEST_LIVE_MANAGED_HUB=1` and live Tor access. It creates private disposable state, synthetic keys, and independent Hub and Owner publishers. The test binary starts a child for each Hub lifetime. A private Unix socket checks the peer UID and process ID in both directions. The Hub child receives public enrollment data and starts its own Tor proof client. Its environment contains no Owner credentials.

1. A commissioning process verifies the existing generation-two Client Commit, provisions the observer floor once, then exits before serving.
2. A new process opens the same floor and serves the authorized device. The test withdraws the Observe grant after the proof connection opens. It also replaces a watched checkpoint after authenticating the reporter and before posting its next report. Authenticated checks and explicit refusals distinguish these failures from a lost socket.
3. The supervisor joins the Hub process. The gateway stages a new publisher, commits generation three, confirms the recipient, and retires the prior publisher. Chat reattaches to the same session and cursor. The independent Hub floor still records generation two.
4. The next Hub process proves the new publication and advances the retained floor. It must reject status before a fresh report and after 31 seconds without renewal. The same Chat attachment remains usable throughout those refusals. A final isolated startup attempts to restore the previous signed inputs and must refuse them without changing the new retained floor.

This case uses the real signed observer selection, publisher, proof and Status request paths with fixture identities, an exact-session grant and an in-process Owner epoch source. The deployed AuthHub, NetSec and service-manager configuration require separate verification.
