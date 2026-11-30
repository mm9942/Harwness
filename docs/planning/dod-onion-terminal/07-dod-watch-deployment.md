# DoD mobile owner — activation and limits (draft)

This is the committed source path, not a deployment or verified release.
See 05-verification.md for test evidence and remaining work.

## Explicit opt-in

- Install the existing DoD Sentinel system units and export layout on a
  disposable Linux test node first. Use the normal unprivileged Harw node
  account with explicit membership in harw-dod-readers (see deploy/sysusers.d
  and docs/setup/dod.md). Do not grant the raw spool, Warden socket, root,
  or additional Linux capabilities.
- Deploy matching v4-capable Sentinel, node server and rebuilt Android app.
  v1-v3 remain readable, but missing origin is not inferred for dispatch.
- The Onion server must be pinned and the device already enrolled. The
  node startup environment uses separate explicit grants:

```text
HARW_DOD_MOBILE_READ_GRANT="<tenant> <device> <node> <64-lowercase-hex-key-fingerprint>"
HARW_DOD_WATCH_OWNER=1
HARW_DOD_MOBILE_ANSWER_GRANT="<same exact admitted tenant/device/node/fingerprint>"
```

These are placeholders, not actual credentials. Omit the answer grant for
read-only inspection. The owner is disabled by default; enabling it without
the standard protected export layout refuses startup. Never widen the
export permissions to make a test pass. The server validates current
authenticated identity and revocation on reads and answers, and requires
the separate answer grant before making any change. Local Android device
authentication is a UI gate, not remotely attested Warden approval.

## Durable behavior

The unprivileged runtime holds an exclusive owner.lock within the
canonical Harw home / dod / watch-v1 directory. One owner per canonical
home is enforced; two separate homes/accounts are not a host-global lock.
state.v1 atomically stores dispatcher state, input cursor, question epoch,
bounded receipt retention (256; last 16 in mobile view), and the last
256 routing events. Each journal page is at most 64 events. Cursor loss
or owner epoch changes explicitly reset the view. The journal is a bounded
routing log, not a cryptographically signed complete audit chain.
Corrupt state refuses restore; do not delete it silently or share it
between different host identities.

Initial activation baselines existing retained history rather than
reopening historic questions; historical coverage gaps remain visible.
An initially missing pair of export files establishes an empty start
without claiming source health. The first subsequent real event can then
be admitted. Missing, stale, or unverified source is never represented as
healthy. Inbox source_current refers to a recent successful export read,
not proof that the Sentinel process or each sensor is live; consult the
independent health snapshot and timestamp for that distinction. A valid answer must match the persisted epoch, finding ID, digest
and revision. Exact same request retry returns a retained durable receipt;
the first valid answer wins. After receipt retention expires, do not
assume ambiguous historic operations succeeded. Mobile state is in-memory
and fenced by profile/device/connection generation; no offline send queue.

## Available and not yet available

The committed Android code displays sensors, findings, model-authored
verdicts, bounded dispatcher history, recent incident membership, operator
questions and durable receipts. The existing connection service issues
generic private notifications for new high findings, coverage loss,
questions and dispatcher starvation/gaps while connected. No security
evidence is placed in notification extras. Disconnect/revoke invalidates
the scope. There is no independent FCM delivery, token registration, or
delivery guarantee while disconnected. No real device testing yet.

Allow current / Treat as low skip the current dispatcher triage; Triage
normally may queue work. Neither changes original Sentinel evidence,
firewall policy, a signed label, or enforcement. The role-bound model
executor/terminal completion path is still open; a queued receipt is
not a completed verdict. Current incident membership is derived only
from retained Grouped events and does not assert an open/closed incident
inventory. The owner presently serves one admitted direct node, not
multi-node aggregation or a shared TUI answer adapter.

Do not deploy as production-ready before Rust, generated UniFFI, Android,
scope/revocation, crash/restart and disposable-node acceptance tests.
No Warden or Escalator permission is introduced by this activation path.
