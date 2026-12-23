# Personal UIA notebook and scheduled work

This describes the integrated source. Cross-device, restart and release
acceptance is pending. The coordinator stores the notebook and agenda once
per personal instance. Goals, plans, execution attempts and inbox delivery
keep their existing stores. A client can disconnect without owning the
timer or the worker.

## Start with the local owner

Use the active gateway profile on the coordinator. Substitute an enrolled
owner device and the exact instance. The active, local writer, current
membership and live device grant must agree. These commands do not call a
model. Check the preview and repeat an approved command with its
`--confirm` value.

```sh
harw uia notebook --device DEVICE --instance INSTANCE enable
harw uia notebook --device DEVICE --instance INSTANCE enable --confirm REVIEW
printf '%s' 'Buy a train ticket' | harw uia notebook --device DEVICE --instance INSTANCE create --id trip
harw uia notebook --device DEVICE --instance INSTANCE show --id trip --history
harw uia notebook --device DEVICE --instance INSTANCE list --search ticket
```

All enrolled owners of this instance share the notebook. Schedules use
the enrollment of the creating device. Replacing a device, changing its
grant or disabling its enrollment invalidates the old binding. Re-enabling
a device requires a new review. Capabilities never follow from knowing a
note ID.

Use `edit --id trip --revision 1` with the replacement on standard input.
With `--structured`, input is a JSON object with `text`, optional `title`,
`tags` and `checklist`. Use `check --id trip --revision N --item 1`, `pin` or
`archive` with the current revision. Those three commands also accept
`--undo`. Deleting a note removes its text revisions and leaves its ID
reserved. A changed source invalidates dependent schedules. A previously
delivered inbox entry has a separate withdrawal action.

The [knowledge model](../../harw-knowledge/src/workbench/assistant.rs)
limits a notebook to 512 IDs and 128 revisions per ID. The private
[coordinator store](../../harw-cli/src/personal_uia_workbench/store.rs)
has an 8 MiB body budget. It reserves space for results of admitted
work. The clear routing prefix gives a revision and due devices and times.
An authenticated, encrypted body holds notes, schedules and receipts.
A sweep uses that prefix to skip idle notebooks. It verifies the owner,
enrollment, instance, current mount, source and approval before any work.

## Reminders and source checks

```sh
harw uia notebook --device DEVICE --instance INSTANCE remind \
  --id train --note trip --revision 1 --due-at DUE --time-zone Europe/Berlin --expires-at END
harw uia notebook --device DEVICE --instance INSTANCE scheduled
harw uia notebook --device DEVICE --instance INSTANCE history --id train
harw uia notebook --device DEVICE --instance INSTANCE run-due --id train
```

Use absolute RFC 3339 timestamps with an offset for `DUE` and `END`.
Review the local rendering and expiry before confirming the reminder.
A reminder delivers the exact reviewed text, up to 4,096 UTF-8 bytes,
to this device's reminder inbox. Run-due cannot force a future occurrence.
The coordinator's gateway also performs this pass while clients are away.
The end must be within 366 days and no later than the owner grant expiry.

For periodic evidence about a term on one explicitly approved source,
the local operator can use the following form.

```sh
harw uia notebook --device DEVICE --instance INSTANCE research \
  --id timetable --note trip --revision 1 --due-at DUE --expires-at END \
  --url https://example.org/timetable --term 'winter schedule' \
  --every-seconds 86400 --max-runs 7 --notify-changes
```

Reminders and research can also follow local calendar time.

```sh
harw uia notebook --device DEVICE --instance INSTANCE remind \
  --id bins --note trip --revision 1 --due-at DUE --expires-at END \
  --every fri --at 09:00 --time-zone Europe/Berlin --until 2027-03-26
harw uia notebook --device DEVICE --instance INSTANCE research \
  --id timetable --note trip --revision 1 --due-at DUE --expires-at END \
  --url https://example.org/timetable --term 'winter schedule' \
  --every mon,fri --at 09:00 --time-zone Europe/Berlin --count 8 --notify-changes
```

`--due-at` is the earliest start. One schedule keeps one ID. Missed
occurrences are merged into one run and recorded as skipped. Calendar
research is delayed by up to 300 seconds, or by `--jitter-seconds`. Its
change notices wait for the end of quiet hours, by default 22:00 to 08:00
in the given time zone. Change them with `--quiet-from` and `--quiet-until`
or turn them off with `--no-quiet-hours`.

The [research executor](../../harw-cli/src/personal_uia_workbench/research.rs)
requires the trusted profile's researcher-web policy both at review and
at use. An occurrence makes one public HTTPS GET on port 443 to the exact
reviewed URL. Credentials, query strings, fragments, redirects, proxy
routing and private addresses are excluded. The term stays local.
Limits are 256 KiB, 12 seconds, 24 checks in a rolling day per instance,
2 to 64 checks per approval and 300 seconds to 90 days between checks.
The agenda admits up to 32 active schedules and 128 total. Missed intervals
coalesce into one check anchored to the original cadence.

