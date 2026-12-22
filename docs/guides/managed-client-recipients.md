# Add a required managed Client recipient

An administrative pairing link supplies the current committed Client
locator. It grants no rollover, Hub observation or UIA rights. A managed
recipient requires a separate local approval and an independent trusted
role on that device. See [personal device access](personal-device-access.md)
for UIA permissions.

## Before enrollment

Use the Linux gateway account, original Harw home and exact profile.
Check the new device's enrollment proof and public key independently.
Approve the device in the correct tenant and issue its explicit user
membership. Preserve every existing device's original profile, authority,
genesis and independent checkpoint. Pairing a new handset changes the
membership registry revision. All existing required recipients must still
match their original issued membership, key and reviewed policy.

Use the current published generation. Resolve any pending decision before
adding a new root. Stop the
managed Client controller. The enrollment command requires its exclusive
writer and authority leases. Never delete a lock to bypass a live owner.
Check the original controller configuration and independently retained
checkpoint against the last committed publication.

Prepare three separate absolute, owner-only directories (0700) for the new
recipient. Provision the dedicated locator signer independently, with its
ML-DSA-87 PKCS#8 key at `locator-authority.pk8` (0600) in the authority
directory. Obtain the public key and role identifier by a trusted route.
Every required recipient uses a distinct signer. Keep journal, authority,
recovery, publisher and operator storage disjoint.

## Review and install

Run the following command first without a confirmation. It prints the
profile, instance of the Client service, tenant, device, enrollment and
policy revisions, full key fingerprints, generation, highest reserved
generation, retained record,
output location and number of required devices. Verify all of them.

```sh
harw --profile "$PROFILE" node rollover-recipient \
  --config "$HARW_ONION_ROLLOVER_CONFIG" --device "$DEVICE" \
  --authority-id "$ROLE_ID" --authority-version 1 \
  --authority-public-key-hex "$PUBLIC_KEY_HEX" \
  --authority-directory "$AUTHORITY_DIR" \
  --journal-directory "$JOURNAL_DIR" \
  --recovery-directory "$RECOVERY_DIR"
```

Repeat the exact command with `--confirm "$REVIEW"`. It provisions the
new journal, seals the reviewed roster in the original journal directory,
updates the private controller configuration and exports a recipient role
as `client-role-<scope>.json`. Keep the confirmation, paths and exported
metadata private. Distribute only the new device's public role through
the approved enrollment route. Check the recipient, host, authority key
and generation independently on that device before accepting it.

A new phone joining at generation two starts its own chain at generation
two. Existing devices retain their earlier verified history. If generation
three has already been aborted, check both the active generation (two) and
`genesis_high_water` (three) on the new phone. The signed Abort consumes
that generation. The next offer must use generation four. In either case,
the next offer requires a fresh authenticated probe from every
enrolled recipient, each under its own signed scope. The controller accepts
up to eight additional required devices. A missing device can block the
cutover. The operator's retirement decision concerns the old publication
after Commit and cannot authorize a missing precommit stage.

For a Linux alias, the public role also needs that client's local `alias`,
`journal`, `checkpoint_directory` and `mount` fields. Store the private JSON
under `onion-rollover-clients/<alias-digest>.json` in the profile. The file
name uses the lowercase BLAKE3 digest of the alias bytes. Place the
checkpoint directory outside both the profile and journal. Use
`provision_if_absent` only for first provisioning and `existing` for normal
mounts. Reopen the managed controller and mount each approved device.
Inspect an existing Linux mount using
`harw attach --host "$ALIAS" --rollover-preflight`.

## Recheck an unchanged roster

An unrelated membership change can advance the policy revision while all
required devices keep their original issued memberships. The live gateway
will stop accepting the old review. Stop the controller and run

```sh
harw --profile "$PROFILE" node rollover-recipient \
  --config "$HARW_ONION_ROLLOVER_CONFIG" --refresh-roster
```

Check every listed participant, deployment key, retained checkpoint, any
pending decision and both policy revisions. Repeat the command with
`--confirm "$REVIEW"`. Only the reviewed registry revision can advance.
This command grants no new recipient or observer rights. It leaves the
journals and any prepared decision untouched for controller recovery.
A revoked, re-enrolled or changed participant needs a separate enrollment.
A different pin, role, owner or approval policy cannot be refreshed this way.

## Recover interrupted work

Keep both the original and additional controller journals with their
sealed decision pages, withdrawal records and separately retained floors.
An enrollment interrupted after sealing the roster blocks the prior
configuration. Reopen the same enrollment review with the same device,
locations and public pin. Check the current files before confirming again.
Deleting the roster or a pending marker can destroy recovery evidence.

The private `required-decision-v1.pending` record contains the prepared
group decision. Never distribute it. Startup checks the exact primary and
participant reservations. Without the matching durable primary Commit,
recovery aborts the reservations. Once the primary Commit is durable, the
controller completes only the exact prepared secondary decisions. A
contradiction, revoked recipient or missing required material blocks the
controller. Recover the reviewed configuration and independent records or
arrange a new verified enrollment. Do not copy one recipient's floor,
authority or history onto another.

For a disconnected device, deliver only the signed
`client-recovery-<scope>.json` from its own recovery directory. On Linux,
use `harw attach --host "$ALIAS" --rollover-recover "$BUNDLE"`.
The consumer checks the original role, retained history, signed lineage
and live successor. Keep the existing logical identity across ordinary
rotation.

A recipient can also fetch missed steps from a recovery service. Run
`recovery-endpoint` on the serving host and compare the printed document over
a trusted channel. Save it with mode 0600 as
`onion-rollover-clients/<alias-digest>.recovery.json` in the profile
directory, then use `harw attach --host "$ALIAS" --rollover-fetch`. The
service only delivers signed history. The checks are the same as for a file,
and the role file stays unchanged.
