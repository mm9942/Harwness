# Assign a DoD incident to a Personal UIA

This optional Linux command uses the `onion` build and an existing local Personal UIA instance. The active enrolled owner chooses one installed Sentinel rule. The assistant receives bounded observations, can prepare recommendations and can run a narrowly defined offline metadata check with a separate confirmation. The DoD dispatcher, operator decisions and Warden retain their own authority throughout.

Start with the [DoD setup guide](dod.md). The installed system export and the local DoD dispatcher must agree on the incident. A redirected export, stale health, missing operator inbox or changed dispatcher epoch prevents a new assignment or read. The assistant cannot install sensors, approve a defense action, change Warden policy or sign a release.

## Assign and grant

Use the active profile and the exact enrolled device, instance ID and rule. Adapt these shell variables to the local enrollment.

```sh
scope=(--owner-device "$DEVICE" --instance "$ASSISTANT" --rule "$RULE")
harw dod assistant "${scope[@]}" show
harw dod assistant "${scope[@]}" assign
harw dod assistant "${scope[@]}" assign --confirm "$ASSIGN_CONFIRM"
harw dod assistant "${scope[@]}" grant --orient --recommend
harw dod assistant "${scope[@]}" grant --orient --recommend --confirm "$GRANT_CONFIRM"
```

For each change, inspect the preview before repeating the exact command with its returned `confirm` value. A changed scope, source or revision invalidates the preview. Without any change, its `confirm` value stays valid for 12 to 24 hours, until the time in `confirm_until_unix`. Assigning a new primary clears previous grants. The base grant permits observation. Select each additional task explicitly with `--orient`, `--recommend`, `--recover`, `--analyze` or `--learn`. A replacement grant clears earlier decision hints.

An assignment lasts until you revoke it, and a grant lasts as long as its assignment. To choose an end instead, add `--expires-at` with an RFC 3339 time to `assign` or `grant`. A grant cannot end after its assignment. Existing assignments keep the end they were given. `show` reports `until_revoked`, or the end in `expires_unix`.

Use `revoke` to end all duties and keep the assignment. Use `unassign` to end the assignment itself. Both show a preview first.

An assignment also stops working, and needs a new confirmed `assign` and `grant`, in these cases:

- The device is no longer an Owner device or was enrolled again.
- The catalog record of the assistant changed, for example its configuration or a pause.
- The DoD source or the dispatcher changed.
- Harw restarted and the assignment has an end. An assignment until revoked survives a restart.

An assignment that stopped working this way still reserves its rules for this assistant. You can take it back at any time. `revoke`, `unassign` and `forget` also work for a paused, retired or released assistant, with the same preview and confirmation. Run them on this host with an Owner device. A paused assistant has no effective duty. Showing or changing an assignment still needs an active assistant.

The limits on evidence and health age stay short and are independent of these ends. A hint for an assigned incident shows an end of at most 24 hours, even if the right behind it goes on.

## Cover several rules

An assignment without further options covers exactly the rule in `--rule`. Any option in this section creates an assignment with stored limits.

```sh
harw dod assistant "${scope[@]}" assign --also-rule listener-new --class endpoint --max-runs 48
```

- `--also-rule` adds another rule.
- `--class` adds all rules of a class: `egress`, `endpoint`, `structure`, `baseline` or `sensor-health`.
- `--source` limits the assignment to findings of the named sensor. A finding with an unknown sensor is then excluded.

Each of these can be repeated, up to 16 entries each. The rule in `--rule` counts as one of the rules. Only one assistant can cover a rule at a time.

| Limit | Default | Range |
|---|---|---|
| `--cadence-secs`, least time between runs | 3600 | 60 to 86400 |
| `--max-runs` | 24 | 1 to 288 |
| `--max-tokens` | 0, no model call | |
| `--concurrency` | 1 | 1 to 4 |
| `--min-interval-secs`, least time between optional messages | 3600 | 0 to 86400 |
| `--severity-floor` for optional messages | `medium` | `info` to `critical` |
| `--quiet-zone`, `--quiet-from`, `--quiet-until`, only together | none | IANA time zone and `HH:MM` |
| `--retain-secs`, shorter retention of learned hints | none | |

