# Personal UIA memory spaces

Use the Linux `onion` build and an installed Personal UIA. These commands
run locally under the operator's OS account for an enrolled Owner device.
The authenticated Owner membership, device key, tenant and installed
instance must still match. Only the active host can perform work. Revocation
and cleanup remain available while the local instance is paused.

| `--memory-mode` | Residence | Model use |
| --- | --- | --- |
| `hosted` (default) | Current instance directory | Hosted recall, explicit or switched on for the pinned conversation, independently granted to this processor and canonical conversation |
| `local` | Device-specific encrypted state outside the transferable profile | Direct API call with one-use consent or in-process GGUF |
| `private` | Separate device-specific encrypted state outside the transferable profile | In-process GGUF only |

The three selections, write destinations, records and grants are independent.
A name can occur in multiple spaces. The host can discover only the hosted
set through the conversation. The local modes require an existing installation
and current local enrollment records. They can operate while disconnected
from the gateway. They cannot detect a revocation that has not reached those
records. There is no automatic cloud sync, offline cache or queued write.

The following shell functions shorten the commands. Set `DEVICE` and
`INSTANCE` to the installed identifiers. Some commands need an end. For those,
set `EXPIRY` to a fixed future RFC 3339 timestamp within 24 hours and use the
same timestamp for preview and confirmation.

```sh
memory_spaces() {
  harw uia memory --device "$DEVICE" --instance "$INSTANCE" spaces "$@"
}
local_memory() {
  memory_spaces --memory-mode local "$@"
}
```

## How long an approval lasts

| Approval | Without `--expires-at` | With `--expires-at` |
| --- | --- | --- |
| Named fact or single-purpose Persona, Owner device | Ends with the current device grant | Any future time up to the end of the device grant |
| Named fact or single-purpose Persona, other device | Refused | Within 24 hours and no later than the device grant |
| `spaces grant`, hosted | Ends with the current device grant and is bound to it | Within 24 hours without that binding. A later time up to the end of the device grant is bound to it |
| `spaces grant`, hosted, no live device grant for reading and sending | Refused | Within 24 hours. `inference`, `outreach` and `work` are always refused |
| `spaces grant`, local or private | Refused | Within 24 hours |
| `clients share` | Ends with the current device grant | Any future time up to the end of the device grant |
| `shared grant` | Lasts until you revoke it, independent of any device grant | Any future time |
| `ask`, `remote share`, `remote attach`, `remote ask` | Refused | Within 24 hours, because the recipient is another host, a processor chosen for one question, or a local copy of such a release |

If the device grant [lasts until you revoke it](personal-device-access.md),
so does an undated approval. The preview then shows `until_revoked: true` and
an empty `expires_at`. An undated approval belongs to that exact device grant.
It ends when the grant is revoked or replaced. An approval that lasts until
revoked does not work while the device is not an Owner device. It works again
if the device regains that role under the same grant. Revoke it to end it for
good. After you renew a device grant, approve again what should continue.
Dated approvals stay as approved and are never extended.

A read grant must last at least as long as the grants built on it. An undated
`inference`, `outreach`, `work` or `derive` grant is refused while its read grant ends
earlier. Renew the read grant without an end, or give the new grant an end.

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
memory_spaces grant --space ideas --right write --mutation-id ideas-write
memory_spaces write --space ideas --fact sketch --expected-revision 0 --mutation-id first-sketch
memory_spaces grant --space ideas --fact sketch --right read --mutation-id sketch-read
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
operator changes, review the preview and repeat it with `--confirm`. A share
ends with the device grant. Add `--expires-at` for an earlier end.

