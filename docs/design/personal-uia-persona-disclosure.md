# Personal UIA Persona disclosure

The owner can explicitly allow an enrolled device to send the selected UIA's compiled name, self-description and communication style to its configured model. This command needs a current SendMessage and ReadConversation grant for that device and an exact catalog definition with typed Persona metadata.

```sh
harw uia persona --device DEVICE --instance UIA grant \
  --expires-at RFC3339_TIME --allow-canonical-readership
```

The preview displays the three fields the processor would receive, their exact digest and the selected provider and model. The deadline must be within 24 hours and at or before the underlying device grant's expiry. Repeat the command with the printed token to approve those exact inputs.

```sh
harw uia persona --device DEVICE --instance UIA grant \
  --expires-at RFC3339_TIME --allow-canonical-readership --confirm TOKEN
```

Send `/persona How would you describe yourself?` in the selected personal conversation from the enrolled device. This selects the Persona for one message. The model may repeat the disclosed fields in its reply, which can be seen by the authorized readers of the canonical conversation.

To include one separately approved fact in the same message, send `/recall+persona timezone What time should we meet?` Replace `timezone` with the exact fact name. The gateway checks both approvals for the same device, conversation and model destination. If either approval is missing or stale, the combined request stops. The earlier expiry applies to the reply. A [reviewed correction](personal-uia-memory-forget.md) supplies the latest approved version of the fact.

Use `/recall timezone What time should we meet?` for the fact alone. Only the leading command selects a disclosure. Quoting another command in the question leaves that selection unchanged.

To stop future Persona disclosures, preview the revocation and confirm it with its own token.

```sh
harw uia persona --device DEVICE --instance UIA revoke
harw uia persona --device DEVICE --instance UIA revoke --confirm TOKEN
```

Revocation does not erase prior replies. A changed compiled definition, device binding, SendMessage grant or configured processor requires a fresh Persona approval. The command can omit `--instance` when the selected profile has exactly one Personal UIA for the owner.

The shared Recall and Persona processor check includes the exact configured endpoint, API, model, authentication settings and routing headers. The gateway rereads the selected profile before each disclosure. Reload the gateway after changing its model configuration and explicitly review each affected disclosure again. Grants created before processor policy v2 also need one fresh confirmation. The upgrade never carries them forward automatically. Rotate a credential's configured reference if changing accounts. A rotation within the same reference does not identify a different account to this check.

## Review and restore a revision

Use `harw uia persona --device DEVICE --instance UIA show` to read the current revision. Revision `0` inherits the installed Persona. For a descriptive edit, place the exact field operations in a local JSON file.

```json
{
  "name": { "set": "Example" },
  "communication_style": "inherit"
}
```

The supported keys are `name`, `self_description` and `communication_style`. Omit a key to leave it alone. `inherit` restores that field from the installed definition. Confirm a change with the same file and the preview token. Include `--allow-discover-readership` in both calls whenever the effective name changes so that already authorized Discover viewers can see the new name.

```sh
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership
harw uia persona --device DEVICE --instance UIA edit --patch persona.json --allow-discover-readership --confirm TOKEN
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership
harw uia persona --device DEVICE --instance UIA restore --revision 0 --allow-discover-readership --confirm TOKEN
```

The coordinator stores the reviewed revision and its receipt together in the private instance directory. An approved restore appends a revision with the selected historical values. The stored history belongs to that installed definition and instance. Discover readers see only the effective name. Self-description and style remain local to the Owner review until an authorized device explicitly selects `/persona` or `/recall+persona`. After an edit or restore, approve a fresh processor disclosure for that Persona revision. Restoring previous text leaves prior disclosure grants unusable. The journal currently holds up to 2 MiB. Keep sensitive source material in its existing private storage and use the edit document for the descriptive fields you intend to retain in the coordinator's revision history.

The current revision is selected by a private, scope-bound head containing its revision and journal digest. The coordinator writes the complete inactive journal first and publishes the head last. An interrupted write before publication leaves the previous revision active. After an uncertain write, read the current revision before repeating the operation. A missing, older or altered active journal makes Persona unavailable. The coordinator does not fall back to another copy or to revision zero after an anchored revision. Keep both journal images and their head in a consistent backup. Each journal image is bounded to 2 MiB.

A valid journal from the previous single-file format is anchored on its first read with its existing revision. This upgrade cannot verify backups restored before the first anchor. The local head detects independent loss or rollback of a journal while the head remains trusted. A coordinated rollback of all of the relevant trust data, including the head and matching journal, is outside this protection.