Runs and tokens count for the whole assignment. They do not renew with time, a new assignment starts new counters. A run that asks the chosen model reserves up to 4096 tokens in full before the call and keeps them after a failure. It also counts against `--max-runs` and `--cadence-secs`. With `--retain-secs`, a grant with `--learn` needs its own `--expires-at` within that time. Mandatory High and Critical alerts ignore all of these limits.

Five further grant options need an assignment with stored limits: `--notify`, `--correlate`, `--diagnose`, `--chat-evidence` and `--custody`. All of them are off by default and end when you withdraw the grant.

`--notify` lets the assistant put one message into its inbox when a new incident appears in the assigned area, or when an incident it already reported gets a later finding. Only findings after you gave the permission count. The severity floor, quiet hours and minimum interval above apply, and so do a contact pause and the assistant policy. A message that was reserved is never sent again by itself. Mandatory High and Critical alerts are sent independently of it.

`--chat-evidence` lets the assistant explain assigned findings in its chat, but only if the assignment names exactly the chat model and its current endpoint as `--processor`. Otherwise the chat only says that its model is not released. The `grant` preview and `show` list the additional fields as `chat_fields`. In the chat, the assistant only reads and explains.

`--correlate` links an incident to what the device in `--owner-device` did on this gateway: its own chats, jobs and terminals. A link is `exact` if the observation names this finding. It is `uncertain` if it only concerns the same terminal or chat afterwards, and its cause then stays `unconfirmed`. Chats of projects with their own memory never appear. A link contains no message, command or output. Only the gateway which holds the local dispatcher can observe this, and only since its last start.

`--diagnose` alone starts nothing. You also choose which sources the assistant may read by itself when a new finding arrives. First give the assistant its diagnostic permission with `harw uia notebook diagnose requester allow` and read its revision and sources with `requester show`. Then:

    harw dod assistant "${scope[@]}" checks allow --permission "$REVISION" --source 1 --status
    harw dod assistant "${scope[@]}" checks allow --permission "$REVISION" --source 1 --status --confirm "$CHECKS_CONFIRM"
    harw dod assistant "${scope[@]}" checks show
    harw dod assistant "${scope[@]}" checks withdraw

- `--source` is the position in that permission, starting with 1. Choose at least one of `--status`, `--progress` and `--inspect-session`.
- `--max-queries` (12), `--max-secs` (45) and `--budget` (4 checks within 24 hours) only narrow the diagnostic permission. Each check also counts against `--max-runs` and `--cadence-secs`.
- A new finding of an incident starts at most one check. It is never repeated, also not after an unknown outcome.
- The result numbers its sources from 0. Source N is entry N of `permission_sources`, counted from 0, in the permission with `permission_revision`.
- Nothing is recorded unless you add `--capture` and also approve one recording with `requester approve-capture`.
- What goes beyond the permission becomes an entry in `check_proposals`. It starts and grants nothing. `--no-escalate` turns these entries off.
- Without `--expires-at` the permission lasts until you withdraw it. A new `assign`, `grant` or `revoke` and a new diagnostic permission end it as well. If you withdraw it while a check runs, its result is dropped.

Analysis, learning and preferences work only for the leading rule, which is the rule given in `--rule` when the assignment was created. Nothing in this section can isolate, stop, release, answer or sign anything.

## Choose a separate model for security assessments

An assignment can name a model that assesses findings, independent of the chat model. Without `--processor`, everything stays local and no model is asked. `--max-tokens` must be above 0.

```sh
harw dod assistant "${scope[@]}" assign --processor PROVIDER/MODEL --max-tokens 4096
```

The previews of `assign` and `grant` and the output of `show` name the route, the model, the destination and the sent fields. `show` also lists the models you can choose under `available_processors`.

- `observe` shows the exact values under `processing` and sends nothing.
- Only `orient` sends them, in one call without tools, with at most 4096 tokens and 12 seconds. The answer is stored with the incident as unconfirmed.
- A destination outside this computer must also be allowed in the egress list of the installed Sentinel profile.
- A changed route, a missing right or a used-up budget leads to the local answer, never to a replacement model.
- `sent` is null if it is unknown whether a request left this computer.

To return to local handling, use a new `assign` without `--processor`. Like every `assign`, it ends the grants.

After a model answer is stored, an older version of Harw cannot read the incident records of this owner. It reports the store as unreadable and leaves it unchanged.

## Share the assignments with an owner device

`share` lets the device in `--owner-device` see the assignments of this assistant, or also change them after its own confirmation. It gives the assistant no duty and needs no `--rule`.

