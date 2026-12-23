# Personal UIA Persona disclosure

The owner can explicitly allow an enrolled device to send the selected UIA’s reviewed descriptive fields to its configured model. This command needs a current SendMessage and ReadConversation grant for that device and an exact catalog definition with typed Persona metadata.

```sh
harw uia persona --device DEVICE --instance UIA grant --allow-canonical-readership
```

The preview displays the effective fields the processor would receive, their exact digest and the selected provider and model. On an active Owner device, this approval ends with the current device grant. If that grant lasts until revoked, the preview shows `until_revoked: true` and an empty `expires_at`. Add `--expires-at RFC3339_TIME` to end it earlier. Any other device needs `--expires-at` with a time within 24 hours and no later than the end of its device grant. An existing approval keeps its date. Repeat the command with the printed token to approve those exact inputs.

```sh
harw uia persona --device DEVICE --instance UIA grant \
  --allow-canonical-readership --confirm TOKEN
```

Send `/persona How would you describe yourself?` in the selected personal conversation from the enrolled device. This selects the Persona for one message. The model may repeat the disclosed fields in its reply, which can be seen by the authorized readers of the canonical conversation.

The default purpose is `converse`. For another context, add `--purpose explain`, `--purpose draft`, `--purpose plan` or `--purpose explore-idea` to both approval calls. Start the corresponding message with the exact prefix, for example `/persona --purpose=plan Sketch tomorrow’s agenda.` This replaces the previous approval of this device for a single purpose. A standing approval stays in place. Each purpose has a separate digest, even when its effective text matches another purpose. A purpose selects descriptive context and grants no work, tool or model rights.

To include one separately approved fact in the same message, send `/recall+persona timezone What time should we meet?` Replace `timezone` with the exact fact name. Fact disclosure and the combined request use `converse` only. The gateway checks both approvals for the same device, conversation and model destination. If the fact approval is missing or stale, the combined request stops. The same applies to the Persona unless a standing approval covers `converse`. The earlier expiry applies to the reply. A [reviewed correction](personal-uia-memory-forget.md) supplies the latest approved version of the fact.

Use `/recall timezone What time should we meet?` for the fact alone. Only the leading command selects a disclosure. Quoting another command in the question leaves that selection unchanged.

## Use the Persona in every message

A standing approval lets every ordinary message from one Owner device use the Persona. It needs an exact `--instance` and names its purposes.

```sh
harw uia persona --device DEVICE --instance UIA grant --until-revoked \
  --purposes converse,explain,explore-idea,draft,plan --allow-canonical-readership
harw uia persona --device DEVICE --instance UIA grant --until-revoked \
  --purposes converse,explain,explore-idea,draft,plan --allow-canonical-readership --confirm TOKEN
```

The preview lists the purposes, the field categories and the fields for each purpose. The approval has no date of its own and lasts until it is revoked. Every turn also needs a live device grant for reading and sending. Without one, nothing is disclosed.

| Topic | Rule |
|---|---|
| Lessons | With `--include-lessons`, plan and draft messages can also carry accepted lessons from verified work, including ones accepted later. Without the option none is disclosed. |
| Notes | With `--include-notes FIELD,FIELD`, every message for a listed purpose can also carry accepted notes of these fields, including ones accepted later. Only notes marked with `--share-with-model` and classified as normal are sent, without their reason. A conversation excluded from memory sends none. To withdraw only the notes, repeat the approval without the option. |
| Purpose | It applies only to the listed purposes. A message for another purpose receives no Persona under this approval. |
| Edits | It covers later revisions of the approved field categories, including changed values. |
| New approval needed | A new field category, a changed definition, a changed membership or a changed model route. Until then, messages continue without the Persona. |
| Pause and resume | Pausing and resuming the assistant needs no new approval while the model and its destination stay the same. An approval also applies again after the owner returns to the approved model and destination. |
| Display name | The approved name goes to the configured model with every personal turn that uses the Persona. |
| `/persona` | It uses a matching approval for its single purpose first and otherwise the standing approval. |
| `/recall` | A plain `/recall` or `/recall-spaces` turn carries no Persona. |
| Contact | [Conversation openings](personal-uia-outreach.md) use only the approval for the single purpose `converse`, not the standing approval. |

