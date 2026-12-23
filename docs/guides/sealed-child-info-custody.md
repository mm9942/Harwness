# Preparing sealed ChildInfo delivery

This Linux procedure applies to an independently enrolled sender or recipient
built with `onion-internal-probe`. It prepares storage for the existing sealed
Worker completion route. Direct-only commissioned attempts use their own
signed live lease and registration. The encrypted broker has its own separate
mailbox key. No owner command here activates an attempt, sends a message,
reconciles an uncertain send or signs a receipt. The issuing command below
signs endpoint credentials and nothing else.

## Issue endpoint keys and credentials

`harw admin endpoint-credentials` works offline and only for the internal
plane. Run it as the owner on a trusted machine. Every directory it writes to
must be private (0700) and owned by you, and each destination must not exist
yet. Without `--confirm` a call only prints a review and creates nothing.

Create the issuer once per deployment and tenant.

```sh
harw admin endpoint-credentials issuer --directory "$ISSUER_DIR" --issuer "$ISSUER" \
  --issuer-version 1 --deployment "$DEPLOYMENT" --tenant "$TENANT"
```

Repeat the same call with `--confirm` and the printed `confirm` value. The
directory then holds `issuer.seed`, `issuer.pub` and `issuer.json`. Keep it
offline and never copy it to a sending or receiving machine. Whoever holds
`issuer.seed` can issue credentials for this deployment and tenant.

Describe one pair of endpoints in a private file (0600, in a 0700
directory). It holds public facts only. A field that is not listed here is
refused.

```toml
purposes = ["sealed-control"]   # or "direct", or both
owner_epoch = 7
policy_revision = 1
valid_from_ms = 1767225600000
valid_until_ms = 1767312000000

[sender]
session = "<child session>"
node = "<sending node>"
transport_key = "<64 hex digits, fingerprint of the node's transport key>"
signing_version = 1
recipient_version = 1
revision = 1
serial = 101
role = { kind = "runtime", instance = "<instance>", work_id = "<work>", attempt = 1 }

[recipient]
session = "<parent session>"
node = "<receiving node>"
transport_key = "<64 hex digits>"
signing_version = 1
recipient_version = 1
revision = 1
serial = 102
role = { kind = "owner" }
```

The sender must be a runtime. Sessions, nodes, transport keys and serials of
both endpoints must differ. A credential is valid for at most seven days.
Never reuse a serial with the same issuer. The command knows no serials from
earlier runs, so keep your own record.

```sh
harw admin endpoint-credentials pair --issuer-directory "$ISSUER_DIR" \
  --directory "$PAIR_DIR" --request "$REQUEST"
```

Review the printed issuer key, versions, serials and validity, then repeat
the call with `--confirm`. The value covers the exact request, the issuer and
the destination. Any change requires a new review. The published result names
the digests of both credentials and of all public keys. Use the credential
digests in the grants.

Each run creates four independent private keys and two directories:

- `sender/` for the sending machine: `issuer.pub`, `sender.credential`,
  `recipient.credential`, `sender-signing.seed`, `sender-encryption.seed`
- `recipient/` for the receiving machine: `issuer.pub`, `sender.credential`,
  `recipient.credential`, `recipient-signing.seed`,
  `recipient-encryption.seed`

Move each directory only to its own machine, keep the modes 0700 and 0600,
and do not leave the seeds of one side on the other. The transport public
keys, among them `sender-transport.pub` and `route-transport.pub`, come from
the node enrollment. This command does not create them.

A run that stops early leaves a directory named `.harw-endpoint-pending-`
followed by a digest beside the destination. The command never reuses or
deletes it. Review it, choose a new destination and issue fresh keys. If the
command reports that the result was published but not confirmed, inspect the
destination first. Do not delete it and do not issue it again unseen.

Issued files grant nothing on their own. `child-info-journal provision` below
still requires its own approval at each end.

