# Receive a signed Internal Onion address change

The Linux build with `onion-internal-probe` provides an opt-in command for the enrolled Internal peer. Its only network operation is a ServiceHandshake control visit. The recipient checks a signed locator chain against one service, tenant, authority, policy revision and pair of transport keys. Existing work grants, Client routes, device membership and the business session stay under their original owners.

This guide describes the source implementation. Live cutover, crash injection and work continuity remain separate [acceptance exercises](../planning/pr180-persistent-uia/04e-onion-closeout.md#installed-internal-controller).

## Enroll from the independent trusted profile

Provision the local ServiceHandshake identity in AuthHub first. Acquire the controller's genesis locator, public transport key and dedicated locator authority public key through the trusted enrollment channel. The controller's files, the candidate and the recovery bundle cannot supply new trust.

Use an absolute, privately owned settings file. The following shape is illustrative. Substitute the actual values from enrollment. Fingerprints are arrays of 32 bytes as in [RouteScope](../../harw-protocol/src/onion_rollover.rs). Public keys use lowercase hexadecimal.

```json
{
  "version": 1,
  "scope": {
    "deployment": "<deployment>",
    "service": "<internal-service-id>",
    "plane": "internal",
    "node": "<controller-node>",
    "transport_fingerprint": ["<32 controller fingerprint bytes>"],
    "tenant": "<tenant>",
    "recipient_node": "<local-node>",
    "recipient_fingerprint": ["<32 local fingerprint bytes>"],
    "enrollment_revision": 1,
    "policy_revision": 1,
    "authority_id": "<locator-authority>",
    "authority_version": 1
  },
  "genesis": { "generation": 1, "locator": "<enrolled-v3-host>.onion:443" },
  "server_public_key_hex": "<controller transport key>",
  "recipient_public_key_hex": "<local transport key>",
  "authority_public_key_hex": "<locator verification key>",
  "journal_directory": "/srv/peer/pins",
  "checkpoint_directory": "/srv/peer-floor",
  "state_directory": "/srv/peer/tor-state",
  "cache_directory": "/srv/peer/tor-cache"
}
```

An [additional required peer](../guides/supervised-onion-rollover.md#additional-internal-peers) has its own exchange directory on the controller. It receives `agent-role-<scope commitment>.json` with the public role of this peer. Check every value independently before using it. Copy its `genesis_high_water` into the profile next to `genesis`. An absent value means the genesis generation.

Keep settings, journal, checkpoint, outbound state and cache in separate directories. Use private directories with mode 0700 and private regular files with mode 0600. Create the journal's parent and all the other directories beforehand. Provisioning exclusively creates the journal itself. Keep the independent checkpoint outside journal backups and their restore procedure. Separation on disk cannot protect against rolling back both stores together.

```sh
harw admin onion-internal-recipient --config "$PROFILE" provision
harw admin onion-internal-recipient --config "$PROFILE" status
```

The profile and enrolled local AuthHub identity must remain current. A replacement of the settings file invalidates an ongoing visit. The local status reports the active generation, reserved high-water and any open transition. It omits locators and keys.

## Stage, decide and confirm

1. Transfer the signed offer from the controller's private exchange directory to a private regular file on the recipient. Use an absolute path. The current controller file is `agent-onion-rollover-v1.json`.
2. Run the first two commands below. Ingest verifies the signed scope, lineage, generation, locator and live window. It retains the reservation in the journal and advances the independent checkpoint. Sync authenticates the existing service and the candidate. A stage request is bound to the exact candidate, nonce, publication and retained checkpoint. The original proof is recorded before delivery.
3. The controller makes its own decision. After a Commit, run sync again. The recipient can fetch the exact signed decision from its enrolled successor even when the predecessor is gone. An Abort consumes the generation. Transfer and ingest its signed decision or the full recovery export before trying another offer.
4. Check status and the controller's own receipt. A prepared recovery still requires a fresh challenge and the exact application readiness response on one authenticated successor publication. Only after committing locally, persisting the independent floor and reading both back does the recipient look up the exact ACK. An explicit miss permits one POST followed by a readback. A disconnected visit never reports a confirmed result.

```sh
harw admin onion-internal-recipient --config "$PROFILE" ingest "$OFFER"
harw admin onion-internal-recipient --config "$PROFILE" sync
harw admin onion-internal-recipient --config "$PROFILE" sync
harw admin onion-internal-recipient --config "$PROFILE" status
```

## Restart and catch-up

- After a lost reply repeat sync. An uncertain stage is read back using its original challenge. If the controller never received the request, wait for a signed decision or ask its owner to abort. A durable Commit can be confirmed after restart without reapplying a route.
- After an interrupted local write, run `reconcile` with the original profile, journal and independent checkpoint. Only an exact before or after image covered by the original write-ahead record can clear that marker. A verified journal ahead of the checkpoint can advance it. Missing independent custody, a divergent chain or an older image requires verified recovery of those original stores or re-enrollment.
- For an offline recipient, deliver the controller's complete private `agent-recovery-<scope commitment>.json` through an independent channel. The file is capped at 2 MiB. Recover checks the entire lineage against the existing journal, including Aborts and pending decisions. Sync authenticates only the last committed successor.

```sh
harw admin onion-internal-recipient --config "$PROFILE" reconcile
harw admin onion-internal-recipient --config "$PROFILE" recover "$SIGNED_HISTORY"
harw admin onion-internal-recipient --config "$PROFILE" sync
```

## Retention and compatibility

Client and Internal journals write hash-linked, private eight-record pages once the active tail reaches 16 decisions. Preserve all `signed-history-v1-*.json` pages with the original journal. Missing, changed, foreign or reordered pages fail the whole read. Every recovered transition still undergoes signature and lineage verification. Controller exports contain only the signed offers and decisions.

Earlier journals of up to 32 decisions remain readable. Up to that count, exports use the original JSON representation. Longer histories encode signatures in lowercase hexadecimal inside the same 2 MiB limit. Upgrade every recipient before passing 32 decisions. The bounded implementation retains 80 decisions including Aborts. Arrange trusted re-enrollment before reaching that ceiling. Editing out old rows or deleting checkpoints cannot extend a chain safely.
