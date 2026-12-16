# Personal UIA V0 staging walkthrough

Use this procedure on a disposable Linux gateway and tenant with synthetic data. Record one candidate commit and tree for the CLI, gateway, worker and both APK installations. Link the run to the applicable [acceptance chains](20a-acceptance.md). Android exports the confirmed turn. Only the local Owner admits the cycle. A can send and read conversation history. B can read that history and observe the admitted work.

## Prerequisites

- Use the same Linux Harw build with Onion support for owner commands, Gateway and worker. Use builds that support Personal UIA discovery on the gateway and both Android devices. The Android builds also need work reference export and activity import. Both devices connect to the same pinned Client Onion in the staging profile.
- Run the owner commands as the account that owns the private gateway state. Set `STAGE_HOME` to the absolute path of the dedicated, already configured Harw home. Use the same active profile in both shells and the detached child. Clear an unrelated `HARW_PROFILE` override before starting. The global configuration needs `[session_listener]` with `enabled = true`, `onion = true`, `onion_only = true` and the staging `node_id`. The staging AuthHub must already serve that exact node's identity. The active profile needs an installed UIA definition with a valid display name. Provisioning also expects the existing, private gateway state and enrollment registry. On a fresh staging profile complete gateway and device enrollment before this walkthrough. Set `DEFINITION`, `PROVIDER` and `MODEL` to exact installed IDs. Use a configured HTTP inference route supported by Personal UIA recall and an existing staging provider credential through the configured secret resolver. Both the gateway and the detached worker must be able to resolve the same approved provider, model, destination and staging credential under that profile.
- Enroll and verify both device pins independently. Set `PHONE_A` to the originating Android device ID and `PHONE_B` to the second device ID. Inspect each using `harw --home "$STAGE_HOME" admin membership inspect --device "$PHONE_A"` and the corresponding command for B. Issue both bindings in the disposable tenant using the first binding's opaque `--user` on the second. A needs the gateway's underlying steering permission as well as a Personal UIA SendMessage grant. Keep B read-only with a separate activity grant. Follow the [membership procedure](../../setup/cloud-device-membership.md).
- Use the ordinary local writer root under the active profile. A private writer marker denies this staging workflow. The confirmed submit invokes one detached child of the same installed binary. The gateway and a generic service worker never infer permission from a matching job name. No additional MCP listener is required.
- Use Bash, `jq`, Python 3, GNU `date` and `sha256sum` on the staging host. Run the snippets in one dedicated Bash shell unless a step specifies the second terminal. Stop on any failed command or declined confirmation. Keep exported references, specs and receipts in a private staging directory. Record any diagnostic excerpts without keys, Onion addresses, live identifiers or chat contents.

## Provision and grant access

Use this helper to print each exact preview, wait for an owner decision, then apply those same inputs. `review_from` opens the same file on both invocations for the manual fact case.

```bash
umask 077
RUN=$(mktemp -d)
h() { harw --home "$STAGE_HOME" --json "$@"; }
review_from() {
    local input=$1 preview expected confirmation
    shift
    preview=$(h "$@" < "$input") || return
    expected=$(jq -er 'select(.state == "preview") | .confirmation | strings | select(length > 0)' <<< "$preview") || return
    if [[ "${1-}" == uia && "${2-}" == cycle-personal ]]; then
        jq -e '{work: .work_id, approval: .review.request.approval.request}
               | select((.work | type == "string" and length > 0)
                    and (.approval | type == "string" and length > 0))' \
            <<< "$preview" > "$RUN/cycle-preview.json" || return
    fi
    jq . <<< "$preview" >&2
    printf 'Review scope and paste the confirmation, or press Enter to stop: ' >&2
    IFS= read -r confirmation </dev/tty || return
    [[ "$confirmation" == "$expected" ]] || return 1
    h "$@" --confirm "$confirmation" < "$input"
}
review() { review_from /dev/null "$@"; }
```

### Select an installed definition

```bash
h uia list
harw --home "$STAGE_HOME" provider list
harw --home "$STAGE_HOME" model list
```

