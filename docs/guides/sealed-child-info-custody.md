# Preparing sealed ChildInfo delivery

This Linux procedure applies to an independently enrolled sender or recipient
built with `onion-internal-probe`. It prepares storage for the existing sealed
Worker completion route. Direct-only commissioned attempts use their own
signed live lease and registration. The encrypted broker has its own separate
mailbox key. No owner command here activates an attempt, sends a message,
reconciles an uncertain send or signs a receipt.

## Prepare a fresh grant

Keep the existing absolute Worker or receiving host configuration path
stable, even when replacing the signed credentials. The maintainer derives
the local approval history from that path and role. Use a private 0700
credential directory inside a separately owner-managed parent. Parent
directories must be owned and protected against other writers. The
configuration, sender transport public key, issuer public key and both signed
endpoint credentials must be single-link, owner-only files. Keep private
signing and decryption seeds under independent control. This procedure only
reads the configuration and the public materials. Set distinct absolute
non-nested paths for the journal and its independent checkpoint directory.
Keep their existing parents protected and writable by the custodian.

On the sending machine use the Worker configuration passed through `HARW_WORKER_CHILD_INFO_CONFIG`.
On the receiving machine use the grant selected by `HARW_SEALED_CHILD_INFO_CONFIG`.
Run the corresponding procedure at each end. Use separate confirmation
handles. Only the handle and configuration path belong on the command line.

```sh
harw admin child-info-journal --sender-config "$SENDER" provision
harw admin child-info-journal --sender-config "$SENDER" provision --confirm "$SENDER_APPROVAL"

harw admin child-info-journal --recipient-config "$RECIPIENT" provision
harw admin child-info-journal --recipient-config "$RECIPIENT" provision --confirm "$RECIPIENT_APPROVAL"
```

Before confirming, compare the issuer key fingerprint and version, both
credential digests, work context, owner epoch, policy and grant revisions,
validity and custody paths against the independent enrollment record. Use
the outer `confirm` value only after that review. The approver independently
trusts the issuer, including any deliberate issuer replacement. Credentials
must already carry valid signatures for the sealed purpose. Live mounts
independently verify them again, the actual pinned transport and the active
work lease. A locator change alone supplies no key authority.

Open and inspect retained storage without sending any traffic.

```sh
harw admin child-info-journal --sender-config "$SENDER" verify
harw admin child-info-journal --recipient-config "$RECIPIENT" verify
```

## Upgrade existing journals

Stop publication and hold both writers offline. Keep the latest independently
protected checkpoint and the existing journal together for reconciliation.
These commands validate the exact retained revision or its sole interrupted
successor. They preserve protocol ciphertext, committed state digests, message
identifiers, receipt signatures, retry state and sequence numbers. They do
not repair a missing or inconsistent minimum.

```sh
harw admin child-info-journal --recipient-config "$RECIPIENT" migrate
harw admin child-info-journal --recipient-config "$RECIPIENT" migrate --confirm "$MIGRATION"
harw admin child-info-journal --recipient-config "$RECIPIENT" verify
harw admin child-info-journal --recipient-config "$RECIPIENT" enroll
harw admin child-info-journal --recipient-config "$RECIPIENT" enroll --confirm "$APPROVAL"
```

Follow the same sequence with `--sender-config` on the Worker. A migration
approval binds the selected files, scoped grant and both storage paths.
Interrupted upgrades can resume only with the original content. The live
reader refuses raw records. Legacy copies elsewhere, including backups and
filesystem snapshots, remain the custodian's responsibility. The migration
can protect expired records. Enrollment for delivery requires a currently
valid signed pair. Keep uncertain outcomes unresolved until the existing
[receipt procedure](../planning/onion-dual-plane/09-rotation-integration.md#recover-one-direct-childinfo-receipt)
can establish the exact result. Never restart at sequence zero to recover
an existing grant.

## Withdraw or replace endpoint credentials

```sh
harw admin child-info-journal --sender-config "$SENDER" revoke
harw admin child-info-journal --sender-config "$SENDER" revoke --confirm "$WITHDRAWAL"
```

Withdraw independently at both ends. Revocation uses the protected history
at the exact selected path even if the old credential files are gone. A
changed history or independent head invalidates mounted handles. Restoring
old credentials alone does not reactivate them. After revocation, use newly
signed endpoint credentials and fresh signing and recipient keys at both
ends. A changed context requires its own separate authorized journals and
fresh approval. No archived version is selected automatically.

Approval history is bounded to 64 rows per configured role and path.
One final slot is reserved for withdrawal. A full history requires an
independent operator review before commissioning a replacement deployment.
Keep the encrypted history directory `.child-info-history-*` beside the
configuration and protect its independent `.child-info-floor-*` in the
parent directory. The private sibling `.harw-child-info-*.key` files hold
local custody keys for the individual state directories. Exclude keys and
independent floors from ordinary backups of the journal. Recover only to
the approved absolute paths. Never reset a missing key or choose a receipt
slot by modification time.

The sender's independent checkpoint needs only a scope commitment, revision
and state digest. Other retained journal records use separate local
XChaCha20-Poly1305 protection with a fresh random nonce per publication.
Storage encryption does not protect against a compromised local account,
complete rollback of all independently held state, or later disclosure of
a retained recipient key. The approved recipient processes plaintext before
recording the result under its own transcript policy. No interactive relay
tunnel or general encrypted file-transfer format is introduced here.
