# Personal UIA V0 staging walkthrough

Use this procedure on a disposable Linux gateway and tenant with synthetic data. The commands follow the current source for PR #180. Record the results against the CLI, gateway and Android build revisions actually used.

## Prerequisites

- Use the same Linux Harw build with Onion support for owner commands, Gateway and worker. Use two Android builds with Personal UIA selection, work reference export and activity import. Both devices connect to the same pinned Client Onion in the staging profile.
- Run the owner commands as the account that owns the private gateway state. Set `STAGE_HOME` to the dedicated, already configured Harw home. Its active profile needs the staging gateway identity, a valid local Coordinator pin and an installed named UIA definition. Set `DEFINITION`, `PROVIDER` and `MODEL` to exact installed IDs. Use a configured HTTP inference route supported by Personal UIA recall and an existing staging provider credential through the configured secret resolver. The worker needs its own working provider configuration in that same profile.
- Enroll and verify both device pins independently. Set `PHONE_A` to the originating Android device ID and `PHONE_B` to the second device ID. Inspect each using `harw --home "$STAGE_HOME" admin membership inspect --device "$PHONE_A"` and the corresponding command for B. Issue both bindings in the disposable tenant using the first binding's opaque `--user` on the second. A needs the gateway's underlying steering permission as well as a Personal UIA SendMessage grant. Keep B read-only with a separate activity grant. Follow the [membership procedure](../../setup/cloud-device-membership.md).
- Use the ordinary local writer root under the active profile. A private writer marker denies this staging workflow. The confirmed submit invokes one detached child of the same installed binary. The gateway and a generic service worker never infer permission from a matching job name. No additional MCP listener is required.
- Use Bash, `jq`, Python 3 and GNU `date` on the staging host. Keep exported references, specs and receipts in a private staging directory. Record any diagnostic excerpts without keys, Onion addresses, live identifiers or chat contents.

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
    if [[ "${2-}" == cycle-personal && $(jq -r '.state' <<< "$preview") == preview ]]; then
        jq -e '{work: .work_id, approval: .review.request.approval.request}' <<< "$preview" > "$RUN/cycle-preview.json" || return
    fi
    jq . <<< "$preview" >&2
    expected=$(jq -er .confirmation <<< "$preview") || return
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
INSTANCE=$(jq -er .instance_id "$RUN/instance.json")
review uia configure-personal-model --device "$PHONE_A" --instance "$INSTANCE" \
    --provider-id "$PROVIDER" --model-id "$MODEL"
```

At this point start the staging gateway in a second terminal with `harw --home "$STAGE_HOME" gateway`. The catalog and configured model must be mounted, and the active owner must publish its durable epoch before the CLI can grant access beyond discovery. If the gateway was already up during provisioning, restart that staging instance now.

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

On each Android device open the **Personal UIA** shortcut on the pinned Onion profile and use **Choose personal UIA reference** with its reference file. Verify the same installed name and conversation on both devices. A uses **Open conversation for writing** and sends a plain test message. Use **Read latest messages** to confirm the reply on both devices. If A sees an uncertain outcome, use **Check message status** before sending anything again. B has no send authority. Reference files are selectors. Each client still has to authenticate and present its own current grant.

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

### Lost foreground acknowledgment

Use a separate ordinary message for this case. Interrupt the reply to A after the gateway commits the reply. Keep A’s pending receipt, stop only the staging gateway and restart it with the same profile. Reauthorize the saved selection on A and explicitly check the message status. Require the exact message and reply IDs on the new read-only link. Verify a single committed pair on B and one original provider call. The recovered receipt can only be used to read status. Use a fresh, directly confirmed message for any new work export.

A server without the historical receipt extension must decline the cross-epoch lookup. An unchanged epoch can still use the existing status method. Require a fresh read grant and the same user, device, instance, pinned coordinator, route and configuration. An absent completion marker gives an unknown outcome. Refuse a different message digest or configuration. None of these cases can cause an automatic resend.

## Admit one detached read-only occurrence

Create a synthetic workspace outside the gateway home. Verify the exact canonical directory and trust it. Keep the workspace unchanged after approval. Generate a fresh trigger and relative due/expiry window immediately before review.

```bash
mkdir "$RUN/workspace"
WORKSPACE=$(cd "$RUN/workspace" && pwd -P)
printf '# Fixture\n\n## Usage\n\nSynthetic staging data.\n' > "$WORKSPACE/README.md"
sha256sum "$WORKSPACE/README.md" > "$RUN/workspace.sha256"
harw --home "$STAGE_HOME" project trust "$WORKSPACE"
harw --home "$STAGE_HOME" project status "$WORKSPACE"
TRIGGER="staging-readme-$(date -u +%s)"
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
WORK=$(jq -er .activity.work_id "$RUN/admission.json")
```

The preview displays the exact workload and proposed Work ID. Before approval, `recover` for that ID should find no admitted occurrence. The spec's objective must match the original Android message bytes, and the source must resolve the exact completed receipt for A under the current coordinator epoch and configuration. If the approval window expires or the source changes, review fresh inputs. On a lost response after approval, use the Work ID from the preview and recover the same occurrence.

After approval, inspect `jq -er .launch "$RUN/admission.json"`. A new admission with `requested` records a successful process spawn. Check the original job for a worker claim and completion. A missing acknowledgment, `uncertain` or `already_recorded` does not trigger an automatic retry. Exact submit replay reports `not_requested` and must leave the single job unchanged. Inspect the same occurrence with `recover` first. Only the owner can explicitly retry the launch of the exact authorized job while it remains pristine Ready with no prior attempt or lease. This also covers a failed spawn or a lost ticket. Under the launch lock a new ticket retires the previous one. A delayed child with the stale ticket must fail before claiming work or contacting a model.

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
jq '{work_id: .activity.work_id, status, result}' "$RUN/status.json"
h "${cycle[@]}" export --trigger "$TRIGGER" --work "$WORK" > "$RUN/activity.json"
sha256sum -c "$RUN/workspace.sha256"
```