## Separate key purposes and keys held by the AuthHub

| Purpose | AuthHub namespace | Use |
| --- | --- | --- |
| Endpoint credential issuer | `harw.endpoint-credential-issuer.<scope digest>` | signs endpoint credentials |
| Sealed message signing | `harw.sealed-message-signing` | signs sealed messages and their receipts |
| Sealed message recipient | `harw.sealed-message-recipient` | reserved for opening sealed messages |

The AuthHub refuses every operation on these three purposes by default, even
if a peer has a grant for the namespace. To enable one, first complete the
policy review and the review of the trusted computing base. Then record the
digests of both in the hub configuration.

```toml
[endpoint_key_review]
policy_review = "<64 lowercase hex digits>"
tcb_review = "<64 lowercase hex digits>"
purposes = ["sealed-message-signing"]
```

The hub checks that both digests are present and differ. It cannot check the
reviews themselves. An enabled issuer or message key signs only the fixed
inputs of its own purpose. The caller also still needs an ordinary grant.

A sender or recipient on the sealed route can then use one exact message
signing key from the AuthHub in place of its signing seed file.

```toml
signing_key = { purpose = "sealed-message-signing", key = "<key name>", version = 1, public_key = "<64 hex digits>" }
```

Place the line before the first table of the configuration. The Worker uses
the `[infrastructure]` section it already has. The recipient configuration
needs its own `[infrastructure]` section with `auth_socket`, and accepts that
section only together with `signing_key`. The version must equal the signing
version in the grant, and `public_key` is the digest of the exact public key
in the signed credential. The `pair` command always creates its own signing
keys, so the credential for an AuthHub key must be issued separately.

- The version is mandatory. There is no form that selects the latest key.
- If the key is missing, disabled, different or unreachable, the mount fails.
  Nothing falls back to a seed file or to another version.
- A signing seed file beside the configuration is refused together with
  `signing_key`. Remove the file deliberately after review.
- The reference works on the sealed route only. A configuration with
  `channels` still needs the seed file, because direct endpoint proofs are
  not a fixed input of the hub policy.
- Decryption still reads `recipient-encryption.seed`. The AuthHub opens only
  its own envelope format and cannot open existing sealed messages, so there
  is no reference form for the recipient key.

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

`verify` also prints a `queue` object with counts and times only: queued
messages and bytes, oldest expiry, delivery and receipt lag, uncertain and
expired deliveries, retries and refusals. `null` means unknown or not
applicable, never zero. A recipient counts only the rejections its ledger
still retains, not messages that an intake limit refused earlier.

On the machine that runs the internal mailboxes, in a build with
`onion-child-info-broker`, use the broker configuration.

```sh
harw admin child-info-journal --broker-config "$BROKER" verify
```

It reads beside the running gateway, changes nothing and names mailboxes only
by their position in the configuration. `storage: incomplete` means that at
least one mailbox could not be read. Refusals and retries can lag by about
ten seconds, and counts not yet written are lost when the gateway stops.
Every other operation is refused with `--broker-config`.

Each `[[mailboxes]]` entry may set `tenant` to an owner-chosen, non-zero
64-digit hex digest. Mailboxes with the same value share one intake budget.
All mailboxes without a value share one common budget.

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

### Replace only the recipient key

This is a normal replacement, without a revocation, of the recipient
encryption key for the same work and attempt. It works on the broker route
only, in a build with `onion-child-info-broker`, and is configured in the file
of the receiving host (`HARW_SEALED_CHILD_INFO_CONFIG`).

These stay the same: issuer and issuer version, policy revision, work and
attempt, the sessions, nodes and transport keys of sender and recipient, and
the recipient signing key and its version. The owner epoch and the grant
revision must not go back. Under the same grant revision, the owner epoch and
the sender credential must also be identical and the validity must not be
longer.

