# DoD mobile owner — activation and limits (draft)

This draft describes the source implementation. Deployment and release
verification remain pending. See [verification](05-verification.md) for
test evidence and remaining work.

## Explicit opt-in

- Install the existing DoD Sentinel system units and export layout on a
  disposable Linux test node first. Use the normal unprivileged Harw node
  account with explicit membership in harw-dod-readers (see deploy/sysusers.d
  and docs/setup/dod.md). Do not grant the raw spool, Warden socket, root,
  or additional Linux capabilities.
- Deploy matching v4-capable Sentinel, node server and rebuilt Android app.
  v1-v3 remain readable, but missing origin is not inferred for dispatch.
- The gateway runs as a dedicated non-root service account distinct from
  Sentinel. The system administrator provisions `/var/lib/harw-dod-watch`
  as a root-owned, protected directory and its `owner` child as a private
  directory writable only by that gateway account. The gateway holds
  `owner/watch-v1/owner.lock` independently of its Harw home or profile.
- Opt in through the trusted local Harw home or profile configuration.
  The owner can run without an Onion listener. Automatic triage requires an
  explicit model route. Without one it emits deterministic notices.

```toml
[dod.dispatch]
owner = true

[dod.watch]
mode = "triage"
```

- A phone attaches through an already enrolled, pinned Onion server. The
  server environment uses separate explicit grants:

```text
HARW_DOD_MOBILE_READ_GRANT="<tenant> <device> <node> <64-lowercase-hex-key-fingerprint>"
HARW_DOD_MOBILE_ANSWER_GRANT="<same exact admitted tenant/device/node/fingerprint>"
```

These are placeholders, not actual credentials. Omit the answer grant for
read-only inspection. The owner is disabled by default; enabling it without
the standard protected export layout refuses owner startup. Never widen the
export permissions to make a test pass. The server validates current
authenticated identity and revocation on reads and answers, and requires
the separate answer grant to resolve a question. Local Android device
authentication is a UI gate, not remotely attested Warden approval.

## Local service evidence

On an explicitly enabled local read mount, `harw dod inbox` requests
`dod_local_bindings_v1` on the kernel-authenticated Unix socket. The
gateway may display a temporary alias for a verified device, session,
terminal generation or started work item. Aliases change when the local
mount is recreated. They cannot select a target or authorize an answer.
JSON includes the full labels. Short labels in the terminal are for display.

The host correlates only authenticated activity in its own tenant with an
exact cgroup identity from the trusted launcher. A match refers to the latest
eligible visible finding in the current export. It requires the same boot,
absolute cgroup path and kernel ID, fresh health, stable evidence, a live
cgroup and a current owner cursor. Ambiguous identities, missing evidence,
old launchers and incomplete coverage leave the association unknown.
A shared cgroup does not identify which instruction caused a finding.

The volatile window holds at most 64 service events and reports loss. It
contains no terminal data, command lines or raw identity values. The host
keeps bindings out of ordinary, remote, assignment and model projections.
The independent [listener baseline](09-listener-baseline.md) describes the
reviewed socket inventory. It cannot identify a device or authorize traffic.

## Tool-free advisory and read-only triage

The usual PL-100 triage worker has six read-only tools over its bounded
snapshot. To run a narrower classifier on a Linux Onion dispatcher, set
`HARW_DOD_ADVISORY_MODEL` to the exact `provider/model` declared in
`dod.triage.model`. Configure the protected dispatcher owner, triage mode,
provider egress and an explicit `HARW_DOD_MOBILE_READ_GRANT` for one current
pinned Owner device. An answer grant is unnecessary. The gateway rejects a
mismatched route and a stale or ambiguous enrollment. A gateway connected
to a separate owner cannot configure that owner's model.

Advisory sends the finding ID, evidence digest, rule, severity and status
markers to the selected provider. It offers no tools or raw snapshot. The
worker admits one request at a time with a twelve-second deadline and at
most 1,024 output tokens. It rechecks admission before transport and again
before recording the classification. Tool calls, executable suggestions,
unexpected fields and stale evidence are rejected. Both modes use the same
owner queue, durable cursor and verdict store. A classification has no
authority to approve a defense.

## Optional background wake notifications (M6)

