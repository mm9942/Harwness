# Observing an approved personal WorkDriver job

Use the [staging profile and device memberships](../planning/pr180-persistent-uia/v0-walkthrough.md) with the Linux product features, a named Personal UIA and a trusted disposable workspace. Keep the staging gateway running. The work session, the personal conversation and the observing device are independent participants.

## Start and export on the Owner

In the chosen workspace, start the interactive local work session for the originating member.

```bash
harw --home "$STAGE_HOME" uia work --device "$PHONE_A" --instance "$INSTANCE"
```

Review the actual workspace, plan or goal, budget, permission rules and detached launch prompt. Declining must create no job. To test the accepted path, explicitly approve the exact launch and record its Work ID as `WORK_ID`. Keep the job running while using the original personal chat. In another terminal in the same workspace, export the selector for that approved admission.

```bash
umask 077
RUN=$(mktemp -d)
harw --home "$STAGE_HOME" --json uia work --device "$PHONE_A" \
    --instance "$INSTANCE" --export-activity "$WORK_ID" > "$RUN/work-driver.json"
```

The export verifies the durable Owner epoch, original work session, recorded approval context, workspace, original device membership and exact JobStore entry. It does not enqueue work. The bounded document contains an opaque admission commitment and identifiers. Handle it as private metadata.

## Check known activities on the Owner

From the same trusted workspace, select one instance and the originating device with a current `observe_activity` grant. Use a known WorkDriver ID or a confirmed `uia cycle-personal submit` response's `activity.work_id`. For two jobs with the same origin, keep both IDs private and pass them in the order you want to read them.

```bash
harw --home "$STAGE_HOME" --json uia workbench --device "$PHONE_A" \
    --instance "$INSTANCE" --work-id "$WORK_ID" --work-id "$CYCLE_WORK_ID"
```

Supply one to eight distinct IDs. The owner command resolves each original launch or trigger binding and reads its durable job status again after restart. Each entry in `activities` contains only `kind`, `state`, `revision` and `updated_at`, in argument order. The rows are successive observations. If any selection or authorization fails, the command withholds the entire list. Reading the workbench starts no work, creates no reminders and copies no result into memory.

With `onion-internal-probe`, pass the exact `ticket.work_id` from an approved [peer review](../planning/pr180-persistent-uia/19a-peer-runtime.md). The same device needs its original delegation, including observation and approval opt-in. The origin must still have the selected plan revision in the current project. A `peer_origin_receipt` reports the last local receipt. A `peer_recipient_receipt` also checks the local job. Revision and update time are null at the origin and for cancellation before admission. An unresolved mutation or expired placement gives `outcome_unknown`. Use the separate peer command for reconciliation. The workbench never contacts the other owner.

## Review a stop from local work

Start in the approved workspace. Use the same originating Owner device,
a current messaging and activity grant, and device approval opt-in.

```bash
harw uia capabilities --purpose work --device "$DEVICE" --instance "$INSTANCE" --allow-reviewed-stop
harw uia work --device "$DEVICE" --instance "$INSTANCE" --allow-reviewed-stop
```

The flag applies to this interactive work session. Ask for the exact
WorkDriver job ID. A successful `work_driver.status` can supply a
`stop_review` selector tied to the current job attempt. The model must
present that selector with the job ID to request `work_driver.stop`.
Inspect the local approval prompt. Reject it if the attempt or scope is
unexpected. A changed attempt, device policy, workspace, grant or route
requires fresh authorization. A cancellation request still needs a later
status read to verify the observed outcome. Chat, exported activity handles
and observation visits cannot stop a job.

## Recover a parked Goal on the Owner

Use the same local operator account, staging profile and canonical workspace that launched the Goal. Inspect the current request privately. Keep this output off the observing device.

```bash
harw --home "$STAGE_HOME" jobs show "$WORK_ID"
```

Check the Work ID, `Blocked` state, inactive lease and the entire question. The completion is a short summary. Read the full quoted `Question` line, including any escaped newlines. Older checkpoints can supply separate worker questions instead. For a Goal, a single note goes to the blocked workers in that step. A standalone Plan or a verification pause without a blocked worker resumes by rechecking its prerequisites. No worker receives the note in those cases. A legacy summary that may have been shortened needs a complete question or stored worker blockers before review can issue an ID. If any question is unclear or incomplete, stop. The waiting process releases the profile worker lane.

After reviewing the request, copy the complete final `ApprovalId` for this pause. The ID includes the Work ID and a digest over the launch binding, blocked job and checkpoint. The note is stored and may be sent to the approved model.

```bash
read -r -p 'Reviewed ApprovalId ' APPROVAL_ID
read -r -p 'Answer for this step ' REVIEWED_ANSWER
harw --home "$STAGE_HOME" jobs approve "$APPROVAL_ID" --note "$REVIEWED_ANSWER"
unset APPROVAL_ID REVIEWED_ANSWER
```

The same local workflow supports `--json jobs show "$WORK_ID"` with `text` and `approval_id`, or `/review <WorkId>` and `/approve <ApprovalId> <answer>` in the TUI. Ordinary jobs still accept their Work ID. Use the updated binary for every approver on the profile. Older binaries lack this check.

If the reply is lost, inspect the job again before acting. A bare Work ID, a stale ID or a duplicate cannot release a personal pause. A second pause needs fresh review and its own ID even if the question repeats. The store checks the identifier under the job lock before releasing the step. The identifier confers no additional device permission.

A surviving waiter can continue after a gateway restart. If it died while parked, approval can leave the job `Ready`. Reopen the original personal work session after approval to run its recovery scan.

```bash
harw --home "$STAGE_HOME" uia work --device "$PHONE_A" --instance "$INSTANCE"
```

