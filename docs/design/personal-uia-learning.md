# Review personal UIA preferences and verified work

Use the coordinator’s Linux profile. Replace `DEVICE` and `UIA` with the exact enrolled device and instance. The owner can inspect a Persona and its recorded changes independently of any model disclosure.

```sh
harw uia persona --device DEVICE --instance UIA show
harw --json uia persona --device DEVICE --instance UIA learning status
harw uia persona --device DEVICE --instance UIA learning resolve --scope explain --once concise
```

The status lists field ownership, pins, remaining budgets, pending events, active sources and check receipts. Treat it as private. `resolve` previews a communication style for a purpose. `--once` changes the answer to that query only. The stored Persona stays unchanged.

Explicit owner fields take precedence over learning. For learned values, explicit preferences precede inferred observations and a matching purpose precedes a broader instance default at the same priority. Equal conflicting evidence yields no learned choice. A missing choice inherits the compiled baseline. User facts, private notes, model instructions and tool permissions have separate stores and grants.

## Enable one field and purpose

The default is no learning grant. The installed definition may disable learning or individual fields. Use an active UIA, its local writer and a device with live read and send access. On an Owner device a policy lasts until it is revoked, at most until the device grant ends. Use `--expires-at RFC3339_TIME` to choose an earlier end. A date past the device grant is refused. Any other device must name an expiry within 24 hours and its device grant. The budget permits 1 to 64 checks. The minimum interval between checks can be set from 1 to 86400 seconds.

```sh
harw uia persona --device DEVICE --instance UIA learning configure \
  --scope explain --field communication-style --learning-mode propose \
  --budget 4 --interval-seconds 60
```

The example is for an Owner device. Elsewhere add `--expires-at RFC3339_TIME`. A policy without an end date shows `until_revoked: true` and an empty `expires_at`.

Inspect the previous and proposed policy. Repeat with the same arguments and `--confirm TOKEN` using the preview’s `confirmation` value. The stored policy returns a fresh directive tag. Earlier chat messages cannot fill a newly granted slot. A replaced policy needs its new tag. A device, coordinator, grant or configuration change can invalidate the policy.

| Field | Scope | Eligible input |
|---|---|---|
| `communication-style` | `instance`, `converse`, `explain`, `explore-idea`, `draft`, `plan` | `concise`, `detailed`, `conversational`, `formal` |
| `interests` | `instance` | `art`, `music`, `science`, `literature` as an assistant interest |
| `working-style` | `draft`, `plan` | Owner evaluation of a verified read-only Intent Cycle |
| `self-description` | `instance` | A verified checkpoint can support a bounded description if the field is empty |

Only `communication-style` and `interests` are eligible for `--learning-mode automatic`. It also requires an approving Owner device and a compiled `allowlisted-automatic` evolution policy naming the exact field. In automatic mode an eligible due directive can be applied immediately upon a completed turn or explicit receipt replay. There is no further preview for that check. Work always requires review. A checked duplicate, rejection or unchanged projection does not increment the Persona revision.

## Record a preference

Send a single exact message using the tag returned by the committed policy. The tag is a public correlation value. Sender authorization comes from the authenticated completed turn. The message and the model’s reply are part of the shared conversation, so include no private notes or credentials.

```text
/prefer CODE explain communication-style concise
```

Use one space between words and no trailing newline. For CLI delivery, use `printf '%s'` as in the [chat guide](../setup/personal-uia-chat.md). The coordinator checks the exact completed message pair from the selected device. Ordinary conversation, quoted directives, other senders and replies do not supply evidence. To correct a conflicting explicit preference, copy its exact active `source` from status.

```text
/correct-preference SOURCE CODE explain communication-style detailed
```

In proposal mode, review the event ID in `learning.pending` and inspect the proposed effective values. To reject, add `--reject` to both calls. To accept, run the following command twice, adding the resulting `--confirm TOKEN` on the second call.

```sh
harw uia persona --device DEVICE --instance UIA learning review --event EVENT
```

