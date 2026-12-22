# Read DoD evidence on one host

Start with [the DoD installation guide](dod.md). Use `harw dod sensors` for the
installed Sentinel report and `harw --json dod inbox` on the local gateway for
the owner’s security snapshot. The gateway must grant the protected Unix user
both DoD read and inbox access for that command. An owner may separately
[assign an incident to an assistant](dod-assistant.md).

## Check coverage before interpreting a quiet host

Sentinel records the configured sensor names before the first poll. A configured
Audit probe contributes the named `audit-auth-ipc` row, even when its UID cannot
be resolved. Other IPC counters describe traffic and loss. They cannot establish
the health of an unnamed sensor.

The gateway includes `expected_sensors` only with a verified stable health
export, a valid inventory and complete rows. It rejects a future timestamp and
expires the inventory after 120 seconds. Match the names exactly against
`sensors[].id`. A missing expected name is a coverage gap. An absent inventory
leaves coverage unknown. A present row can still be degraded or disabled.
Advisory database freshness has its own status. File integrity coverage is
limited to the configured watches. The fanotify path remains disabled.

The SDK and phone include the request time when aging the original health
publication. A delayed or busy refresh cannot renew that timestamp. A
retired visit or unverified source cannot establish current health. The
phone also treats a missing expected row as a coverage alert condition.
Presence and health remain separate checks.

`findings_retained_total` counts the rows in a complete verified export,
including rows outside the recent page. A partial read or unstable source
leaves the total unknown. The number of displayed rows cannot establish the
lifetime count or whether earlier evidence was lost.

`inbox.open_incidents` counts the owner's current triage incidents across
the entire queue, running jobs and unexpired questions. A group counts once
even when a follow-up is queued while a worker is running. Standalone
findings and unanswered questions count individually until grouped.
Completed work and retained journal rows do not contribute. A confirmed
empty set is zero. An absent value means the owner cannot establish a
current complete count, for example during catch-up, after a coverage gap
or with an older checkpoint missing group information. Paging the questions
or journal does not limit the count.

## Check the identity behind a finding

The existing scoped BPF exec, TCP and exit records can carry a boot-relative
process leader start time in nanoseconds. Wire version 2 adds that field.
Upgrade the readers before the probe objects. The current reader accepts wire
version 1 and leaves the start time unknown for those records. A failed
identity read also leaves it unknown.

For a current version 4 finding, compare the Sentinel instance, sequence and
record digest together. Process attribution requires the observed host boot,
kernel cgroup ID, matching UID, PID and leader start. The resolved profile
digest and the listener history digest describe the inputs to evaluation
when available. The listener digest precedes learning from the current poll.

A job needs its own dedicated launch proof and a matching observation of
the exact cgroup. Reusing the path after a restart or reporting a matching
parent directory cannot establish that association. A process that leaves
the cgroup loses the proof on refresh. Legacy path-only rows retain their
older component-prefix lookup. Neither lookup authorizes an action.

## Read containment dimensions separately

| Field | What the host observed |
| --- | --- |
| `freeze_requested` | The current cgroup freeze request |
| `kernel_frozen` | The kernel's reported freeze state |
| `warden_marker_present` | The protected marker for this target |
| `warden_hold_checked_unix`, `warden_thaw_at_unix` | A verified active timed hold for the same record and target, checked within ten seconds |
| `network_generation`, `network_observed_unix`, `network_ingress`, `network_egress` | A native Warden readback for the same target, sampled within thirty seconds |

The Warden writes a bounded readback under
`/run/harw-warden/holds/readback` after its own network checks. The reader has
no operation to refresh the firewall, change a hold or release a target.
Absence, expiry, an unmatched target or an inaccessible directory leave the
affected fields unknown. Even a fresh sample describes its stated observation
time. A historical defense receipt remains separate. Consult the responsible
operator before changing a hold or restoring access.

Use `harw dod warden status` for the opt-in flag and socket. It reports
`policy_effect = "unknown"` because endpoint activation cannot establish
which controls were applied. The text view of `harw dod inbox` shows up to
three recent target observations. Use its JSON form for the complete
returned page. Use Page Up and Page Down to inspect the available
read-only evidence in the hosted TUI. The SDK and Android age the
independent timer even if the remaining kernel fields are still current.

The active Escalator checks receipts between reviews. During idle periods
it gives the latest open timer priority and rotates through older pending
receipts every three seconds. It refreshes bounded journal history every
fifteen seconds. A slow review or unavailable peer can delay those reads.
An active timer observation expires after ten seconds or at its original
deadline, whichever comes first. The history view marks a report older
than thirty seconds stale. A refreshed report describes stored history.
None of these reads can authorize a new action or release an existing hold.

See [withdrawing approval and stopping Warden](dod.md#withdrawing-approval-and-stopping-warden)
for the separate maintenance checks. Record any unresolved delivery or
failed cleanup against the original request identity. Do not retry it as
a fresh request.

## Distinguish application events from kernel reports

The Unix owner’s `application` window shows up to 64 recent events. The text
view shows the six newest. The host scopes the window to the configured
tenant and removes any provider-supplied window before returning a snapshot.
The remote DoD read grant does not include this window.

Each event contains a sequence, Unix timestamp and closed event kind. The
host records authenticated device admission, denial and observed withdrawal,
terminal lifecycle, command submission and gateway tool admission, including
sandbox refusals. A command receipt replay is separate from fresh admission.
An admission says nothing about successful execution. A terminal channel
ending leaves process state unresolved until separately observed. Terminal
input, command arguments, output, tool payloads, account names and credentials
are excluded.

Track `host_epoch` with the sequence. A restart starts a new window.
`dropped` counts evictions and observations lost before enqueue, including
contention. The count saturates. An absent window means the host could not
supply this evidence. The window cannot replace an independent audit journal.

## Withdraw a service role

The running Fleet service pins the private role file and checks that revision
alongside its peer and enrollment checks. An observed edit, replacement or loss
of access retires that loaded policy. Internal probe policy also stays withdrawn
once it observes a change. Restoring a file cannot reauthorize that runtime.
Review the local policy and reopen the affected service deliberately.

A Fleet command still has to pass its prepared ticket and the final release
check. Withdrawal cannot undo a prior execution. Use the original receipt to
resolve an uncertain outcome. No DoD event, recommendation or assistant
assignment can authorize the command.