## Withdraw the Persona

To stop future Persona disclosures, preview the revocation and confirm it with its own token. A plain `revoke` withdraws the standing approval and the one for a single purpose.

```sh
harw uia persona --device DEVICE --instance UIA revoke
harw uia persona --device DEVICE --instance UIA revoke --confirm TOKEN
```

Revocation does not erase prior replies. A changed compiled definition, device binding or configured processor requires a fresh Persona approval of either form. A replaced or revoked device grant ends the approval for a single purpose. The standing approval works again once this membership has a live read and send grant. The command can omit `--instance` when the selected profile has exactly one Personal UIA for the owner.

The shared Recall and Persona processor check includes the exact configured endpoint, API, model, authentication settings and routing headers. The gateway rereads the selected profile before each disclosure. Reload the gateway after changing its model configuration and explicitly review each affected disclosure again. Grants created before processor policy v2 also need one fresh confirmation. The upgrade never carries them forward automatically. Rotate a credential's configured reference if changing accounts. A rotation within the same reference does not identify a different account to this check.

## Read a revision from an authorized device

Discovery exposes the effective name. Even a change to an undisclosed field can advance the revision counter, so the counter requires its own grant. An Owner can preview the following grant on the coordinator.

```sh
harw uia grant-personal --device DEVICE --instance UIA --read-persona-revision
```

On an Owner device this grant lasts until it is revoked. For any other device, add `--expires-at RFC3339` with an end of the owner's choice. Check the exact device, instance, expiry and complete capability list. Repeat the same arguments with `--confirm TOKEN` using the preview token. This command replaces the device grant. Include any other access that should continue in both calls. The example grants only Discover and ReadPersonaRevision. Older grant records keep their prior fields and permissions. Granting access to a model for `/persona` is a separate decision.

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

`[persona.by_language.<tag>]` in the definition overrides pronouns and forms of address for a concrete `language`. With `auto`, these entries are part of the disclosed projection. The owner can edit the same fields per language with `by_language`. For each field, the first value present applies, in this order: the owner’s value for the language, the owner’s general value, the definition’s value for the language, the definition’s general value.

The seed of a reflection binding fills an empty field and is then part of the disclosed projection. Its sources, purpose, bounds and status are never disclosed.

Use `harw uia persona --device DEVICE --instance UIA history` to compare stored revisions before choosing one to restore. Each row shows the source, the time if it was recorded, the receipt and the changed fields. `--before` and `--limit` page through older revisions, and `--json` returns the same data.

| Keys | Value |
|---|---|
| `name`, `self_description`, `communication_style`, `gender`, `form_of_address` | Validated descriptive text |
| `pronouns`, `traits`, `interests` | List of distinct strings. An empty list clears the inherited list |
| `humor`, `relationship_style`, `language`, `user_form_of_address`, `working_style` | Validated descriptive text |
| `by_language` | Per language tag any of `pronouns`, `form_of_address` and `user_form_of_address`, each with `set` or `inherit`, for example `{"by_language":{"de":{"pronouns":{"set":["sie","ihr"]},"form_of_address":"inherit"}}}`. An empty pronoun list is rejected here, unlike in the general `pronouns`. Languages not named stay unchanged |
| `initiative` | `"reactive"` or `"proactive"`. The contact policy remains independent |
| `age` | A fictional age definition, for example `{"mode":"fixed","years":32}` or `{"mode":"birth-date","birth_date":"2000-02-29","timezone":"Europe/Berlin"}` |

The patch `{"age":{"set":{"mode":"unspecified"}}}` explicitly omits an inherited age. Use `{"age":"inherit"}` to return to the installed definition. The owner’s local `persona show` separates `created_at`, the verified instance provisioning time, from the civil calendar. For legacy instances with no recorded creation time this field is null. A timestamp, a name or an owner’s birthday can never assign a fictional age.

An anchored age takes `mode=anchored`, `years`, `as_of_local_date` and an IANA `timezone`. The anchor’s anniversary is the default birthday. In a non-leap year, the default anniversary for February 29 is February 28. The processor sees the current number of years. The anchor, time zone and birthday stay on the coordinator. A change to the projected age requires a new approval for a single purpose even if the owner did not edit any fields.