Use a dedicated non-root gateway with the local dispatcher described under
[Explicit opt-in](#explicit-opt-in). The installed Owner profile connects
its root gateway to a separate service through `HARW_DOD_OWNER_CONFIG`.
That profile retains direct notifications over the pinned connection and
skips FCM registration even if the wake variables are set. Keep the existing
Owner socket permissions and relay account restrictions.

Leave all three wake variables unset for direct-only DoD notifications.
Enabling Firebase Cloud Messaging (FCM) permits Google traffic outside Tor.
Google receives the target token, project, timing and a random wake hint.
The message carries no evidence or approval. The pinned connection remains
the source for the inbox and all decisions.

### Operator setup

1. Follow the [isolated relay instructions](../../../mobile/dod-relay/README.md)
   for the existing Firebase project. Use a dedicated DoD service account
   and the systemd socket at `/run/harw-dod-relay/wake.sock`. Keep the update
   publisher's credentials and topic separate.
2. Create an empty, private directory owned by the gateway service with mode
   0700 at the path below. Keep it outside the workspace, Harw home, profiles
   and launcher state. It holds the encrypted registration and its key.
   Never export, back up or restore this directory.
3. Configure all three variables together in the gateway service environment
   and restart the gateway. Copy the exact `HARW_DOD_MOBILE_READ_GRANT` for
   one enrolled, pinned Owner device. For the revision, generate 32 fresh
   random bytes and encode them as 64 lowercase hexadecimal characters.

```text
HARW_DOD_MOBILE_WAKE_GRANT="<tenant> <device> <node> <64-lowercase-hex-key-fingerprint>"
HARW_DOD_MOBILE_WAKE_DIRECTORY=/var/lib/harw-dod-relay-registration
HARW_DOD_MOBILE_WAKE_REVISION="<fresh 64 lowercase hex characters>"
```

To disable, remove all three variables, restart the gateway and disable the
relay. Rotate the revision every time you re-enable this path.

- A permanent consent survives a gateway restart.
- A changed revision, a lost Owner role, a revoked or reissued membership or a
  changed device key ends it and requires fresh phone consent.
- A 24-hour consent of an older app also ends with every gateway restart and
  every foreign change of the registry, membership or pin file.
- Removing the variables stops sending, but the encrypted registration stays in
  its directory. Re-enabling with the same revision resumes it.

### On the phone

Connect to the pinned node over managed Onion, allow Android notifications
and open **DoD → Notifications for this node**. Switch on **Background
reminders via Google (FCM)**, verify the node and tap **Enable for this
phone**. Consent stays until it is withdrawn on the phone or at the node.
The phone and the gateway renew the registration without a question.

- An older app or gateway keeps the 24-hour consent. It needs one new
  confirmation after the update.
- A manual disconnect only pauses the reminders on the phone.
- An offline withdrawal silences the phone at once and is delivered at the next
  connection. Until then the gateway may still send.
- The phone holds one consent, for the selected node. Selecting another node
  ends it. If the old node cannot be reached at that moment, its registration
  stays until you select that node again and open its settings, Google rejects
  the token or the operator changes the revision.

The gateway polls every 30 seconds. Its first current snapshot establishes
a silent baseline. Later [eligible changes](../../../harw-cli/src/session_serve_remote/dod_wake/signal.rs)
can trigger one combined wake, with at least 30 seconds between attempts
and no replay of missed wakes.
Delivery can be delayed, duplicated or lost. Unlock and reconnect to check
the inbox. Without Play Services, notification permission or a working
relay, use the direct connection.

## Durable behavior

The gateway atomically stores dispatcher state, an ingress cursor, a
separate terminal cursor, source identity, question epoch, up to 256 answer
receipts and the latest 256 routing events. Each journal page contains at
most 64 events. A separate terminal suffix reports exact finding and
verdict references. A grouped position refers to its representative.
The model never authorizes enforcement. Within the independent verdict
chain, an owner attempt identifier reconciles an append interrupted before
checkpoint completion.

A previous gateway with a canonical-home owner must be stopped before
migration. The new gateway takes that home's legacy lease and preserves the
old epoch, receipt and journal when the retained verified export can bind its
cursor and open questions to this installation. The migration records a gap
for historical terminal coverage. The legacy checkpoint remains in place.
Corrupt or foreign state and ambiguous migration refuse automatic work.

Initial activation baselines existing retained history rather than
reopening historic questions; historical coverage gaps remain visible.
An initially missing pair of export files establishes an empty start
without claiming source health. The first subsequent real event can then
be admitted. Missing, stale, or unverified source is never represented as
healthy. Inbox `source_current` requires a recent verified export read and
health report. Consult individual sensor rows for coverage and degradation. A valid answer must match the persisted epoch, finding ID, digest
and revision. Exact same request retry returns a retained durable receipt;
the first valid answer wins. After receipt retention expires, do not
assume ambiguous historic operations succeeded. Mobile views are fenced by
profile, device and connection generation. Android stores wake consent
separately from these views. There is no offline answer queue.

## Available and not yet available

The committed Android code displays sensors, findings, model-authored
verdicts, bounded dispatcher history, recent incident membership, operator
questions and durable receipts. The existing connection service issues
generic private notifications for new high findings, coverage loss,
questions and dispatcher starvation/gaps while connected. No security
evidence is placed in notification extras. Disconnect or revocation
invalidates the connected scope. The optional relay and phone delivery
still need deployment and real-device acceptance.

Allow current / Treat as low skip the current dispatcher triage; Triage
normally may queue work. Neither changes original Sentinel evidence,
firewall policy, a signed label, or enforcement. The role-bound model executor
publishes separate terminal dispositions. A queued receipt represents an
accepted routing answer. Current incident membership is derived only
from retained Grouped events and does not assert an open/closed incident
inventory. The owner presently serves one admitted direct node, not
multi-node aggregation or a shared TUI answer adapter.

Do not deploy as production-ready before Rust, generated UniFFI, Android,
scope/revocation, crash/restart and disposable-node acceptance tests.
No Warden or Escalator permission is introduced by this activation path.