[Observations](../../harw-ops/src/workbench/agenda/evidence.rs) distinguish a
baseline, no matches, unchanged evidence, appearances, removals and changed
matches. The comparison uses normalized distinct matching sentences.
A timeout, refused source, stale response, interruption or unsupported
payload records a gap and preserves the last comparable measurement.
The URL, observation time, response and normalized digests, optional
publisher-supplied header and bounded untrusted excerpt support review.
Page content cannot authorize an action. Use
`save-result --id finding --schedule timetable --work WORK` to preserve a
specific result as a working note.

The [scheduler](../../harw-cli/src/personal_uia_workbench/scheduler.rs)
records a reservation before trigger admission. A deterministic occurrence
ID links the trigger intent and JobStore row. Recovery reconciles an
interrupted admission or result before publication. A pending notification
reuses the occurrence ID until acknowledgement. Cancellation fences
in-flight admission before removing the reservation. Use `pause`, `resume`
or `cancel` with `--id ID --revision N`. A reminder can move later using
`snooze --id ID --revision N --until AT`. To retract a specific published
item use `withdraw --id ID --work WORK`. Retraction cannot erase copies a
recipient has already seen.

## Independent device permissions

Use the same local `harw uia notebook --device DEVICE --instance INSTANCE`
prefix. Each grant below has a separate review. Omitting `--access` shows
the configured state. Repeating the operation with `--access off` and
the corresponding confirmation revokes it.

| Command after the prefix | Device access |
| --- | --- |
| `share --access read` | Read notes and summaries of this enrollment's schedules. Setup receipts and diagnoses are excluded. |
| `share --access edit` | Also save or delete plain, active owner notes that have no pending or active work. A write carries the exact note revision. |
| `scheduling --access on` | With a current notebook share, create a one-shot reminder from an unprotected owner note, snooze it later, pause an existing schedule or cancel it. |
| `planning --workspace DIR --goal --plan --access read` | Inspect only the current tenant's exact reviewed Goal and active Plan in a trusted, persistent project. Select either or both flags. |
| `planning --workspace DIR --goal --plan --access edit` | Also edit a draft Goal or an unassigned draft task on a proposed Plan, block an active Goal, or block an unassigned draft or ready task. |

A schedule with a reservation or pending publication needs the local
operator path for cancellation. Device controls cannot resume work, select
a recipient, change a research source or authorize a new recurring check.
Replacing the underlying share or withdrawing scheduling invalidates the
outstanding reminders created through that grant. Local schedules retain
their own approvals.

Planning uses [the existing project stores](../../harw-cli/src/personal_uia_workbench/planning/selection.rs).
The device receives opaque handles and bounded statement and task text.
It cannot supply a path or see hidden evidence, assignments or dependencies.
Unscoped legacy data and other tenants are ineligible. A change to the
selection, project identity, trust, configuration, approval, active snapshot
or grant defeats the pending mutation. The writer rechecks the full target
while holding the store lock and checks live authority immediately before
commit. After a successful mutation the old selection is stale. Review
the new revision locally before sharing it again. Execution, approval,
activation, assignment and completion stay outside the device operation.

The SDK uses separately negotiated `assistant.workbench`,
`assistant.scheduling` and `assistant.planning` visits. Scheduling and
planning require a current inspect, a preview and an explicit confirmation
within the earlier of 90 seconds and the relevant deadline. The coordinator
binds the review to the device, selected instance, epoch, grant, revision
and complete change. After a lost reply inspect the current state before
taking any new action. Older peers keep only the operations they negotiated.

## Save one conversation item

Select one complete visible user or assistant message, then review the
exact note text and confirm creation. CLI, TUI, Web and Android use
[the same draft](../../harw-protocol/src/uia/note_suggestion.rs) with the
selected instance, coordinator, configuration and item. Only a fresh
independently granted writable notebook can receive it. A draft can never
change another note or carry a command, recipient or schedule.

The target ID is stable for the instance and item across reconnects. An
exact ID lookup takes precedence over pinned text hits. The server applies
the normal create operation at expected revision zero. An identical
replay reports its original receipt and the current revision, including
deletion. After a lost reply look up that target before retrying. A
changed body cannot overwrite it and a deleted ID cannot be revived.

For a reminder, open the saved note and initiate the separate scheduling
review. Text in a conversation has no power to start that review or to
grant access. Truncated messages and unsafe text cannot be converted.

## Verification to run

Exercise the [notebook](../../harw-cli/src/personal_uia_workbench/remote_notebook.rs),
[planning](../../harw-cli/src/personal_uia_workbench/remote_planning.rs) and
[scheduling](../../harw-cli/src/personal_uia_workbench/remote_scheduling.rs)
fixtures with the existing [restart and inbox cases](../../harw-cli/src/personal_uia_workbench/integration.rs).
Rehearse a grant loss while a response is queued, a changed source, an
interrupted trigger and a changed Plan approval with the same revision.
Repeat on the released CLI, Web and physical Android devices through
authenticated transport. Keep plans, observations and delivered receipts
separate when collecting evidence.
