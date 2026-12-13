# Personal UIA V0 staging walkthrough

Use this procedure on a disposable Linux gateway and tenant with synthetic data. The commands follow the current source for PR #180. Record the results against the CLI, gateway and Android build revisions actually used.

## Prerequisites

- Use the same Linux Harw build with Onion support for owner commands, Gateway and worker. Use two Android builds with Personal UIA selection, work reference export and activity import. Both devices connect to the same pinned Client Onion in the staging profile.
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

h uia list
harw --home "$STAGE_HOME" provider list
harw --home "$STAGE_HOME" model list
review uia provision-personal --device "$PHONE_A" --definition "$DEFINITION" > "$RUN/instance.json"
INSTANCE=$(jq -er 'select(.state == "provisioned") | .instance_id | strings | select(length > 0)' "$RUN/instance.json")
review uia configure-personal-model --device "$PHONE_A" --instance "$INSTANCE" \
    --provider-id "$PROVIDER" --model-id "$MODEL"
```

In a second terminal, set the same `STAGE_HOME` and use the same active profile. If the staging gateway was already running during provisioning, stop it before starting this command.

```bash
harw --home "$STAGE_HOME" gateway
```

Wait for the intended Client Onion listener and Personal UIA mount. The grant operations below require the profile's durable coordinator epoch. Confirm readiness by connecting with both pinned devices and opening their authorized UIA views before proceeding to work.

```bash
SEND_EXPIRES=$(date -u -d '2 hours' +%FT%TZ)
review uia grant-personal --device "$PHONE_A" --instance "$INSTANCE" \
    --expires-at "$SEND_EXPIRES" --read-conversation --send-messages
review uia grant-personal --device "$PHONE_B" --instance "$INSTANCE" \
    --expires-at "$SEND_EXPIRES" --read-conversation --observe-activity
h uia capabilities --device "$PHONE_A" --instance "$INSTANCE" --purpose converse
```

Provisioning allocates a fresh instance and canonical session. The model command stores the approved route. Keep the staging gateway running through the Android export and submission so its epoch stays current. `uia list` inventories installed definitions. `uia capabilities --purpose converse` describes the configured conversation surface. Neither command enumerates authorized remote instances or verifies that the provider answered.

```bash
h uia export-personal-reference --device "$PHONE_A" --instance "$INSTANCE" > "$RUN/uia-a.json"
h uia export-personal-reference --device "$PHONE_B" --instance "$INSTANCE" > "$RUN/uia-b.json"
```

On each Android device open the **Personal UIA** shortcut on the pinned Onion profile and use **Choose personal UIA reference** with its reference file. Verify the same installed name and conversation on both devices. A uses **Open conversation for writing** and sends a plain test message. Use **Read latest messages** to confirm the reply on both devices. If A sees an uncertain outcome, use **Check message status** before sending anything again. B has no send authority. Reference files are selectors. Each client must authenticate and present its own current grant. The issuer, tenant, user, instance, coordinator pin and epoch determine the selected scope.

## Recall one fact and export a work origin

```bash
FACT_EXPIRES=$(date -u -d '30 minutes' +%FT%TZ)
printf '%s\n' 'The staging fixture marker is amber-oxide-472.' > "$RUN/fact.txt"
review_from "$RUN/fact.txt" uia memory --device "$PHONE_A" --instance "$INSTANCE" grant \
    --fact staging-marker --expires-at "$FACT_EXPIRES" --allow-canonical-readership
