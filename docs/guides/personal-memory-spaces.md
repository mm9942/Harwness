# Personal UIA memory spaces

Use the Linux `onion` build and an installed Personal UIA. These commands
run locally under the operator's OS account for an enrolled Owner device.
The authenticated Owner membership, device key, tenant and installed
instance must still match. Only the active host can perform work. Revocation
and cleanup remain available while the local instance is paused.

| `--memory-mode` | Residence | Model use |
| --- | --- | --- |
| `hosted` (default) | Current instance directory | Explicit hosted recall, independently granted to this processor and canonical conversation |
| `local` | Device-specific encrypted state outside the transferable profile | Direct API call with one-use consent or in-process GGUF |
| `private` | Separate device-specific encrypted state outside the transferable profile | In-process GGUF only |

The three selections, write destinations, records and grants are independent.
A name can occur in multiple spaces. The host can discover only the hosted
set through the conversation. The local modes require an existing installation
and current local enrollment records. They can operate while disconnected
from the gateway. They cannot detect a revocation that has not reached those
records. There is no automatic cloud sync, offline cache or queued write.

The following shell functions shorten the commands. Set `DEVICE` and
`INSTANCE` to the installed identifiers. Set `EXPIRY` to a fixed future RFC
3339 timestamp within 24 hours. An inference grant must end no later than its
read and send grants. Use the same timestamp for preview and confirmation.

```sh
memory_spaces() {
  harw uia memory --device "$DEVICE" --instance "$INSTANCE" spaces "$@"
}
local_memory() {
  memory_spaces --memory-mode local "$@"
}
```

## Review every change

First run a mutation with a new stable `--mutation-id` made of lowercase
letters, digits and hyphens. Check the preview and repeat exactly the same
command, including its stdin, with `--confirm` and the returned confirmation
value. Each example below shows the preview invocation. Confirm each step
before starting the next. Repeating an applied mutation with the same ID
returns its receipt. Changed input, a stale revision or an expired grant
requires a new review. Send private text through stdin and avoid logging it
or placing it in shell arguments.

```sh
memory_spaces status
memory_spaces create --space ideas --mutation-id create-ideas
memory_spaces select --read ideas --write ideas --expected-revision 0 --mutation-id select-ideas
memory_spaces grant --space ideas --right write --expires-at "$EXPIRY" --mutation-id ideas-write
memory_spaces write --space ideas --fact sketch --expected-revision 0 --mutation-id first-sketch
memory_spaces grant --space ideas --fact sketch --right read --expires-at "$EXPIRY" --mutation-id sketch-read
memory_spaces read --space ideas --fact sketch
memory_spaces inspect --space ideas --fact sketch
memory_spaces search --limit 4
```

Supply one fact to `write` and keywords to `search` on stdin. The search
evaluates only authorized records in the explicitly selected spaces. It
ranks by matching terms and then by update time. The scan stops at 64
authorized records. A suspended or unavailable source or a truncated scan
produces partial coverage. A query with no matches says nothing about
unselected or unauthorized records. No embeddings or search history are sent
to a provider.

For mixed inputs create additional spaces and use one replacement profile,
for example `select --read ideas,project --write drafts --expected-revision 1`.
Omit `--write` to disable writes. Each write needs a matching current
write grant and record revision. There is no fallback destination. An
explicit derivative uses `write --space drafts --fact summary --derived-from
ideas:sketch` with its usual revision and mutation ID. Each source first
needs a separate `grant --right derive --destination drafts` as well as read
access. A derivative remains dependent on its exact contributing grants.
Derived copies cannot be re-exported as new source facts. Private mode
disallows transfers.

## Manage hosted memory from an Owner client

On the current host, choose the exact device and hosted spaces. The device
needs Owner membership, the approval opt-in, steering and a live grant for
discovery, reading and sending. Share only the intended operations. As with other
operator changes, review the preview and repeat it with `--confirm`. Use a
fixed `EXPIRY` no later than the device grant expiry and within 24 hours.

```sh
memory_spaces clients share --spaces ideas --view --expires-at "$EXPIRY" --mutation-id view-ideas
memory_spaces clients status
memory_spaces clients share --spaces ideas,drafts --view --save --forget --select --revoke --expires-at "$EXPIRY" --mutation-id edit-ideas
memory_spaces clients revoke --mutation-id close-memory
```

