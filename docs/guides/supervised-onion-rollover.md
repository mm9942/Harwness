# Supervising a signed Onion address change

A gateway operator can schedule one generation of one service and review the
actual cutover separately. Keep the current publication and its journal
intact throughout the change. Plan for the old address to stop serving at
the signed deadline, even when a recipient is unavailable.

## Set up the publisher

For a new deployment, [provision separate Client and Internal signing
keys](onion-locator-authorities.md) before enrolling recipients. Keep an
existing deployment's authority and verify its pin against the enrollment.

Follow [the controller setup](../planning/onion-dual-plane/09-rotation-integration.md)
for the selected plane. On Linux the Client controller uses
`HARW_ONION_ROLLOVER_CONFIG` and the `onion` feature. The Internal probe uses
`HARW_INTERNAL_PROBE_CONFIG` and `HARW_AGENT_INTERNAL_ROLLOVER_CONFIG` with
`onion-internal-probe`. Each has a separate registry, transport pin, locator
authority, journal and independently retained checkpoint. Keep the private
signer outside the journal. Both controllers share the process publication
and circuit limits.

For a new generation, create three empty, disjoint directories owned by the
service account with mode `0700`. Keep them outside all current publications,
exports, journals, exchanges and key directories. Add this member to the
private JSON controller configuration, replacing the example paths and
generation with the reviewed inventory.

```json
{
  "operator": {
    "directory": "/srv/harw/client-control",
    "generation": 2,
    "state": "/srv/harw/client-g2-state",
    "cache": "/srv/harw/client-g2-cache",
    "nickname": "client-g2",
    "offer_lifetime_ms": 1800000,
    "drain_ms": 300000
  }
}
```

Keep the existing active publication in the inventory. Omit the Client
`proposal` or the Internal `candidate` and `commit`. Retain the required
top-level Internal `offer_lifetime_ms`. Set the supervised lifetime in the
operator block. Offer lifetime is positive and bounded by 72 hours. The
drain interval may be zero and has the same upper bound. Use the next unused
generation, including after an aborted reservation. The nickname accepts
one to 64 lowercase ASCII letters, digits or hyphens.

Review the [Client recipient inventory](managed-client-recipients.md) or
the [Internal recipient](../setup/onion-internal-recipient.md) separately.
The control directory is private local write authority. Never export it to
an enrolled phone, peer, browser or model.

## Additional Internal peers

An Internal service can require up to three peers besides its first
recipient. List each one in the probe configuration, where it also needs an
entry in `peers` and a matching `peer_registry_digest`.

```toml
[[rollover_probe_policy.additional]]
recipient = "second-peer"
enrollment_revision = 1
policy_revision = 1
```

Add one entry per peer to `recipients` in the controller JSON, in the same
order. Each has its own `scope`, `recipient_public_key_hex`,
`authority_public_key_hex`, `authority_directory`, `journal_directory` and
`exchange_directory`. Every directory is private and separate from all others.

- **Add:** stop the controller and set `"provision": true` for the new peer
  only. After the start, replace it with `retained_checkpoint`, the 32 bytes
  of the checkpoint that the controller logged for this peer. The start
  refuses a peer that cannot mount the current generation before it writes
  anything. A peer can also join after rotations and aborted attempts, at the
  exported `genesis` and `genesis_high_water`. Check both values on the peer
  independently. Update harw on that peer first: an older version refuses a
  role above generation one and would block the quorum.
- **Rotate:** every required peer must stage within the same two minutes and
  keep its channel live until the decision. The old address stays until every
  peer has confirmed, unless you choose `retire`.
- **Remove:** stop the controller and delete the entry from both files. At
  least one additional peer has to remain.

Enrolled peers that the policy does not list get no offer and lose the old
address at the cutover.

`status` lists every required peer under `recipients` with an opaque label.
On the Internal plane the state is `not_observed`, `staged` or `committed`.
`not_observed` does not mean offline, because this plane only sees stages and
confirmations. `null` means unknown. The review of `commit` is bound to this
list of peers.

## Review and schedule

Start the gateway with this configuration. Run the following in Bash as the
service account. Replace the service with the exact enrolled service name.
For the Internal controller select `--plane internal` and its own directory.

```bash
control=(harw admin onion-rollover --plane client --service harw-session
         --directory /srv/harw/client-control)
"${control[@]}" preview
"${control[@]}" status
"${control[@]}" prepare
"${control[@]}" prepare --confirm "$PREPARE_REVIEW"
```

For every modifying operation, run once without `--confirm`. Review the
reported plane, service, generation, phase, quorum, times, plan digest and
checkpoint. Supply the returned `review` only to that same call. Repeat the
review if state changes or the controller restarts. `request_saved` reports
the local request. Read `status` again to observe the signed outcome and
retain the new checkpoint independently. Treat offline status as historical.

A scheduled `prepare --not-before-ms "$START"` uses Unix milliseconds up to
72 hours ahead. Repeat the exact timestamp on confirmation. The controller
waits for the shared capacity slot before generating the candidate identity.
It reserves the generation durably before publication and checks that a
fresh isolated dial reaches this launch before releasing the signed offer.
A successful probe gives no business session or operator privileges.

## Stage, decide and retire

1. Check for `offered`. Verify the planned generation, required recipients
   and offer expiry. On the Internal plane, review and confirm `commit`
   before asking the recipient to synchronize. This authorizes a conditional
   change only. The authenticated stage connection has a 15 second budget.
   The controller must decide while the original channel is still open.
2. Ask the independently provisioned recipients to stage using the pinned
   transport and service. On the Client plane, review `staged`, `required`,
   offer expiry and `primary_stage_until_ms`, then review and confirm
   `commit`. The signed change on either plane requires every current
   staging proof, local consent and current service policy at commit.
   Paused, expired or disconnected attempts cannot advance the journal.
3. Check `generation` and `drain_until_ms`. Retain the signed decision and
   the recipient floors independently. Confirm each durable receipt. The
   previous address drains only to its deadline. Missing acknowledgments
   can leave the controller in `awaiting_retirement`.
4. Investigate missing receipts before using `retire`. This explicit choice
   accepts that some recipients will require recovery. It takes effect no
   earlier than the signed deadline. Verify `retired` and the active
   generation before preparing another deployment. The old private key can
   then be [archived or deleted](managed-onion-backups.md#archive-or-delete-a-retired-key).

`status` shows `pending_exports` while a signed file could not be written.
The controller keeps retrying and never repeats the commit.

`pause` blocks further preparation or commit and clears pending commit
consent. `resume` can resume the same attempt within its original windows.
Neither extends the signed times. Use `abort` before commit to abandon an
attempt. A signed commit is final. Recover a lost decision from the signed
history with the independently held floor. Preserve uncertain or interrupted
writes for reconciliation. Never manufacture a fresh genesis from an older
backup. For a subsequent plan include the committed publication and its
matching key storage in the active inventory.

`emergency-stop` withdraws the service and records retirement of its
authority for this deployment. Verify shutdown and retain the withdrawal
record. Recovery requires independent re-enrollment. Keep fixed identity
[backup and restore](fixed-onion-backups.md) separate from
[managed generation recovery](managed-onion-backups.md).