```sh
memory_spaces clients share --spaces ideas --view --mutation-id view-ideas
memory_spaces clients status
memory_spaces clients share --spaces ideas,drafts --view --save --forget --select --revoke --mutation-id edit-ideas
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
| `--manage-shared` | Manage the spaces that your assistants share, as described [below](#share-memory-between-your-assistants). Reading a text there also needs `--view`. |
| `--grant` | Grant rights on these spaces and their direct facts, as described [below](#grant-rights-from-an-owner-client). It also shows the names of facts without any right. |

Use the SDK's `AssistantPresentationClient::memory` or `memory_if_current`.
Start with `Overview` or the first page of `Search` and retain its sharing
revision. Present it on subsequent pages, `Get` and every mutation. Use zero
only for a new record or an initial selection. Check `can_select` and
`can_save` on current results. Without `--grant`, new rights and later ends
stay on the host. An edit retires existing read and disclosure approvals. A
device with `--grant` offers them again for the new revision. Each one needs
a new preview and confirmation. Otherwise, reapprove the new revision on the
host before trying to read it.

An overview or search with `partial` set means some selected sources could
not be checked. An empty partial page cannot establish that no matches
exist. Unavailable project entries disclose no names. If a project-only
policy has no usable entries, the visit fails closed.

The host binds a share to this profile, directory, catalog, coordinator
epoch, device membership and grant. A share also ends when the coordinator
restarts with a new epoch. After a change, review a new share locally. An interrupted mutation may have committed. Repeating the exact
request under the same live policy returns only the previous receipt.
`clients revoke` closes this channel for the device and leaves underlying
source grants intact. Revoke those separately as needed.

### Grant rights from an Owner client

Add `--grant` to a share if the device may give rights itself. The switch is
off by default. An existing share never gains it. Add `--revoke` if the
device should also withdraw rights.

```sh
memory_spaces clients share --spaces ideas --view --save --revoke --grant --mutation-id grant-ideas
```

The memory view of the terminal, web and Android clients then lists each
space and direct fact with its rights. Older hosts and clients keep working
without this list.

- Read, model access and initiative belong to one fact. Write covers a whole
  space. Each right is granted alone, and read comes first.
- You review the exact right, device, end and model before you confirm. For
  model access and initiative, you also confirm that the text goes to that
  model and stays readable in the main conversation.
- A right for the device itself lasts until you withdraw it, provided its
  device grant does too. An assistant cannot propose or confirm a right.
- For another Owner device, you choose an end or none. This makes only a
  proposal, which lapses after 7 days. On the host, `clients status` for that
  device lists it with the command that grants it.
- Withdrawing read also ends model access, initiative and derived entries of
  that fact. A right has no effect while its space is not selected on the
  device.

Project facts, profile mounts, derived facts and local, private or remote
stores cannot be granted this way.

With the same `--grant` switch and `--view`, the owner can also let one model
of a chat on the phone use one fact. Each approval covers one exact revision
and one destination: a model on the phone, or one provider, model and address.
It lasts until you withdraw it or the read right ends. Read access alone never
allows this use. The rules above do not apply here: pinned project facts can
be released too, except from projects with their own memory. The host hands out
the text for one message and for at most two minutes. It cannot take back text
that was already delivered. Client and host must both support
`assistant.memory.release.v1`.

## Share memory between your assistants

Several of your own assistants on the same host can use one shared space. It
is stored apart from the spaces of each assistant. This works in hosted mode
only. The review rule above applies here too: check the preview, then repeat
the same command with `--confirm`.

This differs from `create --shared`, which marks one assistant's own space
for release to other hosts.

Set `OTHER` to the instance ID of the assistant that should get access.

```sh
memory_spaces shared create --space team --mutation-id create-team
memory_spaces shared list
memory_spaces shared grant --space team --assistant "$OTHER" --right read --mutation-id team-read
memory_spaces shared grant --space team --assistant "$INSTANCE" --right write --mutation-id team-write
memory_spaces shared write --space team --fact plan --expected-revision 0 --mutation-id first-plan
memory_spaces shared show --space team
memory_spaces shared read --space team --fact plan
```

A new space gives no assistant access. `list` shows the shared spaces and the
possible recipients. `show` lists the entries and grants of one space without
any text.

Reading and writing are separate rights:

- A read grant lets the assistant use every entry of the space in a
  conversation, including entries you add later. Its preview lists the
  current entries and the provider and model that will receive them. If the
  assistant's model route changes, the grant stops working until you grant
  it again.
- A write grant lets you add entries in the name of that assistant. Add
  `--purpose lessons` for the separate right to store reviewed lessons. That
  right does not cover the `shared write` command.

`shared write` reads the text from stdin. The author is the assistant named
by `--instance`, and it needs its own write grant. Every entry names its
author. Only the author can correct an entry. You can forget any entry.

Without `--expires-at`, a grant lasts until you revoke it. A paused assistant
has no access until it is resumed.

Retiring an assistant ends its own rights on shared spaces. The spaces, their
records and the rights of other assistants stay. See
[Retire an assistant](../setup/personal-uia-lifecycle.md#retire-an-assistant).

To use an entry, name it in a message to an assistant with read access, for
example `/recall-spaces team:plan What is next?`. The message still needs a
live send grant for the device. If the assistant has an own space called
`team`, that space always wins, even while it is offline or not approved. Give
shared spaces names that your assistants do not use themselves.

Take the revision of a grant or an entry from `show`:

```sh
memory_spaces shared revoke --space team --assistant "$OTHER" --right read --expected-revision 2 --mutation-id stop-team-read
memory_spaces shared forget --space team --fact plan --expected-revision 1 --mutation-id forget-plan
```

Both also work while the assistant is paused. Earlier transcripts and exports
can still contain the text.

### Manage shared memory from an Owner client

The device needs `--manage-shared` in its share. The switch is separate from
`--view` and `--save`. Because each share replaces the previous policy, repeat
the other flags you want to keep.

```sh
memory_spaces clients share --spaces ideas --view --manage-shared --mutation-id manage-shared
```

On the client, start with the overview. It prints a review value for the
shared view. Every answer prints a new one, so always use the latest.

```sh
harw uia chat --host "$HOST" --instance "$INSTANCE" memory overview
harw uia chat --host "$HOST" --instance "$INSTANCE" memory shared spaces --review "$REVIEW"
harw uia chat --host "$HOST" --instance "$INSTANCE" memory shared preview --space team --assistant "$OTHER" --right read --review "$REVIEW"
harw uia chat --host "$HOST" --instance "$INSTANCE" memory shared grant --space team --assistant "$OTHER" --right read --proof "$PROOF" --review "$REVIEW"
```

`preview` changes nothing and prints the proof for `grant`. The proof is valid
only for exactly these values. If the space, the recipient or its model
changes, preview again. `grant` first shows the change. Repeat it with
`--confirm` and the printed value. The other commands are `space`, `get`,
`create`, `revoke`, `save` and `forget`.

Client and host must both support `assistant.memory.spaces.v2`. With an older
host, the overview has no entry for shared memory, and the client sends
nothing about it. In the SDK, `memory_if_current` returns this support
together with the reply. It describes only that one connection and grants
no right.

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
The share must end no later than every underlying read grant. The first
example shares only one project fact. The second replaces that policy and
adds a direct space. Review the project key, selected alias, name, revisions, digest and
expiry before confirming each command. A project-only policy requires
`--view` and accepts no editing permissions.

```sh
memory_spaces clients share --project-records project:deadline --view --mutation-id view-deadline
memory_spaces clients share --spaces ideas --project-records project:deadline --view --mutation-id view-ideas-deadline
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
memory_spaces grant --space ideas --fact sketch --right inference --allow-canonical-readership --mutation-id allow-sketch
memory_spaces grant --space project --fact deadline --right inference --allow-canonical-readership --mutation-id allow-deadline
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