Each share replaces the device's previous policy. A share without any
operation flags allows overview and name search. The overview lists only
the chosen spaces. Search covers only selected, online records with a live
read grant. It matches space and fact names and returns at most 16 rows per
page. Only direct hosted spaces belong in `--spaces`. A separate option
allows exact project facts as described below. Profile mounts, derivatives,
remote sources, local stores and private stores are excluded. Grant
indicators show approvals that can be withdrawn. They do not predict model
or contact availability.

| Operator flag | Additional client operation |
| --- | --- |
| `--view` | Read a single authorized fact by exact space and name. The text limit is 3 KiB. |
| `--save` | Create or replace direct text at the selected online destination under an independent write grant. Replacing a record requires its current read grant and revision. |
| `--forget` | Forget the exact readable revision and retire dependent copies. Existing transcripts and exports may remain. |
| `--select` | Replace a fully visible profile by revision. Select up to eight read spaces and at most one online write destination with a write grant. |
| `--revoke` | Withdraw this device's read, inference or outreach approval by exact grant revision. |

Use the SDK's `AssistantPresentationClient::memory` or `memory_if_current`.
Start with `Overview` or the first page of `Search` and retain its sharing
revision. Present it on subsequent pages, `Get` and every mutation. Use zero
only for a new record or an initial selection. Check `can_select` and
`can_save` on current results. Grant creation and expiry extension stay on
the host. An edit retires existing read and disclosure approvals. Reapprove
the new revision locally before trying to read it.

An overview or search with `partial` set means some selected sources could
not be checked. An empty partial page cannot establish that no matches
exist. Unavailable project entries disclose no names. If a project-only
policy has no usable entries, the visit fails closed.

The host binds a share to this profile, directory, catalog, coordinator
epoch, device membership and grant. After a change, review a new share
locally. An interrupted mutation may have committed. Repeating the exact
request under the same live policy returns only the previous receipt.
`clients revoke` closes this channel for the device and leaves underlying
source grants intact. Revoke those separately as needed.

## Read existing project or profile facts

```sh
memory_spaces sources
memory_spaces mount --project-key "$PROJECT_KEY" --space project --fact deadline --expected-revision 0 --mutation-id mount-deadline
memory_spaces mount --profile-source --space preferences --fact language --expected-revision 0 --mutation-id mount-language
```

Use a project key already listed by `sources`. It must come from the trusted
project registry. The operator chooses one existing fact by name. The owner
reviews its source digest and update time. The command stores a sealed
reference under the selected alias. It does not duplicate the fact body.
Select that alias for reading, then grant specific read and processor rights
as above. The source is rechecked on use. A changed record requires an
explicit refresh at the current reference revision and new grants. A
withdrawn project trust, inaccessible source, replaced file or mismatched
owner blocks use. Project and profile mounts cannot receive writes, transfers
or background access. A local `forget` removes the reference. The original
fact remains under its existing project's or profile's controls. Private mode
does not offer these mounts.

### Read an exact project fact on one approved Owner device

After mounting, selecting and granting read access to a project fact, the
host owner may choose up to eight exact project entries for this device.
Use an expiry within every underlying read grant. The first example shares
only one project fact. The second replaces that policy and adds a direct
space. Review the project key, selected alias, name, revisions, digest and
expiry before confirming each command. A project-only policy requires
`--view` and accepts no editing permissions.

```sh
memory_spaces clients share --project-records project:deadline --view --expires-at "$EXPIRY" --mutation-id view-deadline
memory_spaces clients share --spaces ideas --project-records project:deadline --view --expires-at "$EXPIRY" --mutation-id view-ideas-deadline
memory_spaces clients unproject --space project --fact deadline --mutation-id hide-deadline
```

Only `Get` for the approved name returns the reviewed text. Overview and
search return metadata marked `project`. The client receives no project
path, raw file, other records or automatic updates. Mutating permissions
apply only to the direct spaces. While a project is selected, change source
selection locally. `unproject` removes one device approval, keeping the
local reference and its read grant. It also invalidates old client sharing
revisions. Removing the last approved entry closes a project-only policy.

The host rechecks the local selection, read grant, mounted revision, project
identity, directory placement and file identity before release. The home,
project and mounted directories must belong to the host account and disallow
group and public writes. Changing the approved versions or their placement
requires fresh approval. Rewriting the trust registry, including
for an unrelated project, also invalidates existing project projections.
Direct spaces remain available under their own live permissions. Previously
delivered text may remain on the device.

## Hosted release and withdrawal

```sh
memory_spaces grant --space ideas --fact sketch --right inference --allow-canonical-readership --expires-at "$EXPIRY" --mutation-id allow-sketch
memory_spaces grant --space project --fact deadline --right inference --allow-canonical-readership --expires-at "$EXPIRY" --mutation-id allow-deadline
```

