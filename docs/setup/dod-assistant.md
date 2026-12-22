# Assign a DoD incident to a Personal UIA

This optional Linux command uses the `onion` build and an existing local Personal UIA instance. The active enrolled owner chooses one installed Sentinel rule. The assistant receives bounded observations, can prepare recommendations and can run a narrowly defined offline metadata check with a separate confirmation. The DoD dispatcher, operator decisions and Warden retain their own authority throughout.

Start with the [DoD setup guide](dod.md). The installed system export and the local DoD dispatcher must agree on the incident. A redirected export, stale health, missing operator inbox or changed dispatcher epoch prevents a new assignment or read. The assistant cannot install sensors, approve a defense action, change Warden policy or sign a release.

## Assign and grant

Use the active profile and the exact enrolled device, instance ID and rule. Times use RFC 3339. Choose an assignment ending within 24 hours and a grant ending no later than that assignment. Adapt these shell variables to the local enrollment.

```sh
scope=(--owner-device "$DEVICE" --instance "$ASSISTANT" --rule "$RULE")
harw dod assistant "${scope[@]}" show
harw dod assistant "${scope[@]}" assign --expires-at "$ASSIGN_UNTIL"
harw dod assistant "${scope[@]}" assign --expires-at "$ASSIGN_UNTIL" --confirm "$ASSIGN_CONFIRM"
harw dod assistant "${scope[@]}" grant --expires-at "$READ_UNTIL" --orient --recommend
harw dod assistant "${scope[@]}" grant --expires-at "$READ_UNTIL" --orient --recommend --confirm "$GRANT_CONFIRM"
```

For each change, inspect the preview before repeating the exact command with its returned `confirm` value. A changed scope, source or revision invalidates the preview. Assigning a new primary clears previous grants. The base grant permits observation. Select each additional task explicitly with `--orient`, `--recommend`, `--recover`, `--analyze` or `--learn`. A replacement grant clears earlier decision hints.

## Inspect one occurrence

Use `harw --json dod inbox` locally. In one current `findings` row for the assigned rule, take `id`, `instance`, `sequence` and `record_digest` together. The instance in this row identifies the Sentinel process. Supply the assistant instance separately in the main command. An older finding without all four identifiers cannot be selected.

```sh
event=(--finding-id "$FINDING" --sentinel "$SENTINEL" --sequence "$SEQUENCE" --record-digest "$RECORD")
harw dod assistant "${scope[@]}" observe "${event[@]}"
harw dod assistant "${scope[@]}" orient "${event[@]}"
harw dod assistant "${scope[@]}" recommend "${event[@]}"
```

- **Observe** returns normalized incident metadata and the available control observations. The local verified record, dispatcher view, rule and current enrollment must match. Sensor text, process arguments and verdict rationale stay out of the assistant projection.
- **Orient** adds available terminal triage, original operator question and historical defense receipt. Treat a gap, stale receipt or unavailable reading as unknown. Compare the requested freeze, kernel readback, Warden marker, checked hold deadline and the two network directions separately. A time-stamped Warden network observation can age out. It gives no evidence about files, device access, inherited handles or earlier effects.
- **Recommend** returns a short-lived proposal for an independent human review. Review the original evidence with `harw dod inbox`. The proposal expires within 30 seconds or at grant expiry, whichever comes first.
- **Recover** presents verification steps. Preserve holds, reconcile the original receipt and use a separately trusted operator path to decide on restoration, release or restart. The assistant does not perform those actions.

## Run a bounded analysis

With `--analyze` granted, preview the exact input, plan, executable, platform, resources, output cap and expiry using the same incident selectors. The owner needs independent permission to delegate work. The account must be unprivileged, with a delegated cgroup v2 root explicitly configured in the trusted `[jobs]` settings, an installed `harw-job-exec`, root-owned `/usr/bin/jq`, Bubblewrap and Landlock ABI 5 or later. Mandatory isolation dimensions must all be enforced.

```sh
harw dod assistant "${scope[@]}" analyze "${event[@]}"
harw dod assistant "${scope[@]}" analyze "${event[@]}" --confirm "$PLAN_CONFIRM"
harw dod assistant "${scope[@]}" show
```

