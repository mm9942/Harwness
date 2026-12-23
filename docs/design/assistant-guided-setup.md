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

## Follow one plan for a goal

A setup plan orders the single steps for one goal and remembers which
receipts belong to it. It needs no model and approves nothing. Each profile
has at most one active plan.

```sh
harw --home HOME setup start --topology this-computer
harw --home HOME setup progress --text
harw --home HOME setup next
harw --home HOME setup plan --in-plan --step bootstrap
harw --home HOME setup resume --step bootstrap --confirm PLAN
harw --home HOME setup skip --step select-model
harw --home HOME setup unskip --step select-model
harw --home HOME setup cancel
```

`setup start` without `--topology` lists the choices with their commands and
changes nothing. Its state is `choose_start`.

| Topology | Required steps in order | Optional steps |
| --- | --- | --- |
| `this-computer` | `protect-home`, `bootstrap` | `select-model`, `select-uia`, `check-provider`, `trust-project`, `tools-mcp` |
| `this-computer-with-gateway` | as above, then `check-gateway` | as above, also `gateway-service` |
| `personal-assistant` | `protect-home`, `bootstrap`, `select-model`, `select-uia`, `check-gateway` | `check-provider`, `gateway-service`, `trust-project`, `tools-mcp` |
| `personal-assistant-with-devices` | as above, then `check-device` | as above, also `onion-identity`, `web-access`, `enroll-device`, `device-membership`, `provision-assistant`, `memory-space`, `handoff` |