On B choose that same Personal UIA selection, use **Import job reference**, then **Check job status**. Record the Work ID from the imported reference and the projected state. The native reader checks the Work ID. The Android view displays lifecycle information only. Reading it must start no work. For a successful verified result, expect **Completed**, **Verified criteria** and **Awaiting owner acceptance**. After reconnect, check the saved reference again. Use **Reauthorize saved job** if the current selection needs reauthorization. A missing, failed or blocked result remains a separate state and is not completion evidence.

Once `recover` returns a verified terminal result with `.result.requires_owner_acceptance == true`, review the result disclosure on the owner CLI. Choose a future expiry no later than A's current SendMessage grant. This action reads the verified metadata report directly from the exact occurrence.

```bash
RESULT_EXPIRES=$(date -u -d '15 minutes' +%FT%TZ)
review uia memory --device "$PHONE_A" --instance "$INSTANCE" grant-result \
    --trigger "$TRIGGER" --work "$WORK" --fact staging-result \
    --expires-at "$RESULT_EXPIRES" --allow-canonical-readership
```

On A send `/recall staging-result What was verified, and what decision is still pending?` The approved report contains the verified criteria count and completion proposal reference. It carries no workspace path, job input, transcript or artifact contents. Disclosure approval allows the report into the named conversation. Owner acceptance of the proposed completion remains outstanding. After A sees the committed reply, use **Read latest messages** on B to check that same reply. B uses its separate ReadConversation grant. Starting a new recall turn on B would require both a SendMessage grant and a separate disclosure approved for B.

### Lost worker after claim

Use a new approved occurrence with a delayed staging worker. Terminate only that test worker after it claims the job. Once its lease expires, repeated checks on the CLI and B must report an unknown outcome (`outcome_unknown` in JSON). Check the same job ID, attempt and revision, with no second claim, relaunch or releasable result. A delayed response at the same revision cannot restore the running indicator. Record a separate result if an installed reconciler has already committed a terminal state.

## Interrupted admission

The review helper saves only the two identifiers required for recovery in the private staging directory. If the confirmation reply is lost, first use the original Work ID from that file with `recover`. An interrupted write between the durable trigger outbox and the JobStore requires a separate read-only diagnostic.

```bash
WORK=$(jq -er .work "$RUN/cycle-preview.json")
APPROVAL=$(jq -er .approval "$RUN/cycle-preview.json")
h uia cycle-personal --device "$PHONE_A" --instance "$INSTANCE" recover-pending \
    --trigger "$TRIGGER" --work "$WORK" --approval "$APPROVAL" --source "$RUN/source.json"
```

Require `pending_admission` with the original Work ID and historical fence only when the exact authorized handoff exists and no job had been stored at the time of the read. Repeat the read and check that the outbox and jobs have not changed. Losing the response does not authorize a new occurrence or an automatic retry. A missing, changed or revoked reference must disclose no pending state.

## Evidence and negative cases

- Record the planned and admitted Work IDs, the unchanged workspace fixture, the recovered status revision and final attempt/checkpoint, B's authenticated status projection, and the explicit result disclosure revision. Where possible capture an authorized fixture assertion that the named recall reached the configured provider and plain chat did not attach it. Keep released APK or live deployment evidence separate.
- Use a copy of the spec with a different objective, an untrusted workspace, a stale confirmation or a source from another device or instance. Submit must refuse the changed request and leave the original occurrence unchanged. A missing or mismatched trigger/Work ID pair must yield no observation or result disclosure.
- B's activity observation is independent of send rights. An ungranted device or selection must fail even with a copy of the reference. Try a synthetically unknown fact before testing revocation. Confirm the recall refusal without provider dispatch. A previously recorded answer may still be read under existing conversation rights.
- After checking the result, run `review uia memory --device "$PHONE_A" --instance "$INSTANCE" revoke --fact staging-result`, then repeat that explicit recall on A. Check that B can still read A's previously committed reply with its current conversation grant. Review and apply `uia revoke-personal --device "$PHONE_B" --instance "$INSTANCE"` to verify B's later status lookup is denied. Expiration also ends the relevant grant. Neither revocation rolls back replies already committed to the conversation. Restart the gateway again and freshly verify the same pinned selection on A. Repeat the revoked recall on A and attempt to check the original work on B. Both must still fail.

For a separately approved Plan or Goal job, follow [WorkDriver observation](../../design/personal-uia-workdriver-observation.md). Its reference and status method are scoped to that admission.

V0 here covers one owner-reviewed read-only occurrence with a named reference, bounded status and explicit recall. Full CLI/TUI/Web conversation parity, automatic scheduling, general memory search, arbitrary job/log access and automatic owner acceptance are outside this walkthrough.