```sh
harw dod assistant --owner-device "$DEVICE" --instance "$ASSISTANT" share --access read
harw dod assistant --owner-device "$DEVICE" --instance "$ASSISTANT" share --access read --confirm "$SHARE_CONFIRM"
```

Choose `read`, `manage` or `off`. For `read` and `manage` the device must be an Owner device with the right to approve and hold a current grant to send messages to this assistant. If that grant lasts until revoked, the access also survives a restart of Harw. If the grant has an end, the access is tied to the current start of Harw as well. A changed grant, assistant record or enrollment ends it, and you then confirm it again. `off` always works, also for an assistant that is not active.

A device with `manage` also sees the available models for security assessments and can choose one with its own confirmation. It can also choose the sources of automatic checks within the diagnostic permission and manage what was learned. The diagnostic permission itself is still given only on the server.

## Inspect one occurrence

Use `harw --json dod inbox` locally. In one current `findings` row for the assigned rule, take `id`, `instance`, `sequence` and `record_digest` together. The instance in this row identifies the Sentinel process. Supply the assistant instance separately in the main command. An older finding without all four identifiers cannot be selected.

```sh
event=(--finding-id "$FINDING" --sentinel "$SENTINEL" --sequence "$SEQUENCE" --record-digest "$RECORD")
harw dod assistant "${scope[@]}" observe "${event[@]}"
harw dod assistant "${scope[@]}" orient "${event[@]}"
harw dod assistant "${scope[@]}" recommend "${event[@]}"
```

- **Observe** returns normalized incident metadata and the available control observations. The local verified record, dispatcher view, rule and current enrollment must match. Sensor text, process arguments and verdict rationale stay out of the assistant projection.
- **Orient** adds available terminal triage, original operator question and historical defense receipt. Treat a gap, stale receipt or unavailable reading as unknown. Compare the requested freeze, kernel readback, Warden marker, checked hold deadline and the two network directions separately. A time-stamped Warden network observation can age out. It gives no evidence about device access, inherited handles or earlier effects. File restrictions are shown only from the launch report of a running Harw job in exactly this cgroup, and are otherwise unknown.
- **Recommend** returns a short-lived proposal for an independent human review. Review the original evidence with `harw dod inbox`. The proposal expires within 30 seconds or at grant expiry, whichever comes first. For a finding of severity high or critical it also returns a containment plan: the kind of target, how many tasks it contains, protected targets, which protections are applied, not applied or unknown, and the state of each step. A shared, protected, unsupported or unknown target gets no step to approve. Approval happens only with `harw-dod-approve` in the terminal of the enrolled approver.
- **Recover** shows the recovery plan of the incident, what is still missing and which step you can approve next. Preserve holds and reconcile the original receipt first. The assistant performs none of the steps.

To see the stored record of one incident with its proposals, take the ID from the `incident` field of `observe`, `orient`, `recommend` or `recover`. This command changes nothing.

```sh
harw dod assistant "${scope[@]}" incident --id "$INCIDENT"
```

## Ask a second assistant

`review authorize` lets another of your assistants look at one incident. Without `--confirm` it only shows what the second assistant would receive. `review show` prints the stored opinion and `review revoke` withdraws an open request.

- The second assistant sees only the evidence shown in the preview, and the first conclusion only with `--include-conclusion`.
- A different opinion changes nothing by itself.
- One owner ledger holds at most 256 reviews. After that, `review authorize` refuses.
- Accepted work that has not started does not survive a gateway restart. Authorize it again.
- An older Harwness version cannot read an incident record that holds a review or a containment plan.

## Run a bounded analysis

With `--analyze` granted, preview the exact input, plan, executable, platform, resources, output cap and expiry using the same incident selectors. The owner needs independent permission to delegate work. The account must be unprivileged, with a delegated cgroup v2 root explicitly configured in the trusted `[jobs]` settings, an installed `harw-job-exec`, root-owned `/usr/bin/jq`, Bubblewrap and Landlock ABI 5 or later. Mandatory isolation dimensions must all be enforced.

```sh
harw dod assistant "${scope[@]}" analyze "${event[@]}"
harw dod assistant "${scope[@]}" analyze "${event[@]}" --confirm "$PLAN_CONFIRM"
harw dod assistant "${scope[@]}" show
```