With a live conversation send grant and both exact read grants in place,
the authorized user can submit a message such as
`/recall-spaces ideas:sketch,project:deadline How should I plan the drawing?`.
Each source is explicitly attributed. Adding `+persona` to the directive also
requires an independently approved Persona. The request fails as a whole
if a selected record fails admission or the combined projection exceeds its
budget. For a derivative, every source needs its own current inference grant.
A single eligible low-risk record can separately receive `--right outreach`
with `--allow-background --allow-canonical-readership`. That step grants no
standing permission to initiate contact.

```sh
memory_spaces revoke --space ideas --fact sketch --right inference --mutation-id stop-sketch
memory_spaces availability --space ideas --online false --mutation-id pause-ideas
memory_spaces forget --space ideas --fact sketch --expected-revision 1 --mutation-id forget-sketch
```

Use `write` at the current revision for a correction. Read and processor
grants must be reissued. Withdrawing source rights and forgetting records
invalidate affected derived data. A tombstone prevents reuse of an old
revision. Previously sent requests, exports and prior canonical replies
can still reveal old information.

## Separate local conversations

Use `local_memory` for each step of the initial setup, including the read
grant. A hosted grant never imports an existing fact into this store. The
following command reads the question from stdin. Review the API provider,
model, endpoint origin, precise routing commitment, source revisions, optional
previous turn and expiry. Confirm with the same question and mutation ID.

```sh
local_memory ask --thread art --provider-id "$PROVIDER" --model-id "$MODEL" \
  --allow-api --records ideas:sketch --expires-at "$EXPIRY" --mutation-id question-one
local_memory history --thread art
local_memory show-turn --turn question-one
local_memory forget-turn --turn question-one --mutation-id remove-one
```

Supported API routes are installed, enabled `openai-chat`, `ollama` and
`anthropic-messages` backends with an exact one-shot route over HTTPS or
loopback. The regular credential resolver handles configured secret
references. An API server, including one on loopback, may log or retain
submitted data. By default the local path sends only the question, selected
evidence, one explicitly selected previous exchange if any, and fixed
instructions.

For either local or strict offline private `ask`, add `--persona` to include
the presentation and style of the locally installed definition. Review the
definition and Persona digest in the preview. For an API request this also
authorizes sending those fields to the selected provider. Hosted edits,
learned preferences and conversation history stay separate. To continue
from such an exchange with `--previous`, approve the same Persona again.

There is no hosted conversation request, implicit history, tool execution or
model fallback. Use `--previous question-one` in the same thread for an
explicit continuation. Its contributing records must be reselected and
authorized. The same applies to a derived fact and its sources. A revoked
source or a changed profile during processing suppresses publication of the
late answer. A pending attempt after interruption is never resubmitted
automatically. Inspect `history` for its status. Forgetting a local turn
also removes its dependent continuations.

## Strict offline model

Use a build with `uia-local-llama`. Install one trusted compatible GGUF file
at `<harw-home>/uia-offline-models/<model-id>.gguf` with a private 0700 parent
and a single-link 0600 file. Use a lowercase slug as the model ID. Preview
and confirmation each hash the file. The engine opens the checked file
descriptor and runs locally. No API credentials, model download, project
mount or fallback model are selected by this route.

```sh
memory_spaces --memory-mode private ask --thread journal --provider-id local-gguf \
  --model-id "$LOCAL_MODEL" --expires-at "$EXPIRY" --mutation-id private-one
```

Omit `--records` to supply no memories or name only previously authorized
private records. Strict offline inference remains unavailable if the engine,
model or local identity cannot be verified. The private text route refuses
tools, background results, image processing, dynamic instructions and
template fallback. Its offline guarantee covers that application path.
Operating-system isolation and a trustworthy native runtime remain separate
deployment requirements. The [data flow inventory](../planning/pr180-persistent-uia/provider-mcp-egress.json)
also identifies which other paths disclose content to external processors.

## Selective reads across hosts

The optional Linux `onion-internal-probe` feature supports live read-only
federation between a hosted source and a local runtime. Both owners must
trust the independently enrolled Internal service identities and the
operators controlling them. The serving owner delegates to the approved
Internal reader host, which enforces the named local device, installation
and purpose. The reader host sees the released plaintext. A compromised
reader host could retain a copy. Matching usernames, ordinary Client pairing,
and peer-work enrollment do not enable this service.

