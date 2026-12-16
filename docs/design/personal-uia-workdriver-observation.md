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

## Recover a parked Goal on the Owner

In the original trusted workspace, inspect the current request privately. The local review may include lease and completion details. Keep its output off the observing device.

```bash
harw --home "$STAGE_HOME" jobs show "$WORK_ID"
```

Check the exact Goal and the question in the blocking completion. A parked job has state `Blocked`, no active lease and a durable checkpoint for its last lease epoch. The waiting process releases the profile worker lane. If you choose to approve, answer the current question once. The note is stored and may be sent to the approved model.

```bash
harw --home "$STAGE_HOME" jobs approve "$WORK_ID" --note "$REVIEWED_ANSWER"
```

If the reply is lost, inspect the job again before taking any action. Approval addresses the Work ID and the current blocked state. It has no client-supplied revision or acknowledgment token. A repeat fails while the job is `Ready`, running or completed. Another pause of that same job needs a fresh review because a delayed command could answer its new question.

A surviving waiter can continue after a gateway restart. If it died while parked, approval can leave the job `Ready`. Reopen the original personal work session after approval to run its recovery scan.

```bash
harw --home "$STAGE_HOME" uia work --device "$PHONE_A" --instance "$INSTANCE"
```

The scan checks eligible work in the selected workspace and Personal UIA. A replacement must match the admitted launch, original device membership, route, checkpoint and operator release within the original time budget. It keeps the Work ID and logical attempt 1, with a new lease epoch. A lost running lease can leave `outcome_unknown`. A retry cannot inherit the original personal approval.

The Owner writes the `Ready` row and the approval record separately. A failure between those writes can leave a row that cannot resume. Missing, stale or foreign evidence prevents continuation. Only the latest release is recorded. Do not edit the records, resend the decision or create replacement work to resolve an uncertain state. Completion alone grants no permission to share a result.

The [Goal approval fixtures](../../harw-cli/src/personal_uia_cycle/launch/approval_process.rs) distinguish two checks. `personal_goal_recovery_fences_stale_writes_and_emits_one_completion` uses synthetic worker outcomes to count durable lifecycle events. `real_personal_goal_resumes_once_after_waiter_death_and_gateway_restart` needs the matching Linux CLI with Onion support in `HARW_DETACHED_TEST_BIN`. It restarts the in-process gateway, discards the CLI reply text and starts two competing worker processes after the same recovery selection. It holds the loopback model response until the competing process exits and checks that the original resumed lease remains active. The worker runs the real claim and verification paths. This leaves handset approvals, a gateway process crash and interruption between the two approval writes as separate checks.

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