The fixed parser sees a read-only normalized document up to 2 KiB. It receives no arbitrary command, shell, supplied filter, network, credentials or operator socket. Limits include 4 MiB scratch space, 128 MiB memory, 16 processes, ten seconds elapsed and 1 KiB of output per stream. Only an independently checked result from a finalized attempt can be displayed.

One analysis consumes its approval before submission. Each grant allows one analysis, also if the grant lasts until revoked. Another analysis needs a new `grant`, which also clears the decision hints. The owner record must identify the exact job and attempt before the runtime can start the parser. At launch it rechecks the grant, original export and occurrence, input bytes, private directory identities, tools and delegated cgroup. A changed grant, expired authorization or uncertain submission prevents automatic replay. The successful result includes the plan, grant revision and input digest from the reviewed preview.

Use `show` to inspect the original job identity and completion metadata. It compares the stored attempt with the scoped job, runner, lease epoch, terminal state and recorded outcome. Missing or conflicting evidence leaves the result unknown. A completed job alone cannot recover lost parser output. Independent reconciliation is required before deciding what to do next. The original source and DoD controls stay in place.

## Recover step by step

A recovery plan records what you decided and what really happened. Harw starts, stops and releases nothing. The assignment needs the grant `--recover`, and approving needs an owner device. Every command shows a preview first and repeats with `--confirm`.

```sh
harw dod assistant "${scope[@]}" recovery plan --incident ID --package NAME VERSION DIGEST \
  --backup NAME SCOPE TIME DIGEST --credential NAME --target CGROUP
harw dod assistant "${scope[@]}" recovery approve-step --incident ID --step STEP
harw dod assistant "${scope[@]}" recovery record-step --incident ID --step STEP --outcome done --executor owner
harw dod assistant "${scope[@]}" recovery verify --incident ID
```

- Packages, images and configuration need an exact version and digest. A backup must be from before the first observation.
- Name credentials that you renew. Never enter their values.
- `--not-needed` states that a part is not necessary for this incident.
- `--target` is the cgroup path of the freshly started service.
- Record an unclear result as `uncertain`. Settle it as done or failed before you continue. It is never repeated by itself.
- The fresh start needs all other steps done and a new target.
- `verify` needs at least 60 seconds after the recorded start, healthy sensors and no finding on the new target. It does not check whether the service answers requests.
- A new version of the plan ends earlier approvals. An assignment that covers only named sensors cannot use these commands.

## Keep evidence

`harw dod assistant "${scope[@]}" evidence` has five commands: `list`, `collect`, `examine`, `export` and `delete`. Each change shows a preview first and needs your confirmation. `collect` and `export` need `--custody`; `examine` needs `--custody` and `--analyze`.

`collect` takes exactly one source:

- `--finding-record`: the stored record of the finding
- `--defense-audit`: the defense records of the finding
- `--unit` with `--since` and `--until`: a log extract of at most 24 hours
- `--file`: metadata and checksum of one file, not its content

Harw keeps at most 32 snapshots of 128 KiB each, 24 MiB in total, for 1 to 365 days (30 by default). An expired snapshot is removed at the next evidence command, not by a timer. Its entry stays without the content.

`examine` runs in an isolated job without network and returns only counts. A grant allows one analysis, of either kind. `export` writes one new, unencrypted file that Harw sends nowhere. After a deletion, backups and the file system can still hold old encrypted blocks.

The snapshots and their key are in the same private directory. Protect this directory in your backups. An older Harw cannot read incident records that name such evidence.

## Manage decision hints and stop assistance

With `--learn` granted, review an existing human answer using `harw dod inbox --receipt "$REQUEST"`. Preview `learn` with the original occurrence and `--receipt "$REQUEST"`, then explicitly confirm it. Up to 32 local hints can inform matching future recommendations. They last as long as this grant. Each retains the original operator receipt. They cannot answer another question or enter general assistant memory.

Use `decision --receipt "$REQUEST" --usage pin`, `normal`, `ignore` or `forget` to adjust one hint. Use `forget` to remove all hints, `revoke` to remove the grant or `unassign` to remove the assignment. Each operation requires its own preview and confirmation. Original audit records, independent warnings and any active defense measures remain intact.

## Review narrowly scoped decision preferences

