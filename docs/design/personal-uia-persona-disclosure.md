# Personal UIA Persona disclosure

The owner can explicitly allow an enrolled device to send the selected UIA’s reviewed descriptive fields to its configured model. This command needs a current SendMessage and ReadConversation grant for that device and an exact catalog definition with typed Persona metadata.

```sh
harw uia persona --device DEVICE --instance UIA grant \
  --expires-at RFC3339_TIME --allow-canonical-readership
```

The preview displays the effective fields the processor would receive, their exact digest and the selected provider and model. The deadline must be within 24 hours and at or before the underlying device grant's expiry. Repeat the command with the printed token to approve those exact inputs.

```sh
harw uia persona --device DEVICE --instance UIA grant \
  --expires-at RFC3339_TIME --allow-canonical-readership --confirm TOKEN
```

Send `/persona How would you describe yourself?` in the selected personal conversation from the enrolled device. This selects the Persona for one message. The model may repeat the disclosed fields in its reply, which can be seen by the authorized readers of the canonical conversation.

The default purpose is `converse`. For another context, add `--purpose explain`, `--purpose draft`, `--purpose plan` or `--purpose explore-idea` to both approval calls. Start the corresponding message with the exact prefix, for example `/persona --purpose=plan Sketch tomorrow’s agenda.` This replaces the previous device approval for Persona disclosure. Each purpose has a separate digest, even when its effective text matches another purpose. A purpose selects descriptive context and grants no work, tool or model rights.

To include one separately approved fact in the same message, send `/recall+persona timezone What time should we meet?` Replace `timezone` with the exact fact name. Fact disclosure and the combined request use `converse` only. The gateway checks both approvals for the same device, conversation and model destination. If either approval is missing or stale, the combined request stops. The earlier expiry applies to the reply. A [reviewed correction](personal-uia-memory-forget.md) supplies the latest approved version of the fact.

Use `/recall timezone What time should we meet?` for the fact alone. Only the leading command selects a disclosure. Quoting another command in the question leaves that selection unchanged.

To stop future Persona disclosures, preview the revocation and confirm it with its own token.

```sh
harw uia persona --device DEVICE --instance UIA revoke
harw uia persona --device DEVICE --instance UIA revoke --confirm TOKEN
```

Revocation does not erase prior replies. A changed compiled definition, device binding, SendMessage grant or configured processor requires a fresh Persona approval. The command can omit `--instance` when the selected profile has exactly one Personal UIA for the owner.

The shared Recall and Persona processor check includes the exact configured endpoint, API, model, authentication settings and routing headers. The gateway rereads the selected profile before each disclosure. Reload the gateway after changing its model configuration and explicitly review each affected disclosure again. Grants created before processor policy v2 also need one fresh confirmation. The upgrade never carries them forward automatically. Rotate a credential's configured reference if changing accounts. A rotation within the same reference does not identify a different account to this check.

## Read a revision from an authorized device

Discovery exposes the effective name. Even a change to an undisclosed field can advance the revision counter, so the counter requires its own grant. An Owner can preview the following grant on the coordinator.

```sh
harw uia grant-personal --device DEVICE --instance UIA --expires-at RFC3339 --read-persona-revision
```

Check the exact device, instance, expiry and complete capability list. Repeat the same arguments with `--confirm TOKEN` using the preview token. This command replaces the device grant. Include any other access that should continue in both calls. The example grants only Discover and ReadPersonaRevision. Older grant records keep their prior fields and permissions. Granting access to a model for `/persona` is a separate decision.

The SDK's `AssistantPresentationClient::persona_revision` uses one negotiated `assistant.persona-revision.v1` visit for the selected presentation. The result binds the display name and numeric revision to the exact instance, compiled definition and configuration revision. A changed name or coordinator epoch requires fresh selection. A refused or unsupported read must not be interpreted as revision zero. Private fields, revision history and edit authority remain outside this projection.

To reproduce the two-reader check, use a temporary home with disposable Tor storage on Linux. Check that exactly one matching test ran.

```sh
cargo test --locked --offline -p harw-cli --features linux-product --lib live_onion_two_readers_follow_persona_revision_across_restore_and_restart -- --ignored --test-threads=1
```

## Review and restore a revision

Use `harw uia persona --device DEVICE --instance UIA show` to read the current revision. Revision `0` inherits the installed Persona. For a descriptive edit, place the exact field operations in a local JSON file.

```json
{
  "name": { "set": "Example" },
  "communication_style": "inherit"
}
```

Supported field operations use the shape `{"set": VALUE}` or the string `"inherit"`.

