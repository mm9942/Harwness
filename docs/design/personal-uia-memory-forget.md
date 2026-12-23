# Forget a named Personal UIA fact

A local owner can revoke a stored fact's processor disclosure and remove its local copies for one enrolled device and one Personal UIA.

```sh
harw uia memory --device DEVICE --instance UIA forget --fact FACT
harw uia memory --device DEVICE --instance UIA forget --fact FACT --confirm TOKEN
```

The preview identifies the fact, device and canonical conversation without reading the FactStore contents or contacting a model. The token confirms the exact current fact record. Review again if an edit, regrant or other owner action changes that record. Expired and already revoked fact disclosures remain eligible.

The coordinator saves a revoked revision before removing local fact generations, including older and interrupted copies in that fact's private device slot. The tombstone retains the revision and digest for stale-confirmation rejection. If local cleanup is interrupted, future recall stays disabled. Obtain a fresh preview to finish cleanup.

Previously delivered model requests, saved conversations, the original job result, copies authorized for other devices and backups have their own retention. This command removes the local fact and its lookup authority. It does not securely overwrite storage media.

## Inspect one disclosure

A local owner can check one fact without reading its contents or sending a model request.

```sh
harw uia memory --device DEVICE --instance UIA inspect --fact FACT
```

The device must still be enrolled for the selected owner. A missing or unrelated fact returns an error. The command accepts no confirmation and never lists other facts. It reports the selected device, instance, fact name, revision, expiry and stored correction opt-in. It omits the body, digest, correction code and original receipt.

The `authorization` field is a snapshot. `matches` means the current send grant, membership, conversation, configuration and processor binding match. `blocked` means the required grant or binding is missing or has changed. `expired` and `revoked` describe the stored disclosure. A matching authorization does not guarantee that the stored content is readable. Each explicit recall still requires a fresh check.

The separate `local_artifacts` field checks the file names covered by `forget`, including earlier generations, indexes and interrupted writes. `present` means matching entries remain, `none_found` means none were found in this device's fact slot, and `unknown` means the check could not finish. A revoked fact can still have local files. To remove them, request a new `forget` preview and confirm it. This check says nothing about saved conversations, backups or copies on other devices.

## Correct an explicitly selected fact

When manually granting an existing Personal UIA fact, add `--allow-corrections` to the preview and confirmation. The confirmed grant returns a fresh correction code for that fact and originating device. In the Personal UIA conversation on that device, send `/correct FACT CODE REPLACEMENT`. This message does not edit memory. Its text goes through the normal conversation. The code identifies the chosen grant generation and carries no authority.

After the turn completes, explicitly export its completed receipt. From the local coordinator, submit the receipt and exact original message bytes for review. The file passed to stdin must contain the message as sent, including any original final newline.

```sh
harw uia memory --device DEVICE --instance UIA correct --source receipt.json --allow-canonical-readership < original-message.txt
harw uia memory --device DEVICE --instance UIA correct --source receipt.json --allow-canonical-readership --confirm TOKEN < original-message.txt
```

A confirmed correction updates the selected fact under its current processor and existing expiry. Correcting it to the same value records the checked message without writing a new fact revision, provided the current stored value still matches. If that local copy is missing or changed, the command leaves the correction unconsumed. Replay of a checked message has no effect. Revoke, forget and regrant retire the current code. Use the new code from a new explicitly enabled grant to author future corrections. Forget removes the stored fact copies under its documented scope. It does not erase the original conversation or previous model replies.

## Review one explicit assessment

A fact enabled for corrections can receive a local, owner-reviewed assessment of its usefulness. Check its current revision with `inspect`. On the originating device, send exactly `/fact-feedback FACT CODE REVISION useful` or `/fact-feedback FACT CODE REVISION unhelpful` in the Personal UIA conversation. Use the decimal revision without leading zeros or a trailing newline. This is a regular conversation turn and its readers and model can see the text. Sending the message alone never records an assessment.

Export the completed turn receipt and review the exact message bytes on the coordinator.

```sh
harw uia memory --device DEVICE --instance UIA feedback --source receipt.json --allow-canonical-readership < original-message.txt
harw uia memory --device DEVICE --instance UIA feedback --source receipt.json --allow-canonical-readership --confirm TOKEN < original-message.txt
```

Check the fact, revision, outcome and original receipt before confirming. The coordinator verifies the current authorization and the stored fact bytes. Each distinct turn needs its own review. The command keeps just the latest confirmed assessment and its receipt reference alongside the most recent correction evidence. Older unreviewed turns cannot supersede a later confirmed observation. The `observed` result leaves the fact, its revision, expiry and disclosure unchanged. Repeating the same receipt returns `already_observed` while it remains current.

When `authorization` is `matches`, `inspect` can show two optional positions in the canonical conversation. Compare `correction_sequence` with `source.sequence` from the last confirmed correction and `feedback_sequence` with `source.sequence` from the confirmed assessment shown in `feedback`. Positions start at zero and include other transcript entries. They are independent of the fact revision and usage counts. A rating can exist before the first correction. The command omits message IDs, receipts and fact text.

A new approved correction, even to the same value, clears the previous assessment. Revocation, forgetting and a new grant retire it too. The review does not contact a model, change future recall, modify a persona or trigger automatic learning. An assessment records the owner's opinion of this fact alone.
