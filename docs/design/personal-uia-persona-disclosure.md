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

Send `/persona How would you describe yourself?` in the selected personal conversation from the enrolled device. The prefix selects disclosure for that message. Messages without the prefix continue to use ordinary conversation. The model may repeat the disclosed fields in its reply, which can be seen by the authorized readers of the canonical conversation.

To stop future Persona disclosures, preview the revocation and confirm it with its own token.

```sh
harw uia persona --device DEVICE --instance UIA revoke
harw uia persona --device DEVICE --instance UIA revoke --confirm TOKEN
```

Revocation does not erase prior replies. A changed compiled definition, device binding, SendMessage grant or configured processor requires a fresh Persona approval. The command can omit `--instance` when the selected profile has exactly one Personal UIA for the owner.