The [learning controls](personal-uia-learning.md) distinguish owner overrides, learned observations and defaults. A manual setting reserves that field for the owner. Learning and disclosure approvals are separate. Omit a key to leave it alone. `inherit` restores that field from the installed definition. Confirm a change with the same file and the preview token. Include `--allow-discover-readership` in both calls whenever the effective name changes so that already authorized Discover viewers can see the new name.

```sh
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership --confirm TOKEN
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership --confirm TOKEN
```

The coordinator stores the reviewed revision and its receipt together in the private instance directory. An approved restore appends a revision with the selected historical values. The stored history belongs to that installed definition and instance. Discover readers see only the effective name. Self-description and style remain local to the Owner review until an authorized device explicitly selects `/persona` or `/recall+persona`, or sends a message covered by a standing approval. After an edit or restore, approve a fresh processor disclosure for a single purpose. Restoring previous text leaves prior approvals of that form unusable. A standing approval covers the new revision as long as it adds no field category. The journal currently holds up to 2 MiB. Keep sensitive source material in its existing private storage and use the edit document for the descriptive fields you intend to retain in the coordinator's revision history.

The current revision is selected by a private, scope-bound head containing its revision and journal digest. The coordinator writes the complete inactive journal first and publishes the head last. An interrupted write before publication leaves the previous revision active. After an uncertain write, read the current revision before repeating the operation. A missing, older or altered active journal makes Persona unavailable. The coordinator does not fall back to another copy or to revision zero after an anchored revision. Keep both journal images and their head in a consistent backup. Each journal image is bounded to 2 MiB.

A valid journal from the previous single-file format is anchored on its first read with its existing revision. This upgrade cannot verify backups restored before the first anchor. The local head detects independent loss or rollback of a journal while the head remains trusted. A coordinated rollback of all of the relevant trust data, including the head and matching journal, is outside this protection.


## Compare a proposal before you adopt it

```sh
harw uia persona --device DEVICE --instance UIA evaluate add --purpose explain --max-chars 600 < question.txt
harw uia persona --device DEVICE --instance UIA evaluate examples
harw uia persona --device DEVICE --instance UIA evaluate run --patch persona.json
harw uia persona --device DEVICE --instance UIA evaluate run --patch persona.json --confirm TOKEN
```

The first `run` sends nothing. It shows the model, the provider, the examples, both versions of the Persona and the upper limits. The confirmed run asks each example once with the current and once with the proposed Persona. Use `--revision N` or the import options instead of `--patch` to compare another proposal. The answers are only printed. They never enter the conversation, memory or learning. The checks compare fixed rules and do not judge style. Adopt a proposal separately with `edit`, `import` or `restore`.

## Review a single anniversary reminder

A dated Persona can have one owner-requested reminder for a given local year. A fixed or unspecified age has no annual event. Read `calendar.next_anniversary` with `harw uia persona --device DEVICE --instance UIA show`. For an anchored age, an optional `birthday` such as `{"month":6,"day":15}` selects the day of the annual change. Use `"leap_day":"march1"` to move February 29 to March 1 in non-leap years.

With an enrolled owner notebook, choose an existing owner-authored note and supply its exact revision. Set `DUE` and `EXPIRY` to absolute RFC 3339 instants on that same local anniversary. Use the calendar’s IANA zone for `ZONE`. The usual notebook limits apply, including the underlying grant deadline and the 366-day maximum horizon.

```sh
harw uia notebook --device DEVICE --instance UIA anniversary \
  --id annual-2027 --note NOTE --revision 1 --time-zone ZONE \
  --due-at DUE --expires-at EXPIRY --quiet-from 22:00 --quiet-until 08:00
```

Check the exact note text, time, quiet hours and destination. Repeat with `--confirm TOKEN` to schedule one delivery to that device’s reminder inbox. This does not start inference, send messages to the conversation or repeat next year. The owner can cancel the schedule or mute the topic with `harw uia outreach --device DEVICE --instance UIA mute --space persona --fact birthday`. An active pause, quiet time, mute, changed Persona, changed source or expired approval suppresses a due notification. A completed occurrence cannot be repeated from another device.