If the assistant already runs on another server, this computer needs no plan. On
a Linux build with `onion`, `harw setup start --topology existing-server` returns
the state `existing_server` and the command `harw device join`. It creates no
plan and writes nothing. Without a plan, `setup next` names the same command as
`existing_server_command`, and the first start in a terminal offers it too. See
[Connect a computer as a client](../cli.md#connect-a-computer-as-a-client).

`setup start` creates at most an empty private home and the plan file.
`progress` and `next` read the plan, its receipts and the local state. They
contact no service, read no credential and write nothing. `next` names one
step and its command with placeholders for the identifiers. Output is JSON.
`progress --text` prints the same codes as a table.

When `check-device` is the next step, `next` also returns `commands`. These two
commands give a device the conversation:

```sh
harw uia configure-personal-model --device DEVICE --instance INSTANCE --provider-id PROVIDER --model-id MODEL
harw uia grant-personal --device DEVICE --instance INSTANCE --read-conversation --send-messages
```

Each shows a preview first. Repeat it with `--confirm TOKEN` from that preview.

Use `--in-plan` on `setup plan` only. The confirmation then belongs to the
plan and `resume` recognizes it. Preview, confirmation and effect approval
stay the same for every step. A step opens after its dependencies are
verified. A provider check must name the selected model. Steps without
`--in-plan` keep working and leave no receipt in the plan.

Only optional steps can be skipped. Steps that depend on a skipped step are
blocked with a reason until `unskip`. `cancel` stops new steps, including
those with a confirmation that was not used yet. It undoes nothing, keeps
every receipt and still allows an admitted step to be finished.

A step counts as verified through its receipt and a matching local state, or
because the target already has the desired state. If the state changes, the
step opens again with the reason `drift`. A change of the configuration also
reopens the provider and gateway checks. Device steps show receipt evidence
only (`receipt_only`), because the plan stores no instance or device ID.
They need the Linux Onion build and are `unsupported` elsewhere.

An `uncertain` step is never repeated in the same plan. `next` returns the
original confirmation. Repeat the original `resume` with it first. If the
outcome stays unknown, cancel the plan and start a new one. This is possible
for all steps that only read or can be observed locally. An interrupted
`bootstrap` or `handoff` must be reconciled first, or its receipt archived
by the operator. After an update of Harwness the plan is `stale` and admits
nothing. Cancel it and start again. Steps already in effect are recognized.

## Optional setup help before a UIA is chosen

If a default provider and model are configured but no UIA is selected, the
interactive start offers a help conversation. The default answer is No. The
helper reads a redacted local status and records proposals in memory. It
cannot save, approve or activate anything, and it ends when a UIA is chosen.
Every proposal still passes the normal preview and confirmation. The setup
without a model stays available.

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

The [plan file](../../harw-cli/src/setup_cmd/plan_store.rs) lies beside the
receipts and uses the same lock and atomic replacement. It holds the
topology, skipped steps and opaque receipt IDs, no identifiers, paths or
results. An admitted step is recorded there after its receipt and before its
effect. Progress is rebuilt from both after an interruption. A recorded
receipt that is missing or unreadable is shown as uncertain unless the
target is locally observed in the desired state.
A damaged plan file admits no planned step. The original `resume` can still
finish an existing receipt.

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
in the terminal, web client or
Android app, or use the SDK's `setup_with_proposal`.
The view shows whether this would
replace a selection, whether personal context would load on next start,
the expiration and a comparison key. Other enrolled devices retain their
ordinary historical view. The proposal grants no model or health access.

The setup carrier keeps its single `assistant.setup.v1` hello feature for
compatibility. It offers minor 6 for this comparison. The optional read requires
an ACK at that minor with both `assistant.setup.v1` and
`assistant.setup.proposal.v1`. Minor 7 adds the shared setup steps and requires
an ACK that also names `assistant.setup.steps.v1`. A historical peer receives
the original query without `include_proposal`. A refusal never triggers a retry.
Android hides the view on expiry, pause or a change of selection. There is no
mobile approval or profile write.

The steps are shared with the named device only, through `--share-steps` on
`--step handoff`, see
[Einrichtungsschritte teilen](../setup/personal-uia-chat.md#einrichtungsschritte-teilen)
(in German). A client may ask for a fresh check of a step that this computer can
check locally. The check only reads, and a result up to 5 seconds old is reused.
`check-provider`, `check-gateway`, `check-device`, `handoff`, `memory-space` and
`web-access` cannot be checked again this way.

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

### Prepared model, check and repair proposals

In a governed work session the assistant can prepare one more step for
the operator: a model switch, one provider check, one gateway check or one
of the repairs `protect-home`, `gateway-service`, `tools-mcp` and `web-access`.
A prepared proposal changes nothing. It is bound to the state that was checked
and expires after at most ten minutes. Each profile has at most one pending
proposal.

```sh
harw --home HOME setup proposals
harw --home HOME setup help-chat
harw --home HOME setup plan --step STEP --expect-proposal REFERENCE
```

`setup proposals` shows the pending proposal with its effects, its expiry
and the matching command. Its state is `none`, `pending`, `expired` or
`outdated`. `outdated` means that this computer has changed since.
`setup help-chat` checks the state and, if you agree, asks the setup helper,
which can only propose an assistant or its selection. It prepares at most one
proposal. A single installed UIA is proposed without asking a model. Without a
configured model the state is otherwise `no_model_route`, and `next` names
`harw onboard`. With an active UIA it is `uia_active`. The operator reviews the
new plan and approves it separately, as for the profile selection above.

To show the proposal on one enrolled device, share it through a handoff. This
needs a Linux build with `onion`:

```sh
harw --home HOME setup plan --step handoff --instance INSTANCE --device DEVICE \
  --source-receipt BOOTSTRAP --offer STEP --expect-proposal REFERENCE
```

Add `--provider PROVIDER --model-id MODEL` for `select-model` and
`check-provider`. `--offer` cannot be combined with `--definition` and does not
take `select-uia`, which is shared with `--definition` as above. `setup proposals`
prints this command as `share_command` where it applies.

The clients display such a proposal with its key and have no button to apply
it. The host sends these kinds only to a peer that acknowledged both
`assistant.setup.proposal.v1` and `assistant.setup.steps.v1`. Another peer
receives the profile selection or no proposal.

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
model catalog and installed UIA status. Without `--online-update-check` it
never contacts a remote service. It never resolves a provider credential,
repairs files or grants access.

`--extended` also checks, read-only, the gateway service, the local listener,
known updates, access that ends soon, the onion identity, changes since the
approved configuration and open setup steps. A check that cannot be read is
reported as unknown, not as passed. For updates it uses the result of the last
update check. `--online-update-check` needs `--extended` and sends one request
without credentials per run.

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
