# Fixed Onion identity recovery

These operations cover the fixed Client (`harw-session`), the fixed Internal
service (`harw-agent-internal`) and the legacy standalone R18 listener. The
managed rotation controllers and the separately configured
`harw-workspace` service have different recovery procedures. Keep the
[rollout and acceptance requirements](../planning/pr180-persistent-uia/04e-onion-closeout.md)
in place.

## Before operating

Use a Unix build with `onion`, the gateway's OS account, original Harw home,
active profile and absolute service paths. Keep the home, state parents,
service directories and backup directories owner-only (0700), with ordinary
single-link private files (0600) and no symlinks. The configured AuthHub must
provide the same public signing key as the publisher. The Client uses
`[session_listener].node_id` and Internal uses the service key for the node
in its independent configuration.

Stop the affected publishers before an administrative operation. The command
takes the identity lock. A fixed Client also respects the Linux profile's
publication fence, which blocks a downgrade from managed rotation. A busy
identity is an error. Never remove lock files to force the operation.

## What to retain

| Service | Encrypted material to back up | Additional records |
| --- | --- | --- |
| Fixed Client | `<onion_dir>.identity-backup/identity.v3` | `locator` in the backup directory and the original profile configuration |
| Fixed Internal | `<directory>/identity.backup.v3` | `identity.toml`, original private configuration and peer policy |
| Legacy standalone R18 | `<remote>/r18-agent-tools-onion.identity-backup/identity.v3` | The backup locator and the original R18 owner policy |

**Protect the independent custodian separately.** Its location is
`<harw-home>/.onion-identity-custody/<slot>` for Client and Internal, or
`<remote>/.onion-identity-custody/<slot>` for legacy R18. The slot is derived
from the exact service directory. Preserve the current `kek`, authenticated
`floor.v3` and all retirement markers together, under separate access controls
from the transport backup. Keep an independently current copy after every
provisioning or retirement. Exclude the live Arti keystore, old plaintext
backups and custodian from general backup archives. Never roll the custodian
back with a profile snapshot.

Each service gets its own random local key. Harw V3 generates a fresh data
key and nonce on every encryption. Service role, nickname, service ID,
directory, NodeTransport identity, signing key fingerprint, generation,
full locator including port and private-key digest bind each backup. Owner-only
files cannot protect against a compromised owner account or simultaneous
rollback of every independent copy of the custodian.

## New or migrated installation

A fresh Client provisions on first startup. To initialize a new fixed
Client offline, use `harw admin onion-client-identity provision` with
empty service storage and the intended AuthHub signing key. The command
refuses an existing service or recovery material. The fixed Internal service needs
a private TOML file with `service_id`, `node_id`, `directory` and `peers_file`.
Run this command only for an empty Internal identity directory. It prints
the new public locator. Distribute that locator through the existing private
pinning process.

```sh
harw admin onion-internal-identity --config "$INTERNAL_CONFIG" provision
```

For a pre-existing plaintext backup, first verify the live locator and AuthHub
signing pin against an independently trusted enrollment. Run only the matching
migration command on the stopped installation.

```sh
harw admin onion-client-identity migrate
harw admin onion-internal-identity --config "$INTERNAL_CONFIG" migrate
harw admin onion-client-identity --agent-tools migrate
```

The third command requires `onion-agent-tools` and the original standalone
policy. Migration imports generation one after checking the exact live Arti
identity and the legacy backup bytes. Internal additionally requires its
original identity record. The command removes the old raw file only after
durable encryption and authenticated readback. A retry can finish an
interrupted migration while the old live key and matching raw backup remain.
If the live key is gone, these commands refuse plaintext recovery. Preserve
the remaining evidence and use independently verified recovery or re-enroll.
Audit earlier retained archives separately. Unlinking a file cannot erase
historical copies or guarantee physical erasure on flash storage.

## Backup and restore

Run only the commands for the service being operated. A backup checks the
live key against the retained authority, then refreshes its encrypted
envelope. A restore authenticates the backup even if a key already exists.
A conflicting live key, locator, digest, signing authority, retired generation,
missing custodian or missing Internal identity record stops recovery.

```sh
harw admin onion-client-identity backup
harw admin onion-client-identity restore
harw admin onion-internal-identity --config "$INTERNAL_CONFIG" backup
harw admin onion-internal-identity --config "$INTERNAL_CONFIG" restore
```

For legacy R18 add `--agent-tools` before the Client operation. Restore files
to their original paths with private permissions. An ordinary fixed Client
startup can recover a missing live key and repair absent locator files from
the authenticated current generation. A paired probe requires an existing
live key. Review the locator against the trusted enrollment before enabling
traffic again.

The separate legacy `harw admin onion-rotate --yes` operation retires the
current fixed Client generation. It writes the retirement marker before
removing the live identity and retains only an encrypted copy under
`retired-<generation>.v3` in the backup directory. If interrupted after
retirement, repeat the operation before restarting the gateway. The next
fresh startup advances the generation and all devices need explicit
re-pairing. Use the managed rotation procedure for continuity rollouts.
