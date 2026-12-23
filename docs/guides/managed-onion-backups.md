# Recover a managed Onion publisher key

Use the Linux gateway account, original Harw home and active profile. Stop the
publisher and keep the configured AuthHub available for its public transport
key. Client requires `onion`. Internal also requires `onion-internal-probe`
and the original independent probe settings. These operations never start Tor,
authorize a recipient or change a signed decision.

Retain the latest controller checkpoint independently of the journal and
archives. After each decision, including Abort, verify the
[operator status](supervised-onion-rollover.md) and update
`retained_checkpoint` in the private controller JSON. Turn off `provision`
and `reconcile`. Preserve the generation-one record, current signed journal
and archives, publication marker, enrolled authority, peer policy and exact
active storage inventory. Keep the matching operator mailbox when the
supervised plan still names the current publication.

Use absolute paths with private directories (0700), single-link files (0600)
and no symlinks. Prepare a separate empty backup directory per service,
outside all state, cache, exchange, signer and journal roots. In Bash, set the
variables below to the reviewed installed paths, service and **active**
generation. For Internal, a probe trial that has never retained a managed
publication marker cannot use this procedure.

```bash
client=(harw admin onion-managed-identity --plane client --service harw-session
        --config "$HARW_ONION_ROLLOVER_CONFIG" --generation "$CLIENT_GENERATION"
        --backup-directory "$CLIENT_BACKUPS")
internal=(harw admin onion-managed-identity --plane internal --service "$INTERNAL_SERVICE"
          --config "$HARW_AGENT_INTERNAL_ROLLOVER_CONFIG" --internal-probe "$HARW_INTERNAL_PROBE_CONFIG"
          --generation "$INTERNAL_GENERATION" --backup-directory "$INTERNAL_BACKUPS")
```

For the first backup of each service only, run the matching command with
`--initialize`. Verify the live identity against trusted enrollment first.
For example, the first Client backup is `"${client[@]}" backup --initialize`.
On later backups, including after a Commit, omit that flag. Refresh the
generation variable and rebuild the array after a change.

```bash
"${client[@]}" backup
"${internal[@]}" backup
```

Archive only the applicable `managed-<slot>-<generation>.v3` envelope.
Protect the corresponding `<harw-home>/.onion-managed-custody/<slot>`
directory separately, including its `kek` and authenticated `floor.v3`.
Keep an independent current copy after every backup. Exclude live keystores
and custody from transport archives. Retire obsolete archives according to
local retention policy. Local custody cannot detect simultaneous rollback of
all independent state or protect against an already compromised service user.

For recovery, supply the current encrypted file under its original name.
Keep the original private state and cache directories, recreating empty roots
at those exact paths if necessary. Run only the affected service command.

```bash
"${client[@]}" restore
"${internal[@]}" restore
```

Restore authenticates the envelope even when the key is present. It only
installs missing key bytes and checks the resulting Arti locator before success.
After a failed backup with an advanced floor, repeat backup with the original
live key and current evidence. Preserve any conflicting or incomplete state.
Never delete a lock, initialize replacement custody or lower a checkpoint to
force recovery. A missing floor, changed authority, unresolved decision,
withdrawal or suspected compromise requires independent reconciliation or
verified re-enrollment. Never use the [fixed identity commands](fixed-onion-backups.md)
to recover a managed publisher.

### Internal service with additional peers

The envelope still holds only the publisher key. When the peer policy names
[additional required peers](supervised-onion-rollover.md#additional-internal-peers),
preserve these stores yourself, with the publisher stopped:

- for each peer its authority directory, its journal directory with every
  `signed-history-v1-*.json` page, and its exchange directory
- `required-internal-recipients-v1.json` in the primary journal directory
- the controller configuration and the probe configuration

Set `retained_checkpoint` and remove `provision` and `reconcile` for every
entry in `recipients`. Backup, restore and the retired-key commands below
check all of these stores and change nothing in the stores of a peer. They
refuse as a whole if one is missing, in use, changed, out of step with the
primary, or if a decision of the group is still open. Start the controller
once to settle an open decision, stop it and repeat the command. Archives
made before a peer was added stay usable.

## Archive or delete a retired key

After a confirmed retirement the old private key stays on disk until you
remove it. Nothing removes it automatically. Stop the publisher first and
keep the retired publication in the controller inventory until its key is
removed. For these commands, build the array without `--generation` and
`--backup-directory`. An Internal service also needs its `--internal-probe`.

```bash
retired=(harw admin onion-managed-identity --plane client --service harw-session
         --config "$HARW_ONION_ROLLOVER_CONFIG")
"${retired[@]}" list-retired --generation "$CLIENT_GENERATION"
"${retired[@]}" archive-retired --generation "$RETIRED_GENERATION" --backup-directory "$CLIENT_BACKUPS"
"${retired[@]}" delete-retired --generation "$RETIRED_GENERATION"
```

`list-retired` takes the active generation. The other two take the exact
retired generation. Both first print a review value and change nothing.
Repeat the same command with `--confirm <review>` to act. `archive-retired`
seals the key, reads the archive back and only then removes the key.
`delete-retired` creates no archive. Repeat an interrupted command to finish
it. `list-retired` and `delete-retired` reject `--backup-directory`.

Active, draining and unconfirmed generations are refused. This includes a
generation that was retired by choice while a confirmation was missing.
There is no command to restore an archived retired key.