The queue holds up to 16 events. A check before the interval can remain queued until the owner reviews it. `incomplete` indicates unqueued coverage. A process interruption can also leave a committed chat message without an observation. Replay the private reference from the original live `send --export PATH` without resending the message. Use `--replaces SOURCE` for a correction. The same review and automatic rules apply.

```sh
harw uia persona --device DEVICE --instance UIA learning observe \
  --scope explain --field communication-style --value concise --source PATH
```

## Review a proposal from an enrolled device

The owner can opt one exact device into remote review of a message-based field. Check the coordinator's proposed policy and confirm it with the same arguments plus `--confirm TOKEN`.

```sh
harw uia persona --device DEVICE --instance UIA learning configure \
  --scope explain --field communication-style --learning-mode propose \
  --allow-remote-review
```

`--expires-at RFC3339_TIME` is optional here too. Remote review requires an active owner device with approval and steering authority, discovery, conversation read access and send permission. It is available for only `communication-style` and `interests` in proposal mode. Existing policies remain local unless the owner explicitly replaces them. Model evaluation, automatic changes, work evidence and Persona disclosure each retain their own authorization boundaries.

After sending a verified directive, use Ctrl+L in the full-screen client or request the pending choices.

```sh
harw --json uia chat --host ALIAS --instance UIA learning list
harw --json uia chat --host ALIAS --instance UIA learning approve --review TOKEN
```

Use `learning reject --review TOKEN` to decline instead. A pending row shows the field, purpose, previous value if present, proposed value, correction flag and one-use review value. It omits source text and evidence references. Eligibility is checked against the exact device and grant, coordinator, policy, field ownership, active revision and completed message. A decision consumes its ticket and expires within 90 seconds or sooner at the underlying deadline. Review again after a restart, configuration change or competing update. Check the current state before repeating an uncertain decision.

## Evaluate a work checkpoint

Grant the exact work field as above with `--learning-mode propose`. This additionally needs the device’s activity permission. Select the authorized trigger and work ID. The owner supplies one of `useful`, `needs-review` or `uncertain`. Review the evidence and repeat with the preview token. A reflection cannot accept the work, change the job or authorize another operation.

```sh
harw uia persona --device DEVICE --instance UIA learning evaluate \
  --scope plan --field working-style --trigger TRIGGER --work WORK --outcome useful
```

By default the check is local. For a separate, tool-free model check, include `--allow-model` when granting this work field and `--use-model` when evaluating it. The approving Owner previews the processor route and bounded input before confirming. The model receives the displayed structured evidence and proposed choice. It cannot supply free-form Persona text. An uncertain model call remains reserved. Repeating the same evaluation checks an existing result without launching a second call.

## Keep short notes with a reason

The assistant can keep short notes about itself, about you and about your work together. Each note shows its reason, its source and whether it is only a guess.

```sh
harw --json uia persona --device DEVICE --instance UIA learning note list
harw --json uia persona --device DEVICE --instance UIA learning note fields
harw uia persona --device DEVICE --instance UIA learning note add \
  --field current_focus --text "Planning the garden" --reason "Said so today"
harw uia persona --device DEVICE --instance UIA learning note accept --note NOTE
harw uia persona --device DEVICE --instance UIA learning note remove --note NOTE
harw uia persona --device DEVICE --instance UIA learning note add-field --field own_travel --max-days 90
harw uia persona --device DEVICE --instance UIA learning note remove-field --field own_travel
```

Preview each change and repeat it with `--confirm` and the shown value. A note from an Owner device is active at once. Any other device only proposes one, and an Owner device must accept it. Without another source a note counts as typed by the owner. `--source` cites a completed message, `--trigger` with `--work` cites verified work, and `--guess` marks an unconfirmed note. `--replaces` exchanges an existing note.

A note can be limited to one purpose or project. Some fields end a note after a fixed time. Private access data and instructions to the model are refused. An excluded conversation cannot be cited, and excluding it drops its proposed notes. Accepted notes stay until you remove them. Removing works while learning is paused, while the conversation is excluded or when the assistant is inactive. Removing an added field also removes its notes.

