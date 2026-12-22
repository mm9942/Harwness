# Reviewed setup without a model

This describes the [local setup command](../../harw-cli/src/setup_cmd.rs)
in the integrated source. Release and device acceptance is pending.
The operator can inspect an uninitialized home, bootstrap a local profile,
review a configuration change and verify a receipt without a running
assistant or inference provider.

## Start with a read-only plan

```sh
harw --home HOME setup status
harw --home HOME setup plan
harw --home HOME setup resume --confirm PLAN
harw --home HOME setup verify --receipt RECEIPT
```

Substitute the same home in each command. `setup plan` defaults to
`--step bootstrap`. Inspect its JSON review, including the target, active
profile, platform, expected change and expiry. It creates no files and
performs no endpoint probes. Copy the exact `confirm` field into `PLAN`
and keep the opaque `receipt_id` as `RECEIPT`. The plan lasts ten minutes.
Bootstrap creates a private local installation with provider selection
left open. The operator can proceed through the existing `harw onboard`
workflow or stop with no model configured.

For a sensitive step, the first resume produces
`state = awaiting_effect_approval`. Read the second review. If the operation
and target are still intended, repeat the same resume command with
`--approve-effect EFFECT` using the returned value. This second approval
expires within 90 seconds and remains bounded by the plan. For an existing
device the first confirmation permits a local device proof lookup.
The effect is checked against that exact proof before applying it.

```sh
harw --home HOME setup plan --step check-provider --provider PROVIDER --model-id MODEL
harw --home HOME setup resume --step check-provider --provider PROVIDER --model-id MODEL --confirm PLAN
harw --home HOME setup resume --step check-provider --provider PROVIDER --model-id MODEL --confirm PLAN --approve-effect EFFECT
harw --home HOME setup verify --step check-provider --provider PROVIDER --model-id MODEL --receipt RECEIPT
```

Use the same step and identifiers in the plan, resume and verify commands.
Supply credentials only through the supported provider enrollment and
secret storage interfaces. Identifiers, confirmation values and receipt
IDs are the only inputs needed here.

## What each step establishes

| Step and additional options | Evidence and scope |
| --- | --- |
| `bootstrap` | Read back private installation files, storage and local configuration. Recovery of a partially initialized home uses its original intent. |
| `protect-home` | Restrict the owner's home directory to mode 0700. This leaves its contents and their individual permissions unchanged. |
| `select-model --provider PROVIDER --model-id MODEL` | Validate an enabled provider and its local catalog entry, then change only the reviewed profile defaults for the next start. |
| `select-uia --definition DEFINITION` | Select a named, installed UIA definition for the next start. It creates no personal instance and enrolls no devices. |
| `restore-selection --source-receipt ORIGINAL` | Restore the reviewed profile fields against an intact original selection receipt and the current expected state. Later independent edits take precedence. |
| `check-provider --provider PROVIDER --model-id MODEL` | Query the reviewed model list. Results distinguish a listed or missing model, incomplete catalog, rejected or unavailable credential, incompatible response and unreachable endpoint. A listing says nothing about inference success. |
| `check-gateway` | Verify a local Unix session socket with a capability-free hello. Remote reachability and client attachment need separate evidence. |
| `check-device --instance INSTANCE --device DEVICE` | Verify the existing coordinator, owner membership and current send grant. Requires the supported Linux Onion build. |
| `handoff --instance INSTANCE --device DEVICE --source-receipt BOOTSTRAP` | Save an independently confirmed bootstrap receipt as a scoped setup note in the enrolled notebook. |

The [provider probe](../../harw-cli/src/setup_cmd/probe.rs) uses supported
OpenAI Chat, Responses, Ollama or Anthropic model list routes, a ten-second
timeout and a 1 MiB body limit. It resolves the reviewed credential for this
operation and sends no conversation. Routes requiring extra headers,
origin-specific policy or unsupported credentials must use their native
provider checks. The gateway probe authenticates the socket path and file
identity locally and requests no session data. Neither probe starts a
service or changes a selection.

## Recovery and evidence