Check the [CLI inventory](../../cli.md#personal-uia-harw-uia) for the gateway's Harw home and active profile. Set `DEFINITION` to the exact `definition_id` of a row with a valid `display_name`. A project-only definition is outside this inventory. `selected_for_profile` marks the local default, and any eligible installed UIA can be provisioned. No definition file goes to either phone.

For this fresh staging run, review the owner, tenant, coordinator, device, definition and digest in the preview. Provisioning creates a new canonical conversation and no device grants. Save the returned instance ID. For an existing instance, set `INSTANCE` to its ID and skip the next block. A gateway profile supports up to eight instances for the same issuer, tenant and user. Use `--instance` to distinguish them even if names match.

```bash
review uia provision-personal --device "$PHONE_A" --definition "$DEFINITION" > "$RUN/instance.json"
INSTANCE=$(jq -er 'select(.state == "provisioned" and .device_grant_created == false) | .instance_id | strings | select(length > 0)' "$RUN/instance.json")
```

Review the exact route before confirming. The model command stores metadata with `runtime_verified: false`.

```bash
review uia configure-personal-model --device "$PHONE_A" --instance "$INSTANCE" \
    --provider-id "$PROVIDER" --model-id "$MODEL"
```

In a second terminal, set the same `STAGE_HOME` and active profile. If the staging gateway was already running, stop it before starting this command so it mounts the current instance and route.

```bash
harw --home "$STAGE_HOME" gateway
```

### Verify device access independently

Wait for the intended Client Onion listener and Personal UIA mount. The history, send and activity grants below require the profile's durable coordinator epoch. Check both pinned connections. On each phone open **Personal UIA** (**Persönliche UIA**) from either home tab. Before granting access, verify that the newly provisioned instance is absent from the live list under **On the server** (**Auf dem Server**).

```bash
SEND_EXPIRES=$(date -u -d '2 hours' +%FT%TZ)
review uia grant-personal --device "$PHONE_A" --instance "$INSTANCE" \
    --expires-at "$SEND_EXPIRES" --read-conversation --send-messages
```

Reopen the chooser on both devices. Only A should see the new instance. Next review the independent grant for B. Each grant includes `Discover` and replaces the previous permission set for that device and instance.

```bash
review uia grant-personal --device "$PHONE_B" --instance "$INSTANCE" \
    --expires-at "$SEND_EXPIRES" --read-conversation --observe-activity
h uia capabilities --device "$PHONE_A" --instance "$INSTANCE" --purpose converse
```

### Choose on Android without importing a file

Exercise **Personal UIA** from both home tabs. If a saved message receipt needs verification, recover its status before changing server selections. Keep the staging gateway running through the later work reference export and submission so its epoch stays current.

- **On this device** (**Auf diesem Gerät**) lists definitions installed on this phone. With no chat or draft open, tap a local definition. Verify that a new, unsent local draft has that UIA selected, even when starting from the server tab. Check that no message was sent. Leave the draft and return to the chooser.
- **On the server** (**Auf dem Server**) lists mounted personal instances available to this device. On each phone tap the intended row to verify it again with the pinned gateway. Verify the same approved name and conversation on both devices. Each device authenticates independently. The issuer, tenant, user, instance, coordinator pin and epoch determine the selected scope.
- On A choose **Open conversation for writing** and send a plain test message. If the outcome is uncertain, use **Check message status** before sending anything again. Use **Read latest messages** on both devices to confirm the same user message and reply. Verify that B cannot write.

### Diagnose a missing server choice

| Observation | Operator check |
|---|---|
| The definition appears only in `uia list` | Confirm the owner provisioned an instance for this definition and the gateway mounted it. For a single matching instance, `h uia capabilities --device "$PHONE_A" --purpose converse` reports `.instance.instance_id`. For several, pass `--instance` with the saved provisioning ID. |
| Server choices are unavailable | Check that the selected profile is online over the pinned Client Onion, both builds support `assistant.discovery.v1` and the gateway started with Personal UIA mounted. An unavailable lookup gives no evidence that the authorized list is empty. |
| A fresh lookup succeeds but the expected row is missing | Recheck the device's current membership, tenant, user and pin, the exact instance, grant expiry and revocation. Check that the mounted definition still matches the approved digest and has a safe display name. A renewed grant needs a fresh review with all intended permissions. |
| A row appears offline or cannot open for writing | Check `configured_conversation` in the capabilities output, the approved route, provider credentials and the current gateway mount. A visible row proves discovery only. Check history and send grants and the device's gateway permissions separately. |

For optional diagnostics or a legacy SDK selector, the owner can verify a current discovery grant against the exact device binding and export the reference privately. An export cannot verify the phone’s live connection or a provider response. Skip both exports for the Android picker. Work and job references in the following sections serve separate purposes.

```bash
h uia export-personal-reference --device "$PHONE_A" --instance "$INSTANCE" > "$RUN/uia-a.json"
h uia export-personal-reference --device "$PHONE_B" --instance "$INSTANCE" > "$RUN/uia-b.json"
```

## Recall one fact and export a work origin

```bash
FACT_EXPIRES=$(date -u -d '30 minutes' +%FT%TZ)
printf '%s\n' 'The staging fixture marker is amber-oxide-472.' > "$RUN/fact.txt"
review_from "$RUN/fact.txt" uia memory --device "$PHONE_A" --instance "$INSTANCE" grant \
    --fact staging-marker --expires-at "$FACT_EXPIRES" --allow-canonical-readership
```

Before any recall, send an ordinary question about the marker without writing its value into the chat. The request gets no mounted fact. Then send `/recall staging-marker What is the staging fixture marker?` on A. The named fact is eligible only for that explicit, authorized turn. Its contents can appear in the model's answer and become visible to all authorized readers of the canonical conversation. For [AC-07](20a-acceptance.md#ac-07), use an inspectable staging provider. Record redacted assertions that the ordinary request lacked the marker, the explicit request carried the approved marker to the selected destination, and the provider answered. The answer alone cannot prove disclosure.

Next, on A send exactly the following text as a new ordinary message, without quotes, extra whitespace or a recall prefix. Wait for a confirmed user message and reply, and immediately choose **Export work reference** before sending another message or changing selections. Transfer the resulting `harw-owner-work-reference.json` privately to `$RUN/source.json`. Use the export from the originating Android device.

```text
Check the project README for the Usage heading.
```

## Admit one detached read-only occurrence

Create a synthetic workspace outside the gateway home. Verify the exact canonical directory and trust it. Keep the workspace unchanged after approval. Generate a fresh trigger and relative due/expiry window immediately before review.

```bash
mkdir "$RUN/workspace"
WORKSPACE=$(cd "$RUN/workspace" && pwd -P)
printf '# Fixture\n\n## Usage\n\nSynthetic staging data.\n' > "$WORKSPACE/README.md"
sha256sum "$WORKSPACE/README.md" > "$RUN/workspace.sha256"
harw --home "$STAGE_HOME" project trust "$WORKSPACE"
harw --home "$STAGE_HOME" project status "$WORKSPACE"
TRIGGER=$(python3 -c 'from uuid import uuid4; print("staging-readme-" + uuid4().hex)')
python3 - "$WORKSPACE" "$TRIGGER" > "$RUN/cycle.json" <<'PY'
import datetime as dt
import json
import sys

now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
json.dump({
    "trigger_id": sys.argv[2],
    "workspace": sys.argv[1],
    "due_at": (now - dt.timedelta(seconds=10)).isoformat(),
    "expires_at": (now + dt.timedelta(minutes=20)).isoformat(),
    "token_budget": 2048,
    "cycle": {
        "schema_version": 1,
        "objective": "Check the project README for the Usage heading.",
        "read_targets": {"readme": "README.md"},
        "acceptance": {"heading": {"target": "readme", "must_contain": ["## Usage"]}},
        "limits": {
            "max_transitions": 8, "max_chain_depth": 0, "max_spawn_depth": 0,
            "max_parallel_segments": 1, "max_stall_transitions": 2,
        },
    },
}, sys.stdout, indent=2)
PY
review uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" submit \
    --source "$RUN/source.json" --spec "$RUN/cycle.json" > "$RUN/admission.json"
WORK=$(jq -er 'select(.state == "admitted") | .activity.work_id | strings | select(length > 0)' "$RUN/admission.json")
jq -e --arg trigger "$TRIGGER" --arg work "$WORK" \
    '.activity.trigger_id == $trigger and .activity.work_id == $work' "$RUN/admission.json"
test "$WORK" = "$(jq -er .work "$RUN/cycle-preview.json")"
```

The preview displays the exact workload and proposed Work ID. Before approval, `recover` for that ID should find no admitted occurrence. The spec's objective must match the original Android message bytes. The JSON source includes the exact request and completed user/assistant item IDs, text digest, instance, configuration revision and coordinator epoch. Keep the unmodified export as a regular file. It must resolve the original receipt for A under the current coordinator epoch and configuration. If the approval window expires before confirmation, review fresh inputs. If the confirm response is missing, recover the original Work ID from the saved preview before deciding on any further operation.

After approval, inspect the launch disposition and recover the same admitted job.

```bash
jq -er .launch "$RUN/admission.json"
h uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" recover \
    --trigger "$TRIGGER" --work "$WORK" > "$RUN/status.json"
jq -er .status.state "$RUN/status.json"
```

`requested` records a successful process spawn. Wait for the worker claim or terminal result. Exact confirmed replay within the original admission window and epoch may return `not_requested` with the same Work ID. After a lost acknowledgment or an `uncertain`, `spawn_failed` or `already_recorded` disposition, recover the existing occurrence first. If the owner explicitly decides to replace an unused ticket for a pristine `ready` job with no prior attempt or lease, run the following command. Skip it on the ordinary successful path. The launch lock fences a delayed child holding a replaced ticket before it can claim work or contact the model.

```bash
h uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" launch \
    --trigger "$TRIGGER" --work "$WORK"
```

Use a staging provider that holds only the first worker response and can still answer the foreground chat. Once the worker has claimed the job and reached this barrier, recover the original job and export its exact selector for B.

```bash
cycle=(uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE")
h "${cycle[@]}" recover --trigger "$TRIGGER" --work "$WORK" > "$RUN/held.json"
jq -e --arg work "$WORK" '.status.work_id == $work and .status.state == "running" and .result == null' "$RUN/held.json"
h "${cycle[@]}" export --trigger "$TRIGGER" --work "$WORK" > "$RUN/held-activity.json"
```

Transfer `held-activity.json` privately to B and choose **Import job reference**. Require **Intent Cycle · Running**. On A send an unrelated message and confirm its reply before releasing the worker. Record the ordering, the foreground item pair and the unchanged worker attempt from the authorized fixture. A has no ObserveActivity grant. Check denial on Android A separately from the authorized local Owner command.

Force-stop A and restart only the staging gateway process while leaving the detached worker alive. A service manager that stops an entire control group can terminate both processes. Check their PIDs separately. Record the new coordinator epoch and reverify the selected UIA with the pinned identity. Confirm that work under the previous epoch can only continue with current membership, model route, original tenant, workspace, grant, job and lease. A changed pin or withdrawn authorization must block access. Release the worker after verifying the restart. On A reopen the pinned profile, choose **Verify selection again** and, after an epoch mismatch, **Reauthorize saved assistant after restart**. If the run finishes too quickly for this exercise, use a delayed test provider with the same staging procedure and a new approved occurrence.

## Recover, observe and review the result

On the owner CLI recover the original occurrence and export its exact status reference. Use A's device and the same instance and IDs for both owner operations.

```bash
h "${cycle[@]}" recover --trigger "$TRIGGER" --work "$WORK" > "$RUN/status.json"
jq '{work_id: .activity.work_id, epoch: .activity.instance.coordinator.epoch, status, result}' "$RUN/status.json"
h "${cycle[@]}" export --trigger "$TRIGGER" --work "$WORK" > "$RUN/activity.json"
sha256sum -c "$RUN/workspace.sha256"
```

On B reverify the same assistant after reconnect. Use **Reauthorize saved job** for the retained reference after the epoch change. After Android process death, reimport the fresh `activity.json` with **Import job reference**. Choose **Check job status**. Compare the Work ID in the selector to the CLI and the projected state to the [native observation](../../../mobile/rust/src/core/personal_uia/activity.rs). Reading it must start no work. For this fixture require **Intent Cycle · Completed**, **Verified criteria: 1** and **Awaiting owner acceptance**. A missing, failed or blocked result remains a separate state and is not completion evidence.

Refresh `status.json` with the same recover command. Check the durable terminal state and verified result before reviewing disclosure.

```bash
h "${cycle[@]}" recover --trigger "$TRIGGER" --work "$WORK" > "$RUN/status.json"
jq -e --slurpfile first "$RUN/admission.json" --slurpfile selector "$RUN/activity.json" '
    $first[0].activity as $before
    | .activity == $selector[0]
      and (.activity | del(.instance.coordinator.epoch)) == ($before | del(.instance.coordinator.epoch))
      and .activity.instance.coordinator.epoch > $before.instance.coordinator.epoch
      and .status.work_id == $before.work_id and .status.state == "completed"
      and .status.revision > 0 and .result.attempt_epoch == 1 and .result.sequence > 0
      and .result.verified_criteria == 1 and .result.requires_owner_acceptance == true
' "$RUN/status.json"
```

Review the result disclosure on the owner CLI. Choose a future expiry no later than A's current SendMessage grant. This action reads the verified metadata report directly from the exact occurrence.

```bash
RESULT_EXPIRES=$(date -u -d '15 minutes' +%FT%TZ)
review uia memory --device "$PHONE_A" --instance "$INSTANCE" grant-result \
    --trigger "$TRIGGER" --work "$WORK" --fact staging-result \
    --expires-at "$RESULT_EXPIRES" --allow-canonical-readership
```

Before confirming, compare the preview’s `result_source` to the original trigger and Work ID. Match its `result_preview` to the recorded attempt, checkpoint and verified count. After confirmation, on A send `/recall staging-result What was verified, and what decision is still pending?` Record a redacted provider assertion for the approved report. The approved report contains the verified criteria count and completion proposal reference. It carries no workspace path, job input, transcript or artifact contents. Disclosure approval allows the report into the named conversation. Owner acceptance of the proposed completion remains outstanding. After A sees the committed reply, use **Read latest messages** on B to check that same reply. B uses its separate ReadConversation grant. Starting a new recall turn on B would require both a SendMessage grant and a separate disclosure approved for B.

### Lost worker after claim

Use a new approved occurrence with a delayed staging worker. Terminate only that test worker after it claims the job. Once its lease expires, repeated checks on the CLI and B must report an unknown outcome (`.status.state == "outcome_unknown"` in CLI JSON). Compare CLI `.status.work_id` and `.status.revision` with the authorized [wire reply](../../../harw-protocol/src/uia/activity_wire.rs) fields `work_id` and `job_revision`. B displays the Intent Cycle state and update time. Only the separate WorkDriver view displays a job revision. Use the worker ledger for the attempt identity. There must be no second claim, relaunch or releasable result. A delayed response at the same revision cannot restore the running indicator. Record a separate result if an installed reconciler has already committed a terminal state.

### Lost foreground acknowledgment

Run this as a separate exercise after the happy path. A gateway restart invalidates an earlier work-origin export for new admissions. If returning to the main procedure, freshly authorize the current selection on A and export from another directly confirmed turn. Interrupt the reply to A after the gateway commits the reply. Keep A’s pending receipt, stop only the staging gateway and restart it with the same profile. Reauthorize the saved selection on A and explicitly check the message status. Require a confirmed pair with no work export on A. Compare exact message and reply IDs on the new read-only link using the [receipt fixture](../../../harw-cli/src/personal_uia_cycle/launch/onion_overlap.rs) or an authorized transport assertion. The Android history view shows text and role. Verify one committed pair on B and one original provider call. The recovered receipt can only be used to read status. Use a fresh, directly confirmed message for any new work export.

A server without the historical receipt extension must decline the cross-epoch lookup. An unchanged epoch can still use the existing status method. Require a fresh read grant and the same user, device, instance, pinned coordinator, route and configuration. An absent completion marker gives an unknown outcome. Refuse a different message digest or configuration. None of these cases can cause an automatic resend.

## Interrupted admission

The review helper saves only the two identifiers required for recovery in the private staging directory. If the confirmation reply is lost, first use the original Work ID from that file with `recover`. An interrupted write between the durable trigger outbox and the JobStore requires a separate read-only diagnostic.

```bash
WORK=$(jq -er .work "$RUN/cycle-preview.json")
APPROVAL=$(jq -er .approval "$RUN/cycle-preview.json")
h uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" recover-pending \
    --trigger "$TRIGGER" --work "$WORK" --approval-id "$APPROVAL" --source "$RUN/source.json"
```

Expect `.state == "pending_admission"`, `.pending.work_id` equal to the preview and the historical `.pending.original_fence` only when the exact authorized handoff exists and no job had been stored at the time of the read. Repeat the read and check that the outbox and jobs have not changed. Losing the response does not authorize a new occurrence or an automatic retry. A missing, changed or revoked reference must disclose no pending state.

## Evidence and negative cases

- Record the planned and admitted Work IDs, the unchanged workspace fixture, the recovered status revision and final attempt/checkpoint, B's authenticated status projection, and the explicit result disclosure revision. Keep the provider assertions for ordinary chat, named recall and approved result disclosure with the same run. Keep released APK or live deployment evidence separate.
- Use a copy of the spec with a different objective, an untrusted workspace, a stale confirmation or a source from another device or instance. Submit must refuse the changed request and leave the original occurrence unchanged. A missing or mismatched trigger/Work ID pair must yield no observation or result disclosure.
- B's activity observation is independent of send rights. An ungranted device or selection must fail even with a copy of the reference. Try a synthetically unknown fact before testing revocation. Confirm the recall refusal without provider dispatch. A previously recorded answer may still be read under existing conversation rights.
- After checking the result, run `review uia memory --device "$PHONE_A" --instance "$INSTANCE" revoke --fact staging-result`, then repeat that explicit recall on A. Check that B can still read A's previously committed reply with its current conversation grant. Run `review uia revoke-personal --device "$PHONE_B" --instance "$INSTANCE"` and verify B's later status lookup is denied. Reopen the chooser on each phone. A fresh server list must omit the revoked instance on B while A can still select it under its own current grant. Expiration also ends the relevant grant. Neither revocation rolls back replies already committed to the conversation. Restart the gateway again and freshly verify the same pinned selection on A. Repeat the revoked recall on A and attempt to check the original work on B. Both must still fail.

## Source fixtures and evidence limits

From the repository root, run these disposable Linux fixtures for the same source revision with cached dependencies.

```bash
cargo test --locked --offline -p harw-cli --lib --features onion exact_owner_cycle_is_admitted_once_and_reattaches_after_epoch_restart
cargo test --locked --offline -p harw-cli --lib --features onion detached_personal_cycle_consumes_one_ticket_and_persists_verified_completion
env -u HARW_PROFILE cargo test --locked --offline -p harw-cli --lib --features onion personal_recall_rechecks_the_exact_fact_before_model_dispatch_without_tor
```

These fixtures cover the exact admission ledger, one-use worker ticket and loopback provider bytes. The first worker fixture substitutes a launch function. In `fc9e073f` the [live cycle overlap fixture](../../../harw-cli/src/personal_uia_cycle/launch/end_to_end_tests.rs) exports the SDK receipt of a real conversation turn. It adds CLI disclosure approval after worker completion, an explicit post-restart recall, provider byte checks and a separate read-only history comparison. The [recall fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests.rs) also checks discovery and exact selection on separate devices, an ungranted member and a coordinator restart. Both require their own recorded runs and handset acceptance. For Plan or Goal work follow [the separate WorkDriver receipt procedure](../../design/personal-uia-workdriver-observation.md#discuss-a-completion-receipt-after-explicit-review). For an actual detached process, set `HARW_BIN` to the absolute path of the matching Linux CLI built with `onion`. The five ignored Onion fixtures use temporary real Tor publishers and require Tor reachability even when Cargo resolves dependencies offline.

```bash
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cli_survives_submit_process_exit -- --ignored
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_killed_cycle_worker_is_not_replayed_after_coordinator_recovery -- --ignored --test-threads=1
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cycle_retains_its_lease_through_signed_client_cutover -- --ignored --test-threads=1
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cycle_continues_through_parallel_personal_onion_chat_and_host_restart -- --ignored
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cycle_recovers_its_origin_after_losing_the_personal_submit_ack -- --ignored --test-threads=1
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_goal_worker_continues_through_parallel_personal_onion_chat -- --ignored --test-threads=1
env -u HARW_PROFILE cargo test --locked --offline -p harw-cli --lib --features onion live_onion_personal_submit_only_discloses_the_exact_approved_recall -- --ignored
```

In the lost-acknowledgment case, require another client to see the durable origin before discarding the first client’s pending reply. Resolve that origin by status, use its exact receipt and verify only one worker starts. See [the recorded Tor run](04b-gateway-evidence.md#lost-acknowledgment-and-dual-source-checks-on-2207eb13).

Record whether each filter executed a test. Treat the cases as source fixtures until the exact run is recorded. Physical Android behavior requires the [handset exercise](android-walkthrough.md).

For a separately approved Plan or Goal job, follow [WorkDriver observation](../../design/personal-uia-workdriver-observation.md). Its reference and status method are scoped to that admission.

V0 here covers one owner-reviewed read-only occurrence with a named reference, bounded status and explicit recall. Full CLI/TUI/Web conversation parity, automatic scheduling, general memory search, arbitrary job/log access and automatic owner acceptance are outside this walkthrough.
