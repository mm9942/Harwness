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

## Read on a device

1. Give each intended reader a current membership and a separately reviewed `ObserveActivity` grant for this exact instance. Use the existing `grant-personal` preview flow with `--observe-activity`. Preserve the other intended permissions in each reviewed grant. A read-only second device does not need SendMessage.
2. On each device select the same authorized Personal UIA over the pinned Client Onion. Transfer the reviewed selector through an authorized channel, then use **Import job reference** in the personal activity panel. Check that the source is WorkDriver. The SDK equivalent is `PersonalUiaSelection::import_work_driver` followed by `AssistantPresentationClient::read_work_driver`.
3. Compare the observed state with the Owner job row, continue the conversation, disconnect one observer, then refresh the other. The observation path cannot start, approve, resume, cancel or publish the job. A lost worker lease can appear as an unknown outcome until a durable result is available.
4. After a gateway restart, independently verify the same coordinator identity and configuration. Use **Reauthorize saved job** when the original reference is still available in memory. A fresh client can import a newly exported current-epoch reference. A changed coordinator key or configuration requires a fresh selection and review.

An Intent Cycle has a different selector and protocol. A WorkDriver read requires a dedicated `assistant.work-driver-activity.v1` OBSERVE-only visit. A missing feature, altered commitment, bare Work ID, absent grant or withdrawn membership must fail. Confirm that a revoked device cannot receive a pending response and that a still-authorized device can continue. Switching jobs in the same UIA must hide the previous status immediately. The protocol releases only verified lifecycle metadata. Candidate files, model output and worker logs remain on the Owner.

These are acceptance steps. Offline WebSocket tests and controlled JobStore fixtures do not establish live handset or Tor coverage.