These must be new: the recipient encryption key with a higher
`recipient_version`, the recipient credential with a higher enrollment revision
and a serial never used before, `context_id`, journal, `checkpoint_floor` and
broker mailbox. The path of the host configuration stays the same.

**Limit:** harw has no command yet that issues such a credential.
`harw admin endpoint-credentials pair` always creates new signing and
encryption keys for both sides. A set from `pair` is therefore not a
recipient-key replacement, and the old key gets no grace. The issuer has to sign
the new recipient credential for the retained signing key outside this command.

**Limit:** every start of the receiving gateway raises its owner epoch, and the
grant is mounted only at a start. A replacement that keeps the grant revision
and the owner epoch is therefore accepted by the approval history but refused by
the restarted gateway, whose session listener then does not start. With the
current program a replacement can only be mounted together with a new lease of
the same attempt:

- `owner_epoch` in the grant and in both credentials is the epoch that the
  receiving gateway will have after the restart in step 6, one higher than its
  current one.
- The issuer also signs a new sender credential, with a higher enrollment
  revision and a serial never used before, outside this command.
- `grant_revision` is the lease epoch of the new lease and `lease_commitment`
  belongs to that lease, in both configurations.

A lease keeps the attempt number only if the job was paused or blocked and then
claimed again. A reclaim or a retry counts a new attempt, which is not a
replacement for the same attempt.

1. Before you overwrite them, copy the old `sender.credential`,
   `recipient.credential` and `recipient-encryption.seed` into a new private
   0700 directory with files of mode 0600. It must not be the directory of the
   configuration.
2. Put the new credentials and key in place. Update `[grant]`, including the
   new `owner_epoch` and `grant_revision`, `lease_commitment` and
   `broker.mailbox`, and add the previous grant:

   ```toml
   [replaced]
   directory = "/absolute/private/previous"
   mailbox = "<64 hex digits of the old mailbox>"

   [replaced.grant]
   # every field of the previous [grant], including
   # [replaced.grant.sender] and [replaced.grant.recipient]
   ```

   `[replaced]` requires `[broker]`, an absolute directory of its own and a
   mailbox that differs from `broker.mailbox`. A violation refuses the whole
   grant.
3. In the sender configuration, use the same new `sender.credential` and
   `recipient.credential` files, `context_id`, `[sender]` and `[recipient]`
   values, `owner_epoch`, `grant_revision`, `lease_commitment` and validity. Set
   `route.mailbox` to the new mailbox and choose a new `outbox` and
   `checkpoint_floor` of the sender's own. The sender has no `[replaced]`.
4. Provision and confirm at both ends with `child-info-journal ... provision`
   as above. The window starts when the receiving host confirms, so continue
   without delay.
5. At the broker, add a `[[mailboxes]]` entry for the new mailbox, with the
   `endpoints.context` value of the `provision` preview as `context`, both new
   credential digests and the new end time. Give it its own directory with
   `storage.key` and the two public signing keys, like the old one. Keep the old
   entry and its directory until the window has ended.
6. Restart the broker gateway and the receiving gateway. A changed
   configuration file is not picked up while they run. This start raises the
   receiving gateway's owner epoch to the one named in the grant. Do not restart
   it with a grant for the old epoch. A further start raises the epoch again and
   refuses this grant too.

Leave the previous journal and checkpoint directory of the receiving host where
they are until the window has ended. The old key is mounted with them.

The signing key is always the current one. The old key opens only frames sealed
before the approved replacement, for at most ten minutes after it and never past
`valid_until_ms` of the old grant, and never after a revoke. Only the directly
preceding pair qualifies. If the old key cannot be loaded or mounted, the log
says `replaced ChildInfo recipient key not retained` and the current key still
works. harw never deletes the old seed; remove it yourself afterwards. An older
harw binary refuses a history that contains a recorded replacement, so after a
downgrade nothing at that path is admitted. The broker itself does not yet
refuse late deposits to the old mailbox.