Notes grant no permission and do not change the Persona or its history. `--share-with-model` permits a note for the model. It is sent only if its classification is normal and a [standing approval](personal-uia-persona-disclosure.md#use-the-persona-in-every-message) names its field with `--include-notes`. For a field without a classification add `--sensitivity normal`. A note limited to a project is never sent. Lessons use `--include-lessons` instead.

## Share a lesson

An Owner device can copy an active lesson note to a shared space from the phone, the web page or the terminal. First create the space in the memory settings and give this assistant the right to write lessons. Other assistants need the right to read. The review shows the exact text, the space and every assistant with a read right. Only the text, the name of the assistant and a digest of the note are stored in the space. The reason and the conversation stay private. A lesson from an excluded conversation cannot be shared. When the note changes or ends, the copy is marked for a check and stays until you take it back. Taking it back needs no write right and does not undo earlier answers.`

### Needs of the reviewer

1. 1. /root/harw-wt/pr180-integration/harw-protocol/src/uia.rs, `pub use learning_control::{...}` (l.220-231), REQUIRED: add in sorted order ASSISTANT_LEARNING_COPIES_PAGE, ASSISTANT_LEARNING_DESTINATION_NAMES, ASSISTANT_LEARNING_NOTES_PAGE, AssistantLearningConfidence, AssistantLearningCopyState, AssistantLearningDestination, AssistantLearningNote, AssistantLearningNoteAssertion, AssistantLearningNoteSource, AssistantLearningNoteState, AssistantLearningReader, AssistantLearningSharedCopy.
2. 2. /root/harw-wt/pr180-integration/harwness-sdk/src/lib.rs, the existing uia re-export list (constants at l.212, learning types at l.266-274), REQUIRED: add the same 12 names in sorted order.
3. 3a. /root/harw-wt/pr180-integration/harw-cli/src/personal_uia_memory/spaces/shared.rs, REQUIRED, nothing calls shared_write yet, so its shape can still change. Remove the three `#[allow(dead_code)]` lines at l.1012, 1019 and 1033. In `SharedRecord` replace the field `mutation_id` with `pub change: SharedChange,` and add `/// Proof of the destination that the owner reviewed.\n    pub destination: ContentDigest,

## Stop, undo or forget

Preview and then repeat each control with its confirmation token.

```sh
harw uia persona --device DEVICE --instance UIA learning pause
harw uia persona --device DEVICE --instance UIA learning resume
harw uia persona --device DEVICE --instance UIA learning pin --field communication-style
harw uia persona --device DEVICE --instance UIA learning unpin --field communication-style
harw uia persona --device DEVICE --instance UIA learning revoke --field communication-style --scope explain
harw uia persona --device DEVICE --instance UIA learning forget --field communication-style --scope explain
```

A policy ends on revocation, when its device grant ends or is replaced, when the device loses its Owner role, or when the budget is used up. After a lost Owner role, only a propose policy with at most 24 hours left can finish, as on any other device. An existing policy with a date keeps that date until the owner configures it again.

`learning conversation --memory off` excludes the current conversation from learning and memory. It discards pending events of this conversation and deletes its stored summary. Values already learned and the messages themselves stay. The exclusion survives a change of the definition and lasts until `--memory on`.

A pause keeps current values. A pin protects every scope of that field against learning. Revocation ends the selected policy and clears pending events for it. To undo a change while retaining the history, use the [reviewed Persona restore](personal-uia-persona-disclosure.md#review-and-restore-a-revision). To remove learned values for a field and scope from all restorable revisions, use `forget`. It also removes that policy. Check receipts and per-source replay protection remain. The operation cannot erase past disclosures, canonical messages, external backups or data still present in an older journal image.

A Persona change invalidates prior disclosure approvals. Use a fresh [purpose-specific grant](personal-uia-persona-disclosure.md) before sending the reviewed projection to a processor.