| Keys | Value |
|---|---|
| `name`, `self_description`, `communication_style`, `gender`, `form_of_address` | Validated descriptive text |
| `pronouns`, `traits`, `interests` | List of distinct strings. An empty list clears the inherited list |
| `humor`, `relationship_style`, `language`, `user_form_of_address`, `working_style` | Validated descriptive text |
| `initiative` | `"reactive"` or `"proactive"`. The contact policy remains independent |
| `age` | A fictional age definition, for example `{"mode":"fixed","years":32}` or `{"mode":"birth-date","birth_date":"2000-02-29","timezone":"Europe/Berlin"}` |

The patch `{"age":{"set":{"mode":"unspecified"}}}` explicitly omits an inherited age. Use `{"age":"inherit"}` to return to the installed definition. The owner’s local `persona show` separates `created_at`, the verified instance provisioning time, from the civil calendar. For legacy instances with no recorded creation time this field is null. A timestamp, a name or an owner’s birthday can never assign a fictional age.

An anchored age takes `mode=anchored`, `years`, `as_of_local_date` and an IANA `timezone`. The anchor’s anniversary is the default birthday. In a non-leap year, the default anniversary for February 29 is February 28. The processor sees the current number of years. The anchor, time zone and birthday stay on the coordinator. A change to the projected age requires a new disclosure approval even if the owner did not edit any fields.

The [learning controls](personal-uia-learning.md) distinguish owner overrides, learned observations and defaults. A manual setting reserves that field for the owner. Learning and disclosure approvals are separate. Omit a key to leave it alone. `inherit` restores that field from the installed definition. Confirm a change with the same file and the preview token. Include `--allow-discover-readership` in both calls whenever the effective name changes so that already authorized Discover viewers can see the new name.

```sh
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership --confirm TOKEN
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership --confirm TOKEN
```

The coordinator stores the reviewed revision and its receipt together in the private instance directory. An approved restore appends a revision with the selected historical values. The stored history belongs to that installed definition and instance. Discover readers see only the effective name. Self-description and style remain local to the Owner review until an authorized device explicitly selects `/persona` or `/recall+persona`. After an edit or restore, approve a fresh processor disclosure for that Persona revision. Restoring previous text leaves prior disclosure grants unusable. The journal currently holds up to 2 MiB. Keep sensitive source material in its existing private storage and use the edit document for the descriptive fields you intend to retain in the coordinator's revision history.

The current revision is selected by a private, scope-bound head containing its revision and journal digest. The coordinator writes the complete inactive journal first and publishes the head last. An interrupted write before publication leaves the previous revision active. After an uncertain write, read the current revision before repeating the operation. A missing, older or altered active journal makes Persona unavailable. The coordinator does not fall back to another copy or to revision zero after an anchored revision. Keep both journal images and their head in a consistent backup. Each journal image is bounded to 2 MiB.

A valid journal from the previous single-file format is anchored on its first read with its existing revision. This upgrade cannot verify backups restored before the first anchor. The local head detects independent loss or rollback of a journal while the head remains trusted. A coordinated rollback of all of the relevant trust data, including the head and matching journal, is outside this protection.


## Review a single anniversary reminder

A dated Persona can have one owner-requested reminder for a given local year. A fixed or unspecified age has no annual event. Read `calendar.next_anniversary` with `harw uia persona --device DEVICE --instance UIA show`. For an anchored age, an optional `birthday` such as `{"month":6,"day":15}` selects the day of the annual change. Use `"leap_day":"march1"` to move February 29 to March 1 in non-leap years.

With an enrolled owner notebook, choose an existing owner-authored note and supply its exact revision. Set `DUE` and `EXPIRY` to absolute RFC 3339 instants on that same local anniversary. Use the calendar’s IANA zone for `ZONE`. The usual notebook limits apply, including the underlying grant deadline and the 366-day maximum horizon.

```sh
harw uia notebook --device DEVICE --instance UIA anniversary \
  --id annual-2027 --note NOTE --revision 1 --time-zone ZONE \
  --due-at DUE --expires-at EXPIRY --quiet-from 22:00 --quiet-until 08:00
```

Check the exact note text, time, quiet hours and destination. Repeat with `--confirm TOKEN` to schedule one delivery to that device’s reminder inbox. This does not start inference, send messages to the conversation or repeat next year. The owner can cancel the schedule or mute the topic with `harw uia outreach --device DEVICE --instance UIA mute --space persona --fact birthday`. An active pause, quiet time, mute, changed Persona, changed source or expired approval suppresses a due notification. A completed occurrence cannot be repeated from another device.
