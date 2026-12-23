# Local cycles and WorkDriver admission

The daemon, detached WorkDriver and one-use Personal UIA cycle launcher share
the active profile's durable job capacity. The multi-process acceptance run
is pending. Starting work from the TUI does not enable a gateway, a listener
or a second consumer of the general Ready queue.

## Scope of a launch

In an execution mode, the local TUI discovers an active Plan or Goal and asks
the operator to approve the exact revision. It prepares the canonical project
binding before admission and rechecks the actor, session, mode and permissions
on the response. The detached worker opens only the proposed Work ID. If the
TUI closes or fails, the worker continues independently. Recovery checks the
same durable approval, launch metadata and job epoch. An incomplete personal
launch cannot become a direct job.

`harw serve` walks the Ready queue across pages. For a prepared WorkDriver it
requires an ordinary local launch matching the project, operator, tenant and
workspace. Established direct daemon jobs retain their own execution path.
An ordinary Intent Cycle must name the canonical workspace and match the
operator and local binding. Personal cycles require the dedicated one-use
launcher, which checks the ticket, membership and grant again before claim.
No job is claimed on the strength of a capacity reservation alone.

An approved WorkDriver rechecks its live lease and target at model, tool,
verification and success boundaries. The worker advances its goal revision
only for evidence it attached under a guarded write. Changing the approved
target requires a new review. Publishing a staged candidate requires its
own operator authorization. Continued work restores its reduced parallelism
within the current provider and task ceilings. Queue and provider waits
consume the original wall budget. The lower LIVE pane follows the durable
WorkDriver activity and verification state.

## Profile-wide capacity

The `work_driver` lane includes WorkDrivers and Intent Cycles. The `memory`
lane includes memory maintenance, retention sweeps and learning extraction.
The local task limit bounds polling overhead. The
[profile admission code](../../harw-job-runtime/src/lanes/profile.rs)
decides whether a job can start.

The daemon and detached workers load trusted home and active profile config.
Repository settings cannot raise shared capacity. The default WorkDriver
limit is the smaller of two and `[jobs] max_running`. A daemon with an
explicit separate configuration directory uses that store and its config.
During a change to the profile defaults the stricter value applies while
work drains. Use the local operator controls for a live change.

| Local command | Effect |
| --- | --- |
| `/jobs permits` or `harw jobs permits` | Show the profile's limit, occupied slots and available capacity. |
| `/jobs permits work_driver 3` or `harw jobs permits work_driver 3` | Set a shared override of three. |
| `/jobs permits memory 1` or `harw jobs permits memory 1` | Limit the independent memory lane to one. |
| `/jobs permits process 4` | Set the local process manager's separate limit, when mounted. |

Shared overrides in `jobs/lane-limits.json` accept integer values from 1 to
256. A malformed file blocks admission and reports an error without being
overwritten. Lowering a limit never cancels approved work. A draining lane
reports zero available until occupancy drops below the new limit. Raising
the limit makes the difference available to competing consumers immediately.
The status reader derives occupancy from the same reservations, including
the brief intervals before claim and after commit, and interrupted leases.
It reads a legacy `lane-status.json` only before the first profile index.

## Ordering and interruption

1. Enter the shared compatibility barrier and the short profile writer lock.
   Reconcile existing charges and read the operator overrides. A waiting
   worker holds no job or authority lock while sleeping.
2. Take the per-work presence lock. Verify the complete Ready row. Sync the
   reservation in `jobs/lane-profile-v2.json` before claim. It records work,
   lane, worker, next epoch and a digest of the immutable scope and input.
3. Recheck the launch and claim the exact unchanged row under its job lock.
   Confirm the worker, token and epoch. Activation stores a commitment to
   the persisted lease token. A replaced lease cannot inherit a prior
   charge even if the worker name and epoch match. Release the profile writer before
   running any model or tool. Hold presence and the compatibility barrier
   through the durable result. A parked approval releases execution capacity.
4. After process death the next admission or daemon refresh can discard
   an abandoned pre-claim reservation. A Running lease stays charged. Only a
   matching reservation allows recovery of an expired job. The store compares
   the complete observation under the job lock and checks expiry again before
   the replacement. A heartbeat or changed fence defeats an old scan.
5. The first open imports existing running leases. These count while valid
   and give the new worker no authority to alter their records. Upgrade all
   profile consumers together. A v1 WorkDriver owner takes the compatibility
   barrier exclusively. Older consumers without that protocol cannot safely
   share an active profile.

## Required verification before activation

Run the pinned workspace suite and the ignored Linux process fixtures with
`HARW_DETACHED_TEST_BIN` pointing to the matching CLI build. Keep their home,
profile, loopback model and listener isolated from production.

- [Shared load](../../harw-cli/src/chat_work_driver/real_worker_tests/profile_permits.rs)
  runs a daemon and three detached projects, changes the live limit under
  load and compares status to leases. Verify multiple pages of foreign jobs
  remain unchanged, including an expired lease.
- The same fixtures kill a worker across its actual lease deadline, edit a
  goal during a model reply and exercise disabled planning, missing provider
  and malformed limits. Check visible failure and unchanged configuration.
- Exercise `tui_reopen_without_a_daemon_reclaims_only_abandoned_local_attempts`
  with competing launchers on the same project and an unrelated profile.
  Recovery requires the exact project, lease observation and abandoned
  presence lock. An active owner must keep its capacity.
- [Approval interruption](../../harw-session-store/src/job_store/tests/interruption.rs)
  exercises process death before and after Ready and before Running.
  Check replacement checkpoints, cancellation, legacy evidence, and two
  reopeners competing for one continuation.
- [Profile tests](../../harw-job-runtime/src/lanes/profile/tests.rs) cover
  lane independence, draining, interrupted reservations, incompatible
  workers and damaged control files. Check a stale expiry scan against a
  renewed lease in the session-store fixtures.
- Check TUI close, error, reopen and active shutdown without duplicate
  launches. Render the Jobs and Finished / Failed panes together with
  suspended work, 60 completions, ten failures and a linked child.
- Exercise the separately gated personal Goal and Chat approval processes
  across gateway restart. Check that the exact decision releases only the
  intended checkpoint and no foreground reply silently approves it.