The scan checks eligible work in the selected workspace and Personal UIA. A replacement must match the admitted launch, original device membership, route, checkpoint and operator release within the original time budget. It keeps the Work ID and logical attempt 1, with a new lease epoch. A lost running lease can leave `outcome_unknown`. A retry cannot inherit the original personal approval.

A new personal approval first saves a versioned decision in the existing approval file. The durable job row determines which decision is visible. An interruption before `Ready` leaves the job `Blocked` with its earlier release, if any. Review the current question again. Once the exact `Ready` row is durable, the same authorized waiter or recovery scan can use the approved answer. Reading the decision never starts a worker. The worker saves a single approval under the job lock before publishing its lease. It keeps a digest of the exact approved job, launch and checkpoint so an interruption before `Running` still leaves a verifiable release. Cancellation remains final for that attempt.

Use the updated Owner and worker binaries together. Older readers cannot use the intermediate format. Upgrading cannot recover an old `Ready` row whose approval was never saved. A missing, changed or stale decision cannot be inferred from the checkpoint. Do not edit records, resend a decision or create replacement work to resolve an uncertain state. Completion alone grants no permission to share a result.

Older jobs can lack the launch digest. If either launch file disappears, a personal pause still cannot run through `serve`. Both the profile worker and the final claim reject a checkpoint with `paused_lease_epoch` or `paused_question` when the personal binding is missing, even if a matching approval survived. A directly enqueued Goal or standalone Plan can still use its Work ID for an ordinary setup or round pause without those markers.

The [Goal approval fixtures](../../harw-cli/src/personal_uia_cycle/launch/approval_process.rs) distinguish two checks. `personal_goal_recovery_fences_stale_writes_and_emits_one_completion` uses synthetic worker outcomes to count durable lifecycle events. `real_personal_goal_resumes_once_after_waiter_death_and_gateway_restart` needs the matching Linux CLI with Onion support in `HARW_DETACHED_TEST_BIN`. It restarts the in-process gateway, discards the CLI reply text and starts two competing worker processes after the same recovery selection. It holds the loopback model response until the competing process exits and checks that the original resumed lease remains active. The worker runs the real claim and verification paths. The [JobStore tests](../../harw-session-store/src/job_store.rs) inject failures before the record replacements for `Ready` and `Running` and exercise competing claims. A physical power failure, gateway process crash and handset approval remain separate checks.

## Read on a device

1. Give each intended reader a current membership and a separately reviewed `ObserveActivity` grant for this exact instance. Use the existing `grant-personal` preview flow with `--observe-activity`. Preserve the other intended permissions in each reviewed grant. A read-only second device does not need SendMessage.
2. On each device select the same authorized Personal UIA over the pinned Client Onion. Transfer the reviewed selector through an authorized channel, then use **Import job reference** in the personal activity panel. Check that the source is WorkDriver. The SDK equivalent is `PersonalUiaSelection::import_work_driver` followed by `AssistantPresentationClient::read_work_driver`.
3. Compare the observed state with the Owner job row, continue the conversation, disconnect one observer, then refresh the other. The observation path cannot start, approve, resume, cancel or publish the job. A lost worker lease can appear as an unknown outcome until a durable result is available.
4. After a gateway restart, independently verify the same coordinator identity and configuration. Use **Reauthorize saved job** when the original reference is still available in memory. A fresh client can import a newly exported current-epoch reference. A changed coordinator key or configuration requires a fresh selection and review.

An Intent Cycle has a different selector and protocol. A WorkDriver read requires a dedicated `assistant.work-driver-activity.v1` OBSERVE-only visit. A missing feature, altered commitment, bare Work ID, absent grant or withdrawn membership must fail. Confirm that a revoked device cannot receive a pending response and that a still-authorized device can continue. Switching jobs in the same UIA must hide the previous status immediately. The protocol releases only verified lifecycle metadata. Candidate files, model output and worker logs remain on the Owner.

## Discuss a completion receipt after explicit review

Return to the original workspace as the local Owner. Use the same originating device A with valid read and send grants. For a successful Personal WorkDriver job, preview its receipt with a short expiry within that grant.

```bash
EXPIRY=$(date -u -d '15 minutes' +%FT%TZ)
grant=(uia memory --device "$PHONE_A" --instance "$INSTANCE" grant-work-result
       --work "$WORK_ID" --fact reviewed-work --expires-at "$EXPIRY"
       --allow-canonical-readership)
harw --home "$STAGE_HOME" --json "${grant[@]}"
```

Check the exact work ID, coordinator epoch, device, model route, fact revision, expiry and `result_preview`. The report contains a receipt digest, review epoch, attempt, job revision and successful completion status. The job still requires separate verification, candidate acceptance and publication checks. The provider can receive this metadata on explicit recall and readers of the conversation can see the response. Only confirm this disclosure after reviewing the preview.

```bash
read -r -s -p 'Reviewed confirmation token: ' TOKEN
harw --home "$STAGE_HOME" --json "${grant[@]}" --confirm "$TOKEN"
unset TOKEN
```

On A send `/recall reviewed-work What did this WorkDriver receipt establish?`. Check the approved statement against the staging provider request, then refresh the canonical history on B using its independent read grant. The observation grant by itself gives B no access to the conversation. WorkDriver output, candidate contents, prompts and paths stay on the Owner. No queued message or automatic model call follows from the receipt grant.

Try a different workspace, a failed or cancelled job, a revoked sender, a different admission or a gateway epoch change between preview and confirmation. Each must prevent disclosure under the old token. Recheck a changed grant or processor before any fresh request. The separate `grant-result` command still requires both a trigger and an Intent Cycle Work ID.

These are acceptance steps. Offline WebSocket tests and controlled JobStore fixtures do not establish live handset or Tor coverage.