A single direct record can also receive `--right work` with the same two flags.
A read-only cycle or a research run can then name it, see
[the command reference](../cli.md#give-one-background-task-selected-memories).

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

## Choose a memory profile for a conversation

A profile decides which spaces a conversation reads and where it may store. Pinning only narrows
the selection of this device. It changes no grant, model route or transcript.

```sh
harw uia memory spaces profile list
harw uia memory spaces profile show --thread THREAD
harw uia memory spaces profile default --preset PRESET --expected-revision N
harw uia memory spaces profile pin --preset PRESET --expected-revision N \
  --thread THREAD --reads family,garden --write-to family
```

- `default` exists for local and private memory only and counts for new conversations.
- `--reads` lists the spaces that stay selected. `--no-memory` selects none and stands alone.
- `--automatic-recall` exists for hosted memory only and is off by default. The assistant then also
  uses matching entries that you did not name, at most 8 per message. Each entry needs the same read
  and model grants as an explicit recall. A new pin without the switch turns it off. A message with
  `/recall` or `/recall-spaces` uses only the entries it names.
- Spaces shared between assistants are not affected.
- The first local question pins its thread. Existing threads keep the built-in preset.
- A store holds at most 128 pins, and a pin you chose cannot be removed. When only chosen or used
  pins are left, new local threads and new pins are refused.
- After the first pin or default, an older Harwness version cannot open that store.

## Separate local conversations

Use `local_memory` for each step of the initial setup, including the read
grant. Every grant here needs `--expires-at "$EXPIRY"`. A hosted grant never
imports an existing fact into this store. The following command reads the question from stdin. Review the API provider,
model, endpoint origin, precise routing commitment, source revisions, optional
previous turn and expiry. Confirm with the same question and mutation ID.

```sh
local_memory ask --thread art --provider-id "$PROVIDER" --model-id "$MODEL" \
  --allow-api --records ideas:sketch --expires-at "$EXPIRY" --mutation-id question-one
local_memory history --thread art
local_memory show-turn --turn question-one
local_memory forget-turn --turn question-one --mutation-id remove-one
```

Supported API routes are installed, enabled `openai-chat`,
`openai-responses`, `ollama` and `anthropic-messages` backends with an exact
one-shot route over HTTPS or loopback. Responses requests set the
API field `store: false`, so OpenAI does not keep the response for later
retrieval. Its abuse monitoring logs may still hold content for up to 30 days
unless the organization has approved [data controls](https://developers.openai.com/api/docs/guides/your-data).
The storage region follows the OpenAI project and its regional address, not
the location of the caller. The regular credential resolver handles configured secret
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

### Add approved sources of another host

One question can combine local records with sources of another host:

```sh
local_memory ask --thread art --provider-id "$PROVIDER" --model-id "$MODEL" \
  --allow-api --records ideas:sketch --sources palette-model --store-turn \
  --expires-at "$EXPIRY" --mutation-id question-two
```

Each name in `--sources` needs its own model grant for exactly this processor. Set it up under
[Selective reads across hosts](#selective-reads-across-hosts). You can name up to four.

- One preview lists the local records and the remote sources, and one confirmation covers both.
- Your question and your local records never go to a source host. The processor receives the
  question, the local records and the remote text together.
- If one source fails, the model is not called. The approval is used, so ask again with a new
  mutation ID.
- Without `--store-turn` only the receipt is kept. If the store keeps no transcripts,
  `--store-turn` has no effect.
- A stored turn opens only while the same ticket is attached here and has not expired. This device
  does not notice a withdrawal on the source host when it opens a stored turn.
- `remote detach` also removes the turns that used the source, with their continuations.
- Private mode, the preset `local-independent` and a pin with `--reads`, `--write-to` or
  `--no-memory` refuse remote sources.
- An older Harwness version cannot open a store that holds such a turn.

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

## Choose what a space learns and how long it keeps records

By default a space keeps every record until you delete it, and proposals wait for you. Change this with `harw uia memory ... spaces` and the operations `settings show`, `settings space`, `settings transcript` and `maintain`. A change first shows a preview, which names the records it would remove now. Repeat it with the confirmation.

- **Learning** is off, waits for your decision or keeps proposals without asking.
- **Removal** counts the days since the last change of a record. When the time is over, the record, everything derived from it and its grants end, also in other spaces. A longer time never brings a record back.
- **Review reminders** only mark a record. They remove nothing.
- **Transcripts** are kept, kept for a number of days or switched off. Without stored turns, a message cannot be linked to earlier ones.

The settings travel with a backup. Learning without asking falls back to waiting for your decision after a restore. A record that was removed by its age stays removed.

### Let the assistant remember something

Start a message with `/remember` and one fact, or choose the action on a message. By default it becomes a suggestion that waits seven days for you. In a space where learning runs without asking, a short `/remember` line of your own is saved at once and you can undo it. Quoted text, text of the assistant, instructions and sensitive content always wait. With learning off, nothing is saved.

A saved fact gives nobody a new right: a model or another assistant reads it only after your approval. You can mark a fact as sensitive, then it is used only when you name it, and give it an end date, after which it is removed.

## Renew the key

These commands work on one store at a time. Without an option that is the hosted store of this assistant. Use `local_memory` for the local store, `--memory-mode private` for the private one, and `--shared-store` for the memory that your assistants share.

```sh
memory_spaces custody status
memory_spaces custody rotate --mutation-id new-key
```

`rotate` seals everything under a new key and then removes the old one. Texts, revisions and grants stay the same. If a run is interrupted, the store stays readable. Repeat the same confirmed command to finish it. `previous_key_removed` tells you whether the old key is gone. A key has no expiry date.

## Back up and restore a store

Create a recovery key once. Keep it outside the Harwness directory and in another folder than the backups. Each folder must exist, belong to you and be writable only by you.

```sh
memory_spaces backup create-recovery-key --key-file /media/keys/memory.key --mutation-id recovery-key
memory_spaces backup create --file /media/backup/memory-1 --key-file /media/keys/memory.key --mutation-id backup-1
memory_spaces backup verify --file /media/backup/memory-1 --key-file /media/keys/memory.key
memory_spaces backup restore --file /media/backup/memory-1 --key-file /media/keys/memory.key --mutation-id restore-1
```

Except for `verify`, check the preview and repeat the command with `--confirm`. Existing files are never overwritten. The key is never displayed.

A backup holds one store. The shared memory is not part of an assistant's backup, so back it up separately with `--shared-store`. The private store also needs `--include-private`. Local conversation turns that use no entry and no remote source are included only with `--include-turns`. Entries derived from other entries are left out, because their approval ends. Temporary chats, named facts of the first memory form, the Persona and transcripts are not included.

A backup fits only the same store of the same assistant. For local and private stores it also fits only the same device enrollment. After a restore:

- All grants, device enrollments and releases have ended. Approve again what you still need.
- Automatic recall is off. Conversation profiles stay.
- Entries you deleted after the backup stay deleted, and entries you added later stay.
- If an entry differs, the text of the backup replaces the current one.

A store that exists but cannot be read is not replaced. After a lost key, first move
`memory-spaces-ID`, `.memory-floor-ID` and the matching `.uia-key-memory-*` folder to a safe place,
then restore.

## Custody and scope

The encrypted store uses the Harw V3 envelope. Keep `memory-spaces-*`,
`.memory-floor-*` and `.uia-key-memory-*` owner-private. Exclude local and
private state from synchronization and general backups. Protect custodian
keys independently, or use an encrypted backup as described above. The owner-only
key file is no hardware boundary. If you lose both this key and the recovery
key, the data is lost. A missing key or stale snapshot prevents reads. Disk
encryption here does not defend against a compromised OS account or a
complete rollback of keys and all state. The CLI activates local stores and
exact read-only references on explicitly enrolled Internal services. Remote
filesystem access, synchronization, remote writes and mobile private-room
extensions are outside this interface.