The [journal](../../harw-cli/src/setup_cmd/journal.rs) records the exact
intent before the reviewed effect. Its private receipts contain bound
digests and typed outcomes. Verification requires the original target,
profile, step and identifiers. It checks local drift where possible.
Remote observations retain their original time. A successful old probe
does not establish present connectivity.

Repeating a completed resume reads the existing receipt. An interrupted
local change can be reconciled by reading the target. An expired,
interrupted bootstrap requires a fresh review before finishing the same
image. An interrupted handoff needs a new, read-only device approval to
look up the exact note. Unknown endpoint outcomes remain uncertain.
Inspect the original receipt before requesting a fresh probe.

## Optional handoff and health observations

Use [the enrolled notebook](personal-uia-workbench.md) for the exact owner
device. An approved handoff publishes the bootstrap reference once.
A separately confirmed local `setup-health` schedule can inspect its
configuration later.

### Continue in the selected UIA

To propose this exact installed UIA as the local profile default, include
`--definition` in the handoff. Use a verified bootstrap receipt or, for
this proposal only, a verified `protect-home` receipt for the same home.
Both require a fresh local bootstrap check. The installed definition ID
and snapshot must match the active Personal UIA.

```sh
harw --home HOME setup plan --step handoff --instance INSTANCE \
  --device DEVICE --source-receipt RECEIPT --definition DEFINITION
```

Inspect the local selection preview and the fields approved for sharing.
Use the two local handoff confirmations with these same arguments. This
stores a comparison in the encrypted notebook and leaves the profile
unchanged. In the named UIA, open Setup on that same enrolled owner device
in the terminal or Android app, or use the SDK's `setup_with_proposal`.
The view shows whether this would
replace a selection, whether personal context would load on next start,
the expiration and a comparison key. Other enrolled devices retain their
ordinary historical view. The proposal grants no model or health access.

The setup carrier keeps its single `assistant.setup.v1` hello feature for
compatibility. Only this carrier offers minor 6. The optional read requires
an ACK at that minor with both `assistant.setup.v1` and
`assistant.setup.proposal.v1`. A historical peer receives the original query
without `include_proposal`. A refusal never triggers a retry. Android hides
the view on expiry, pause or a change of selection. There is no mobile
approval or profile write.

Before the ten-minute handoff plan deadline the local operator can compare
the proposal against the live profile and review a new plan.

```sh
harw --home HOME setup plan --step select-uia --definition DEFINITION --expect-proposal REFERENCE
harw --home HOME setup resume --step select-uia --definition DEFINITION --expect-proposal REFERENCE --confirm PLAN
harw --home HOME setup resume --step select-uia --definition DEFINITION --expect-proposal REFERENCE --confirm PLAN --approve-effect EFFECT
```

Use the fresh local plan token only after reviewing the comparison. Review
the effect separately before using its approval. A changed target, changed
configuration, changed definition or expired reference requires a new
review. The UIA has no apply command. Its key is a comparison value and
cannot substitute for either approval.

### Schedule separate observations

Health schedules still require the original bootstrap receipt. A home
protection receipt only supports the separately reviewed proposal.

```sh
harw uia notebook --device DEVICE --instance INSTANCE setup-health \
  --id local-health --note setup-BOOTSTRAP --revision 1 --source-receipt BOOTSTRAP \
  --due-at DUE --expires-at END --every-seconds 86400 --max-runs 7 --notify-changes
```

The interval is one hour to 90 days and the count is 2 to 32. The health
check reads local configuration, auth file permissions, storage, local
model catalog and installed UIA status. It never resolves a provider
credential, contacts a remote service, repairs files or grants access.
A device using `assistant.setup.get` can see the approved handoff time and
the most recent applicable observation for its enrollment. A failed
latest run cannot expose an older pass as current health. The projection
excludes note contents, endpoint names, credentials and receipt IDs.

The [setup command tests](../../harw-cli/src/setup_cmd/flow/tests.rs) and
[handoff fixtures](../../harw-cli/src/personal_uia_workbench/setup_route.rs)
cover bootstrap, explicit review, drift, endpoint changes and readback.
Run these and the platform and transport checks on the final revision.
Administrative enrollment, service installation, privileged diagnostics,
software updates and defense configuration keep their independent operator
and installer workflows.