```

Before any recall, send an ordinary question about the marker without writing its value into the chat. The request gets no mounted fact. Then send `/recall staging-marker What is the staging fixture marker?` on A. The named fact is eligible only for that explicit, authorized turn. Its contents can appear in the model's answer and become visible to all authorized readers of the canonical conversation. Use a sanitized provider fixture or request audit if you need to prove which bytes reached the provider. The answer alone cannot prove disclosure.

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

Record the launch disposition and Work ID before closing Android. While a controlled step is delayed, send an unrelated chat on A, confirm its reply and verify the worker has its original attempt. Force-stop A and restart only the staging gateway process while leaving the detached worker alive. A service manager that stops an entire control group can terminate both processes. Check their PIDs separately. Record the new coordinator epoch and reverify the selected UIA with the pinned identity. Confirm that work under the previous epoch can only continue with current membership, model route, original tenant, workspace, grant, job and lease. A changed pin or withdrawn authorization must block access. If the run finishes too quickly for this exercise, use a delayed test provider with the same staging procedure and a new approved occurrence.

## Recover, observe and review the result

On the owner CLI recover the original occurrence and export its exact status reference. Use A's device and the same instance and IDs for both owner operations.

```bash
cycle=(uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE")
h "${cycle[@]}" recover --trigger "$TRIGGER" --work "$WORK" > "$RUN/status.json"
jq '{work_id: .activity.work_id, epoch: .activity.instance.coordinator.epoch, status, result}' "$RUN/status.json"
h "${cycle[@]}" export --trigger "$TRIGGER" --work "$WORK" > "$RUN/activity.json"
sha256sum -c "$RUN/workspace.sha256"
```

On B choose that same Personal UIA selection, use **Import job reference**, then **Check job status**. Record the Work ID from the imported reference and the projected state. The native reader checks the Work ID. The Android view displays lifecycle information only. Reading it must start no work. For a successful verified result, expect **Completed**, **Verified criteria** and **Awaiting owner acceptance**. After reconnect, check the saved reference again. Use **Reauthorize saved job** if the current selection needs reauthorization. A missing, failed or blocked result remains a separate state and is not completion evidence.

Refresh `status.json` with the same recover command. Check the durable terminal state and verified result before reviewing disclosure.

```bash
jq -e '.status.state == "completed" and .result.requires_owner_acceptance == true' "$RUN/status.json"
```

Review the result disclosure on the owner CLI. Choose a future expiry no later than A's current SendMessage grant. This action reads the verified metadata report directly from the exact occurrence.

```bash
RESULT_EXPIRES=$(date -u -d '15 minutes' +%FT%TZ)
review uia memory --device "$PHONE_A" --instance "$INSTANCE" grant-result \
    --trigger "$TRIGGER" --work "$WORK" --fact staging-result \
    --expires-at "$RESULT_EXPIRES" --allow-canonical-readership
```

On A send `/recall staging-result What was verified, and what decision is still pending?` The approved report contains the verified criteria count and completion proposal reference. It carries no workspace path, job input, transcript or artifact contents. Disclosure approval allows the report into the named conversation. Owner acceptance of the proposed completion remains outstanding. After A sees the committed reply, use **Read latest messages** on B to check that same reply. B uses its separate ReadConversation grant. Starting a new recall turn on B would require both a SendMessage grant and a separate disclosure approved for B.

### Lost worker after claim

Use a new approved occurrence with a delayed staging worker. Terminate only that test worker after it claims the job. Once its lease expires, repeated checks on the CLI and B must report an unknown outcome (`.status.state == "outcome_unknown"` in CLI JSON). Compare the work ID and job revision on both projections. Use the authorized fixture's worker/ledger evidence for the attempt identity. There must be no second claim, relaunch or releasable result. A delayed response at the same revision cannot restore the running indicator. Record a separate result if an installed reconciler has already committed a terminal state.

### Lost foreground acknowledgment

Run this as a separate exercise after the happy path. A gateway restart invalidates an earlier work-origin export for new admissions. If returning to the main procedure, freshly authorize the current selection on A and export from another directly confirmed turn. Interrupt the reply to A after the gateway commits the reply. Keep A’s pending receipt, stop only the staging gateway and restart it with the same profile. Reauthorize the saved selection on A and explicitly check the message status. Require the exact message and reply IDs on the new read-only link. Verify a single committed pair on B and one original provider call. The recovered receipt can only be used to read status. Use a fresh, directly confirmed message for any new work export.

A server without the historical receipt extension must decline the cross-epoch lookup. An unchanged epoch can still use the existing status method. Require a fresh read grant and the same user, device, instance, pinned coordinator, route and configuration. An absent completion marker gives an unknown outcome. Refuse a different message digest or configuration. None of these cases can cause an automatic resend.

## Interrupted admission

The review helper saves only the two identifiers required for recovery in the private staging directory. If the confirmation reply is lost, first use the original Work ID from that file with `recover`. An interrupted write between the durable trigger outbox and the JobStore requires a separate read-only diagnostic.

```bash
WORK=$(jq -er .work "$RUN/cycle-preview.json")
APPROVAL=$(jq -er .approval "$RUN/cycle-preview.json")
h uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" recover-pending \
    --trigger "$TRIGGER" --work "$WORK" --approval "$APPROVAL" --source "$RUN/source.json"
```

Expect `.state == "pending_admission"`, `.pending.work_id` equal to the preview and the historical `.pending.original_fence` only when the exact authorized handoff exists and no job had been stored at the time of the read. Repeat the read and check that the outbox and jobs have not changed. Losing the response does not authorize a new occurrence or an automatic retry. A missing, changed or revoked reference must disclose no pending state.

## Evidence and negative cases

- Record the planned and admitted Work IDs, the unchanged workspace fixture, the recovered status revision and final attempt/checkpoint, B's authenticated status projection, and the explicit result disclosure revision. Where possible capture an authorized fixture assertion that the named recall reached the configured provider and plain chat did not attach it. Keep released APK or live deployment evidence separate.
- Use a copy of the spec with a different objective, an untrusted workspace, a stale confirmation or a source from another device or instance. Submit must refuse the changed request and leave the original occurrence unchanged. A missing or mismatched trigger/Work ID pair must yield no observation or result disclosure.
- B's activity observation is independent of send rights. An ungranted device or selection must fail even with a copy of the reference. Try a synthetically unknown fact before testing revocation. Confirm the recall refusal without provider dispatch. A previously recorded answer may still be read under existing conversation rights.
- After checking the result, run `review uia memory --device "$PHONE_A" --instance "$INSTANCE" revoke --fact staging-result`, then repeat that explicit recall on A. Check that B can still read A's previously committed reply with its current conversation grant. Run `review uia revoke-personal --device "$PHONE_B" --instance "$INSTANCE"` to verify B's later status lookup is denied. Expiration also ends the relevant grant. Neither revocation rolls back replies already committed to the conversation. Restart the gateway again and freshly verify the same pinned selection on A. Repeat the revoked recall on A and attempt to check the original work on B. Both must still fail.

## Source fixtures and evidence limits

From the repository root, run these disposable Linux fixtures for the same source revision with cached dependencies.

```bash
cargo test --locked --offline -p harw-cli --lib --features onion exact_owner_cycle_is_admitted_once_and_reattaches_after_epoch_restart
cargo test --locked --offline -p harw-cli --lib --features onion detached_personal_cycle_consumes_one_ticket_and_persists_verified_completion
env -u HARW_PROFILE cargo test --locked --offline -p harw-cli --lib --features onion personal_recall_rechecks_the_exact_fact_before_model_dispatch_without_tor
```

These fixtures cover the exact admission ledger, one-use worker ticket and loopback provider bytes. The first worker fixture substitutes a launch function. For an actual detached process, set `HARW_BIN` to the absolute path of the matching Linux CLI built with `onion`. The three ignored Onion fixtures use temporary real Tor publishers and require Tor reachability even when Cargo resolves dependencies offline.

```bash
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cli_survives_submit_process_exit -- --ignored
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_detached_cycle_continues_through_parallel_personal_onion_chat_and_host_restart -- --ignored
HARW_DETACHED_TEST_BIN="$HARW_BIN" cargo test --locked --offline -p harw-cli --lib --features onion real_goal_worker_continues_through_parallel_personal_onion_chat -- --ignored --test-threads=1
env -u HARW_PROFILE cargo test --locked --offline -p harw-cli --lib --features onion live_onion_personal_submit_only_discloses_the_exact_approved_recall -- --ignored
```

Record whether each filter executed a test. Treat the cases as source fixtures until the exact run is recorded. Physical Android behavior requires the [handset exercise](android-walkthrough.md).

For a separately approved Plan or Goal job, follow [WorkDriver observation](../../design/personal-uia-workdriver-observation.md). Its reference and status method are scoped to that admission.

V0 here covers one owner-reviewed read-only occurrence with a named reference, bounded status and explicit recall. Full CLI/TUI/Web conversation parity, automatic scheduling, general memory search, arbitrary job/log access and automatic owner acceptance are outside this walkthrough.
