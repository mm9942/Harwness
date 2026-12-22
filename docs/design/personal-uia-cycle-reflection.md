# Reflect on one verified Personal UIA cycle

An Owner can record the attempt and verified criterion count for one completed Intent Cycle. **Reflection runs locally without contacting a model.** The separate report grant allows the selected model to receive the report during authorized recall. All authorized readers of the canonical conversation can see the reply.

Use the [V0 walkthrough's Bash helpers](../planning/pr180-persistent-uia/v0-walkthrough.md#provision-and-grant-access) in the same private staging shell. Keep the original device, instance, trigger and Work ID from [result recovery](../planning/pr180-persistent-uia/v0-walkthrough.md#recover-observe-and-review-the-result). Each `review` displays a JSON preview and waits for you to paste that preview's confirmation. Press Enter to stop.

## Grant the report with reflection enabled

Only `grant-result` accepts `--allow-reflection`. Existing grants require a new review. On an Owner device `--expires-at` is optional, and without it the approval ends with the current device grant. Any other device needs a time within 24 hours and no later than the current send grant's expiry.

```bash
memory=(uia memory --device "$PHONE_A" --instance "$INSTANCE")
result=(--trigger "$TRIGGER" --work "$WORK" --fact staging-result)
reflect=("${memory[@]}" reflect-result "${result[@]}")
RESULT_EXPIRES=$(date -u -d '15 minutes' +%FT%TZ)
review "${memory[@]}" grant-result "${result[@]}" \
    --expires-at "$RESULT_EXPIRES" --allow-canonical-readership --allow-reflection
```

Check the device, instance, model route, expiry and `result_preview`. Match `result_source.trigger`, `result_source.work` and `result_source.reflection_epoch` to the recovered occurrence and current coordinator epoch. Confirm only if you approve disclosure.

## Review and confirm the observation separately

Choose **one** review path below. Check that `action` is `reflect-result`. Match `fact_digest` to the grant and `attempt_epoch` and `checkpoint` to the verified result. The `candidate` has exactly three fields.

| Field | Verified value |
| --- | --- |
| `observation` | `first_attempt` for attempt epoch 1, otherwise `later_attempt` |
| `verified_criteria` | Number of verified criteria at that checkpoint |
| `owner_acceptance_pending` | `true` |

For a direct review, let the coordinator derive the candidate.

```bash
review "${reflect[@]}"
```

Alternatively, submit the preview's candidate as JSON. The CLI rejects instructions, extra fields such as `tools` and values that disagree with the checkpoint.

```bash
h "${reflect[@]}" | jq -e 'select(.state == "preview") | .candidate | objects' \
    > "$RUN/reflection-candidate.json"
review_from "$RUN/reflection-candidate.json" "${reflect[@]}" --candidate-stdin
```

The CLI returns `confirmation` only when `state` is `preview`. The report grant's token cannot confirm reflection. The preview shows the proposed `receipt` digest. On `applied`, the coordinator stores it and increments `revision` once. The report bytes and expiry stay unchanged.

## Check the outcome or withdraw

After a lost response, read the same selection without `--confirm`.

```bash
h "${reflect[@]}"
```

`recorded` returns the saved receipt and revision. Reusing the confirmation fails. If you see `preview`, review the operation again before deciding. The device membership, send grant, route, fact and cycle evidence must still match.

After the walkthrough's recall check, you can withdraw both disclosure and reflection consent.

```bash
review "${memory[@]}" revoke --fact staging-result
```

Revocation leaves earlier deliveries intact. For local removal see [Forget a named fact](personal-uia-memory-forget.md).

Reflection grants no permissions and leaves Owner acceptance pending. It changes no job, Persona, approval policy or technical configuration and runs no Dream sweep.
