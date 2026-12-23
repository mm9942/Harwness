# Pause, retire or hand over a personal assistant

These commands run as the gateway operator on the Linux `onion` build.
Use the active profile and the exact device and instance identifiers. The
device needs current Owner membership. For remote chat and authorized
lifecycle controls see [the client guide](personal-uia-chat.md).

## Pause and resume

```bash
selection=(--device "$DEVICE" --instance "$INSTANCE")
harw uia lifecycle status "${selection[@]}"
harw uia lifecycle pause "${selection[@]}"
harw uia lifecycle pause "${selection[@]}" --confirm "$PAUSE_REVIEW"
```

Read `confirmation` from the preview after reviewing the operation, instance,
coordinator, epoch and revision. Only a response with `state` equal to
`applied` establishes a completed change. A different target, record,
membership or epoch requires another review. The stored status has
`runtime_verified` set to false. Verify the actual mount and model route
separately before relying on live chat.

Pausing fences new messages and work. Authorized readers can still consult
retained history. Drain any active work separately before moving storage.
Use the same two-step procedure with `resume` to activate this instance.
Reopen clients that hold an older selection. `retire` permanently closes a
paused instance and keeps its records. See
[Retire an assistant](#retire-an-assistant).

Work that was already admitted keeps the model it was started with. It cannot
use that model while the assistant is paused, and a request during the pause
can end the job. Prepared work and work without such a request can continue
after the resume. A model change does not move admitted work to the new model.
It stops if you withdraw its model, its provider destination or the device
grant it needs, and after a handover or a restore.

Reminders, schedules and watches created from a device wait while the
assistant is paused and continue after the resume, unless their own end has
passed. A model change does not end them. Standing approvals for Persona and
working context also continue while the model and its destination are the same.

The catalog stores each instance independently. A profile has a bounded
roster of 64 installed entries and paginated discovery. Device grants filter
the directory before display. A name never replaces the exact instance ID.

To stop only new work, use `harw uia lifecycle pause-work` and later
`resume-work` with the same preview and `--confirm` procedure. While new work
is paused, the coordinator refuses new cycles including a start from a device,
an explicit `launch` of a cycle, new WorkDriver jobs, confirmed DoD metadata
analyses and model reflections. Scheduled research and setup checks wait. They
run after a resume if their approval is still valid.

Team contributions and peer requests are refused while either local assistant is
paused. A contribution that was admitted but has not started waits: repeat
`contribute` after the resume. Grants, publication, receipts and cancellation
stay available, and a peer job that is already placed can still be executed.

Conversation, previews, reading, other work already admitted and the configuration
revision stay unchanged. Plain reminders and anniversaries continue because
pausing contact is a separate setting. `status` shows `work_paused` and
`work_revision`. Revision 0 means the setting was never changed. A value of
`null` means the state is unreadable. New work is then refused.

## Retire an assistant

Pause the instance first. Then review and confirm the retirement.

```bash
harw uia lifecycle retire "${selection[@]}"
harw uia lifecycle retire "${selection[@]}" --confirm "$RETIRE_REVIEW"
```

The preview changes nothing. `inventory` lists what ends and what stays,
`open_work` the unfinished work and its decision, and `unreadable` every area
that could not be read. Such an area is `unknown`, never empty, and blocks the
retirement. Files of other assistants do not block it unless they are
unreadable. A confirmation is shown only when `ready` is true.

Decide open work with `--open-work settle` or `--open-work keep`. Use
`--settle-work ID` and `--keep-work ID` for single items. Keeping work does
not stop a running process. Settling does not undo effects that have already
happened. Repeat the same options when confirming.

Confirming withdraws the device, peer and team grants of this assistant and
stops its schedules and outreach. It also ends its DoD assignments together
with their device access, all rights on its hosted memory and its own rights
on shared spaces. The receipt names each right that ended.

These stay:

* Records in shared spaces, whoever wrote them
* Transcripts, notes, receipts and exports
* All assignments, grants and rights of other assistants

Local and private memory on a device is not listed and stays there.

After an interruption, repeat the same command with the same confirmation.
This is harmless after a completed retirement too. New open work needs a new
preview. `harw dod assistant ... unassign` also works for a paused, retired
or released assistant.

## Limit background work with a shared budget

`pause-work` stops new work of one instance. A shared budget instead limits
the daily background work of all your instances on this gateway. Work that
does not fit waits. See [Share one daily budget](../cli.md#share-one-daily-budget)
for `harw uia budget`, its limits and its accounting.

Scheduled research and setup checks use no tokens. Each reserves up to 45
seconds for research or 90 seconds for a setup check, and one parallel place.
A check that must wait stays due. The gateway tries it again on its next pass,
about every 20 seconds, while its approval is valid. Between passes it holds
no place in the queue, and `budget status` does not list it under `waiting`.

Reminders, anniversaries and notices that are already due are delivered
without a reservation. Without a configured budget nothing changes.

## Back up and restore an assistant

A backup is one encrypted file with the private state of one paused assistant. It uses the recovery key of the memory backup. Create that key once with the memory command `backup create-recovery-key` (see [personal memory spaces](../guides/personal-memory-spaces.md)). Keep the key and the backups outside the Harwness directory and in different folders.

```sh
harw uia lifecycle pause "${selection[@]}"
harw uia lifecycle backup "${selection[@]}" --file /media/backup/assistant-1 --key-file /media/keys/memory.key
```

Check the preview and repeat the command with `--confirm "$REVIEW"`. An existing file is never replaced. Anyone who has both the backup and the key can read the assistant's data.

The backup contains the conversation, the assistant's own memory, persona, notebook, reminders, settings and records of its work. It does not contain device rights, standing consents, provider credentials or local keys. It also leaves out the daily look back, chat attachments, jobs of the profile, teams, peers, shared spaces and device-local memory. `not_included` lists what was left out of the instance directory.

```sh
harw uia lifecycle restore "${selection[@]}" --file /media/backup/assistant-1 --key-file /media/keys/memory.key
```

The preview checks the whole file and changes nothing. Repeat it with `--confirm "$REVIEW"` to restore.

- **Afterwards:** the assistant is paused and has no device rights. Restart the gateway, grant access to your devices again and then use `resume`. A gateway that is running during the restore loses its authority until you restart it.
- **Work and messages:** nothing is sent or run again. Work that had started is listed as `outcome_unknown`. Check its result yourself.
- **Newer state:** a restore is refused if the assistant was resumed, changed or retired after the backup. A gateway restart alone does not block it. Facts that are known here as forgotten stay forgotten.
- **Replaced data:** it stays in `.before-restore-<id>` in the instance directory. Delete it yourself when you no longer need it. It still contains private data.
- **New machine:** the owner, the coordinator name and the coordinator key must be the same. If the coordinator key is lost, the backup cannot be restored. Make sure that no other gateway still runs the assistant and add `--previous-coordinator-retired`.
- **Interruption:** repeat the same command with the same confirmation. It finishes the restore or returns the previous state. If the previous state was returned, start again with a new preview. `status` shows `restore_pending` until then.

## Hand over one authoritative volume

This procedure preserves the logical coordinator, issuer, instance and
conversation. It requires exclusive access to one authoritative profile
volume and a separately protected way to retain the same issuer. Inventory
the other instances, jobs, grants and routes on that volume before taking
it offline. A profile using the dedicated `private-writer-v1` namespace
requires its own writer procedure. Do not remove writer markers.

1. Prepare private Harw homes on both machines. On each host run
   `harw uia lifecycle receiver --create` as the operator. Record the
   destination `receiver_id` over an independently trusted channel and
   compare it with `harw uia lifecycle receiver` at the destination.
   The receiver binds the local machine identity to a private key in
   `$HARW_HOME/.personal-uia-receiver`. Leave this key on each machine,
   outside the moved profile. Protect the destination key for future mounts.
2. Pause the exact instance at the source. Stop admitting work to the
   volume, let active turns settle and release the transcript writer.
   Confirm that the Owner membership authority remains available.
3. Review `harw uia lifecycle release --recipient "$RECEIVER_ID" "${selection[@]}"`.
   Check the recipient and retained checkpoint. Repeat the command with
   `--confirm "$RELEASE_REVIEW"`. This step is irreversible. The source
   cannot resume the released instance.
4. Shut down the source gateway and fence its access to the volume. Move the
   authoritative profile, including its durable epoch, catalog, transcripts,
   grant store and dependent state. Preserve private ownership, stable
   identifiers and the independently managed issuer. Keep the source offline.
   Never boot a copied volume as a second writer. Use `restore` for a backup.
5. Start the destination gateway so it acquires a later host epoch. Inspect
   `status` and review `harw uia lifecycle accept "${selection[@]}"`. Repeat
   with `--confirm "$ACCEPT_REVIEW"`. A changed transcript, different
   receiver or old epoch blocks acceptance. Keep the volume isolated if
   any of these checks fail. Preserve the release record for investigation.
6. The accepted instance stays paused. Review the route, membership,
   workspace bindings and grants on the destination. Use `resume` with a
   fresh confirmation and restart the gateway to mount the accepted
   instance. Rediscover it from an authorized client. Check its original
   identity, previous cursor and one new receipt before reopening traffic.

A missing destination key or an unreachable coordinator gives no other host
permission to take over. Recover custody of the intended destination using
your existing private backup and access controls.