`grant --learn` permits retaining exactly reviewed human receipts. It grants no preference field, notification change, decision delegation or operation. For optional preferences, enable each field independently. A field lasts as long as that grant. To choose an earlier end, add `--expires-at` to `preferences enable`. Use the same `scope` and `event` values as above. Each change below is a preview until repeated with that preview’s `--confirm TOKEN`.

```sh
harw dod assistant "${scope[@]}" learn "${event[@]}" --receipt "$REQUEST"
harw dod assistant "${scope[@]}" preferences enable --field decision-pattern
harw dod assistant "${scope[@]}" preferences record --field decision-pattern --value observed --receipt "$REQUEST"
harw dod assistant "${scope[@]}" preferences show
```

| Field | Explicit choices |
|---|---|
| `decision-pattern` | `observed` derives a historical choice exclusively from the verified receipt. `one-off` excludes this example from comparison |
| `working-style` | `summary-first` or `evidence-first` |
| `review-focus` | `explain-uncertainty` or `explain-impact` |
| `limitation` | Known limits of the observation, only from `preferences review` |
| `incident-lesson` | Lessons from one incident, such as a repeated false alarm, late coverage or a recovery that held, only from `preferences review` |
| `policy-improvement` | Proposals as text only, Harw changes no policy, only from `preferences review` |

Recording rereads the exact operator receipt and the selected incident. The installed source, dispatcher, original operator, owner device, assistant, rule, occurrence and current context must agree. Each field can retain up to twelve approved observations. The owner can replace one by using the current observation ID from `preferences show`.

```sh
harw dod assistant "${scope[@]}" preferences record --field decision-pattern --value one-off --receipt "$REQUEST" --replaces "$OBSERVATION"
harw dod assistant "${scope[@]}" preferences pin --field decision-pattern
harw dod assistant "${scope[@]}" preferences unpin --field decision-pattern
harw dod assistant "${scope[@]}" preferences clear --field decision-pattern
harw dod assistant "${scope[@]}" preferences disable --field decision-pattern
```

A pin prevents changes until unpinned. Clearing removes the field’s observations and prevents reusing those receipts for that field. Disabling also withdraws the field permission. Removing or ignoring an original decision invalidates derived observations. Forgetting it keeps only a replay-prevention digest in the optional learning store. Original operator audit records and any older external backups retain their own lifecycle.

Harw can also suggest lessons from stored incidents. Enable the field first, for example with `preferences enable --field limitation`.

```sh
harw dod assistant "${scope[@]}" preferences review
harw dod assistant "${scope[@]}" preferences accept --incident "$INCIDENT" --candidate "$CANDIDATE" --wording "Your own words"
harw dod assistant "${scope[@]}" preferences reject --incident "$INCIDENT" --candidate "$CANDIDATE"
harw dod assistant "${scope[@]}" preferences reword --lesson "$LESSON" --wording "New words"
harw dod assistant "${scope[@]}" preferences remove --lesson "$LESSON"
harw dod assistant "${scope[@]}" preferences annotate --receipt "$REQUEST" --rationale "Why I decided this"
```

- `review` lists open, rejected and accepted lessons with their sources and conflicts and changes nothing. `--incident ID` limits it to one incident.
- `remove` also works for a pinned or expired field.
- `annotate` notes your reason for a decision and reads its verified outcome. `--clear-rationale` removes the reason, also while the incident store cannot be read.
- Every change needs its preview and `--confirm`.

The suggestions come from fixed rules without a model. A lesson never changes a severity, a proposal, a warning or an approval. It lasts as long as the learning grant or until you remove it. Your own wording and reasons stay on this device. A field holds at most six lessons. An assignment that is limited to single sensors gets no lessons.

An older Harw version cannot read an assignment file that contains lessons, declined suggestions, reasons or outcomes. Remove them before going back to an older version. The record of declined suggestions stays in the file until the file itself is replaced.

A separate `--recommend` grant can show matching history under `preference_context`. The current incident is excluded from that comparison. Two or more independent, consistent earlier choices can be labeled a tentative pattern. Conflicting choices, a changed context or missing evidence cannot suggest a choice. The operator’s proposal, original question, independent authorization path and mandatory warnings are unchanged. This operation itself shares no decision or preference with a model, Personal UIA chat, notebook or remote device. With `--learn` and `--chat-evidence` granted and the chat model chosen as `--processor`, a summary of reviewed preferences can reach the chat model. For accepted lessons it contains only their kind, the number of sources and conflicts, the confidence and the end date.