Configure the [pinned Internal service](../planning/onion-dual-plane/09-rotation-integration.md)
on both hosts. Use independent Internal and Client identities, separate
private directories and a trusted pin for each other in `peers`. The
private `HARW_INTERNAL_PROBE_CONFIG` file must be available to the matching
owner CLI and publisher. The reader also needs its local AuthHub service
identity. Add these separate sections to the respective files. Replace the
examples with the enrolled identities and exact current publication.

On the source host, add the following opt-in and restart the service.

```toml
[memory]
device = "source-owner-device"
receive = true
```

On the reader, pre-create an independent owner-only outbound directory
with private `state` and `cache` children for Arti. Add one destination
entry per approved source.

```toml
[memory]
device = "reader-owner-device"

[[memory.destinations]]
node = "source-internal-node"
service = "source-internal-service"
locator = "<exact enrolled Onion locator including port>"
locator_generation = 1
outbound_directory = "/absolute/private/path/to/memory-reader"
```

Use the review process above for every mutation. Set `DEVICE` and `INSTANCE`
to the identifiers on the host where the command runs.

1. On the reader, run
   `local_memory remote offer --peer source-internal-node`. Send just the
   `offer` JSON object over a trusted private channel. No source query is
   issued by this command.
2. On the source, activate the specific project or profile reference,
   or create a hosted space with `create --space colors --shared` and
   populate it using the ordinary explicit write workflow. Select it for
   reading and grant the owner `read` on the exact fact.
3. On the source, supply the reader's offer on stdin to
   `memory_spaces remote share --space colors --fact indigo --expires-at "$EXPIRY" --mutation-id share-one`.
   Inspect both service identities, device, processor, source and expiry.
   After confirmation, pass just `details.ticket` to the reader. Retain
   `details.ticket_id` for revocation. These commitments carry metadata,
   including a digest of the text. Protect them like the corresponding fact.
4. On the reader, supply the compact ticket on stdin to
   `local_memory remote attach --alias palette --expires-at "$EXPIRY" --mutation-id attach-one`.
   After confirmation, check `local_memory status`. An attachment is a
   reference with unchecked availability. The ticket alone cannot authorize
   a remote read.
5. On the reader, run `local_memory remote read --alias palette`, or supply
   keywords on stdin to `local_memory remote search --sources palette`.
   Search accepts up to four comma-separated, explicitly activated aliases.
   It fetches only the approved records, checks their current grants again,
   and ranks locally. The source receives no query text. Unavailable
   responses produce partial coverage or a refusal.

For a separate model grant, repeat the exchange with an offer specifying
`--provider-id "$PROVIDER" --model-id "$MODEL" --allow-api`. Omit
`--allow-api` for a verified local GGUF. Use a different alias, such as
`palette-model`. A display grant cannot be used for processing. A processor
grant cannot be used for direct display. Review the one-use question and
processor by supplying the question on stdin.

```sh
local_memory remote ask --sources palette-model --provider-id "$PROVIDER" \
  --model-id "$MODEL" --allow-api --expires-at "$EXPIRY" --mutation-id remote-question
```

The preview uses locally stored commitments only. Confirmation reserves
the request before retrieving any evidence. The reader rechecks all sources
before inference and before returning an answer. Missing or changed evidence
blocks the whole request. No prompt, evidence cache, conversation history or
answer is saved by this operation. Retrying only reports the receipt. Data
already transmitted to an authorized peer or API may still be retained there.

Withdraw either approval independently. Source `read` withdrawal, correction,
forget, expiry, an unavailable source, a changed source epoch, an invalid
project pin, or a changed service identity also prevents further use.
After a source restart, new approval is needed for the new host epoch.
The pinned configuration, ordinary owner membership, both current grants
and exact service generation remain mandatory at use time.

```sh
memory_spaces remote unshare --ticket-id "$TICKET_ID" --mutation-id withdraw-one
local_memory remote detach --alias palette --mutation-id detach-one
```

## Custody and scope

The encrypted store uses the Harw V3 envelope. Keep `memory-spaces-*`,
`.memory-floor-*` and `.uia-key-memory-*` owner-private. Exclude local and
private state from synchronization and general backups. Protect custodian
keys independently. A missing key or stale snapshot prevents reads. Disk
encryption here does not defend against a compromised OS account or a
complete rollback of keys and all state. The CLI activates local stores and
exact read-only references on explicitly enrolled Internal services. Remote
filesystem access, synchronization, remote writes and mobile private-room
extensions are outside this interface.