The fixed parser sees a read-only normalized document up to 2 KiB. It receives no arbitrary command, shell, supplied filter, network, credentials or operator socket. Limits include 4 MiB scratch space, 128 MiB memory, 16 processes, ten seconds elapsed and 1 KiB of output per stream. Only an independently checked result from a finalized attempt can be displayed.

One analysis consumes its approval before submission. The owner record must identify the exact job and attempt before the runtime can start the parser. At launch it rechecks the grant, original export and occurrence, input bytes, private directory identities, tools and delegated cgroup. A changed grant, expired authorization or uncertain submission prevents automatic replay. The successful result includes the plan, grant revision and input digest from the reviewed preview.

Use `show` to inspect the original job identity and completion metadata. It compares the stored attempt with the scoped job, runner, lease epoch, terminal state and recorded outcome. Missing or conflicting evidence leaves the result unknown. A completed job alone cannot recover lost parser output. Independent reconciliation is required before deciding what to do next. The original source and DoD controls stay in place.

## Manage decision hints and stop assistance

With `--learn` granted, review an existing human answer using `harw dod inbox --receipt "$REQUEST"`. Preview `learn` with the original occurrence and `--receipt "$REQUEST"`, then explicitly confirm it. Up to 32 local, time-limited hints can inform matching future recommendations. Each retains the original operator receipt. They cannot answer another question or enter general assistant memory.

Use `decision --receipt "$REQUEST" --usage pin`, `normal`, `ignore` or `forget` to adjust one hint. Use `forget` to remove all hints, `revoke` to remove the grant or `unassign` to remove the assignment. Each operation requires its own preview and confirmation. Original audit records, independent warnings and any active defense measures remain intact.

## Review narrowly scoped decision preferences

`grant --learn` permits retaining exactly reviewed human receipts. It grants no preference field, notification change, decision delegation or operation. For optional preferences, enable each field independently within that grant’s expiry. Use the same `scope` and `event` values as above. Each change below is a preview until repeated with that preview’s `--confirm TOKEN`.

```sh
harw dod assistant "${scope[@]}" learn "${event[@]}" --receipt "$REQUEST"
harw dod assistant "${scope[@]}" preferences enable --field decision-pattern --expires-at "$FIELD_UNTIL"
harw dod assistant "${scope[@]}" preferences record --field decision-pattern --value observed --receipt "$REQUEST"
harw dod assistant "${scope[@]}" preferences show
```

| Field | Explicit choices |
|---|---|
| `decision-pattern` | `observed` derives a historical choice exclusively from the verified receipt. `one-off` excludes this example from comparison |
| `working-style` | `summary-first` or `evidence-first` |
| `review-focus` | `explain-uncertainty` or `explain-impact` |

Recording rereads the exact operator receipt and the selected incident. The installed source, dispatcher, original operator, owner device, assistant, rule, occurrence and current context must agree. Each field can retain up to twelve approved observations. The owner can replace one by using the current observation ID from `preferences show`.

```sh
harw dod assistant "${scope[@]}" preferences record --field decision-pattern --value one-off --receipt "$REQUEST" --replaces "$OBSERVATION"
harw dod assistant "${scope[@]}" preferences pin --field decision-pattern
harw dod assistant "${scope[@]}" preferences unpin --field decision-pattern
harw dod assistant "${scope[@]}" preferences clear --field decision-pattern
harw dod assistant "${scope[@]}" preferences disable --field decision-pattern
```

A pin prevents changes until unpinned. Clearing removes the field’s observations and prevents reusing those receipts for that field. Disabling also withdraws the field permission. Removing or ignoring an original decision invalidates derived observations. Forgetting it keeps only a replay-prevention digest in the optional learning store. Original operator audit records and any older external backups retain their own lifecycle.

A separate `--recommend` grant can show matching history under `preference_context`. The current incident is excluded from that comparison. Two or more independent, consistent earlier choices can be labeled a tentative pattern. Conflicting choices, a changed context or missing evidence cannot suggest a choice. The operator’s proposal, original question, independent authorization path and mandatory warnings are unchanged. No decision or preference is shared with a model, Personal UIA chat, notebook or remote device by this operation.
