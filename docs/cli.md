# `harw` command line

This page describes the command tree of the `harw` program, the global
flags and session flags, the behavior of `--json`, the Harw-DoD commands
(`harw dod`), the `harw kill` process killer, and the mapping from older
spellings to the current commands. The
exact grammar of your installed build is always available via `harw --help`
and `harw <command> --help`.

## Overview

```text
harw [PROMPT] [-r [SESSION]] [--all]            Start chat (same as `harw chat`)

Working
  chat [PROMPT] [-r [SESSION]] [--all]          Interactive chat
  exec PROMPT…                                  One-shot request, no UI
  analyze [CRATE] [--workspace] [--order bottom-up|top-down]
          [--dry-run] [--max-parallel N]        Workspace dependency analysis
  session list [--all | --host ALIAS] | show ID | resume ID    Saved sessions
  session backfill-projects [--dry-run] [--since YYYY-MM-DD]    Assign old sessions to projects

Configuration
  config                                        Interactive menu (alias: settings)
  config get KEY | set KEY [VALUE]              Read/write a single key
         [--global | --project]                 (set without VALUE deletes the key)
  config permissions get | set-mode ask|auto|full
         | allow TOOL [--pattern M] | deny TOOL [--pattern M]
         | unallow INDEX | undeny INDEX
  config provider … | config model default ID
  provider list | add NAME --api DIALECT --base-url URL [--auth REF] [--models A,B]
                  [--auth-header bearer|x-api-key|api-key|none] [--no-auth]
                  [--allow-insecure-lan]
           | remove NAME | enable NAME | disable NAME
           | scan [NAME] [--free-only] [--prune]
  model                                         List models (alias: models)
  model list | info PROVIDER/MODEL | add [PROVIDER/MODEL] | edit PROVIDER/MODEL …
        | remove PROVIDER/MODEL | hide|unhide PROVIDER/MODEL… | seen PROVIDER [MODEL…]
        | visibility PROVIDER all|only|except [MODEL…] | favorite PROVIDER/MODEL [--off]
        | move PROVIDER/MODEL PLACE | test PROVIDER[/MODEL] [--set-default]
        | preset list|show|use|save|delete … | scan [NAME] [--free-only] [--prune]
        | roles … | image … | internal … | default ID | catalog [--refresh]
  auth login | token | import | status | prune [PROVIDER]
  project trust | untrust | status [DIR]

Agents and knowledge
  agent uia-new | list [QUERY] | skills [ARGS…] | plugins [ARGS…]
  agent uia-export NAME|ID [-o FILE]            Save a UIA definition; the file says what it leaves out
  agent uia-import FILE [--name NAME] [--confirm DIGEST]
                                                Preview first; the imported UIA is not active
  uia list [--device DEVICE]                    Installed UIAs and optional device setup
  uia discover --host ALIAS                     Personal UIAs visible to this device (Linux with Onion)
  uia provision-personal | configure-personal-model | grant-personal
      | revoke-personal | export-personal-reference | capabilities
      | budget | policy | work | memory | persona | cycle-personal | team
      | outreach | notebook                     (Linux with Onion)
  knowledge index [build [--source docs|knowledge] [--force] | status]
            | memory [ARGS…] | proposals [ARGS…]
            | diary today | diary show … | diary search … | diary agents | diary note
  jobs list [FILTER] | show ID | approve ID [--note TEXT]
       | deny ID [--reason TEXT] | cancel ID | retry ID
  cycle list [STATE [--limit N]] | status ID | stop ID [--reason TEXT]
  tool list [FAMILY] | describe NAME            Tool index (same data as `tool.index`)

Services
  cloud fleet control-identity --service-state DIR --service-cache DIR [--port N] [--provision]
  gateway [install|start|stop|restart|enable|disable|status]
  serve [--config-dir DIR]
  web [--socket PATH] [--system [--socket-group GROUP] | --systemd-socket]
  service install | status | uninstall
  mcp setup [SERVER] | check [SERVER]
  channel connect telegram [--pair CODE]

System
  init | onboard | doctor [--config-dir DIR]
  setup status | plan | resume | verify | start | progress | next
      | skip | unskip | cancel                  Reviewed local setup steps
      | proposals | help-chat                   Prepared setup proposals; approve nothing
  diagnose [--host ALIAS] list | status | logs | trace | compare | bundle | …
                                                Endpoint diagnosis (Linux with Onion)
  update [--check] [--channel stable|beta] [--yes] [--restart]
      | update --rollback [--yes] [--restart] | update --dismiss
  dod status | doctor | sensors
      | findings [-n N] [--severity S] [--rule ID] [--since 24h] [--job ID]
      | config check [--config PATH] | config suggest [--drop-in]
      | enable | disable | restart                 (root only)
      | warden status | warden enable | warden disable   (enable/disable root only)
      | install --print-systemd [UNIT]
  uninstall [--scope …] [--dry-run] [--yes]
  completions [SHELL] [--install | --uninstall] [--dry-run]
  bug-report [--type …] [--title …] …
  sandbox [status]
  debug echo TEXT… | classify TEXT…
  kill [ARGS…]
```

`agent skills`, `agent plugins`, `knowledge memory` and `knowledge proposals`
forward all following arguments unchanged, including ones with a leading
hyphen. They correspond to the chat commands `/skills`, `/plugins`,
`/memory` and `/context-proposal`.

The `model` commands and the `/models manage` view in the chat are described in
[Manage models](setup/model-management.md).

`dod install --print-systemd [UNIT]` (formerly `harw install
--print-systemd`) prints the systemd system units that are embedded from
`deploy/systemd/` (the single canonical source, see
[DoD setup](setup/dod.md#systemd-units-and-the-deploy-tree)), rendered with the
default paths of `harw-dod/scripts/install.sh`. Without `UNIT` it prints every
unit, each after a `# ---- deploy/systemd/<name> ----` header. It writes,
enables and starts nothing.

## Hosted Fleet Worker control identity

For a new Linux Worker paired with a static Client Onion, use a build with
`onion-fleet`. As the gateway operator, choose two new, separate directories
outside the Chat, outbound client and journal trees. Keep their parents
under operator control. Use absolute paths without symlinks.

```sh
mkdir -m 700 "$HOME/fleet-state" "$HOME/fleet-cache" &&
harw cloud fleet control-identity --service-state "$HOME/fleet-state" \
  --service-cache "$HOME/fleet-cache" --provision
```

Only `--provision` creates a key. Both directories must be empty. Repeat the
command without that flag to show the existing public locator. The virtual
port defaults to 443. Supply the same `--port N` each time if it differs.
Use `--json` for `service_nickname` and `onion`.

Before `harw cloud fleet provision`, set top-level `service_state`,
`service_cache` and `service_nickname = "harw-fleet-control"` in the private
Worker configuration. Set `onion` under `[local]` to the verified locator
and pin that control address separately on the Hub. Keep the existing
Client address. This offline command leaves enrollment, journals and running
services unchanged. An enrolled Worker needs a separately coordinated
migration before changing its control address.

A Fleet Hub on the phone can change its Onion address without pairing its
Workers again. Each Worker, the previous Hub and every other Hub peer then
needs the Hub's address key, entered once by hand. Older binaries refuse
unknown configuration fields, so install a build with these keys on every
Worker and on the previous Hub before you add either one.

```toml
# top level, before the first [table] header
address_state = "/absolute/path/fleet-address-state"

# under the [[service_peers]] entry of that Hub (role = "hub_candidate")
[service_peers.address_key]
version = 1
public_key_hex = "<public_key_hex of hub_address_key>"
```

`address_state` is an existing private directory (mode 0700), given as an
absolute path without symlinks and owned by the service user. It must not
contain, or lie inside, the service, outbound, journal or configuration file
directories. Set it exactly when a Hub peer has an `address_key`. The address
key is allowed only on a Hub service peer, never under `[local]`, its
`version` is not zero, and it differs from every pinned surrender or address
key. Keep that peer's `onion` as paired, also after a switch. Keep the state
directory; missing or inconsistent state is refused.

Both keys are optional and absent by default. A configuration without them
keeps its earlier meaning, and the paired `onion` stays the only target.
`public_key_hex` is an ML-DSA-87 public key in hexadecimal. Only whoever can
edit the Fleet configuration file sets these keys: it must be a regular file
of at most 256 KiB with a single hard link, owned by the service user with no
access for group or others, in a directory that is private in the same way.

1. Set up the key: on the phone, with the Hub service stopped, choose "Set up
   address key", then "Copy public enrollment details". From
   `hub_address_key` take only `version` and `public_key_hex`; any other field
   of it is refused as unknown.
2. Enter it on all peers, after updating their binary, and restart their Fleet
   service.
3. Prepare: with the Hub running, choose "Prepare new address". The old
   address stays in use. "Discard" abandons the change; an expired offer must
   be discarded before preparing again.
4. Switch: "Switch" becomes available once every required peer, the previous
   Hub included, has reached the new address. A peer without the new build or
   the key blocks it.
5. Drain: the old address closes after at most about 10 minutes, sooner once
   all required peers report the change, and is never used again.

A desktop Owner profile of the Hub, as passed with `--hub-profile`, keeps the
old address and stops working after the drain; a desktop Hub cannot change its
own address.

## Onion publication and recovery

For a fixed address, follow the [encrypted Client and Internal backup
procedure](guides/fixed-onion-backups.md). For a managed address, use
[`harw admin onion-rollover`](guides/supervised-onion-rollover.md) on the
publisher and review the [Client recipient inventory](guides/managed-client-recipients.md)
or [Internal recipient journal](setup/onion-internal-recipient.md) separately.

## Sealed ChildInfo receipts on Internal Onion

Use [sealed ChildInfo custody](guides/sealed-child-info-custody.md) for the
separate sender and recipient files, recovery floor and locally reviewed
enrollment history. Review [provider and MCP destinations](planning/pr180-persistent-uia/provider-mcp-egress.json)
before enabling model or connector traffic for the corresponding role.

To recover an uncertain direct delivery, keep the sender's original outbox
and use the [ChildInfo recipient settings and recovery procedure](planning/onion-dual-plane/09-rotation-integration.md#recover-one-direct-childinfo-receipt).
The optional `receipt_only` setting limits one enrolled recipient to looking
up one sealed frame. The first lookup can update protected receipt storage.
Review the backup and reader requirements before upgrading any recipient.

## TUI interface settings (`/settings`)

In an interactive chat, `/settings` opens the keyboard settings panel. Use arrow
keys or Tab to navigate, Enter to select/edit, and Escape to cancel.
`/settings show` prints the safe interface preference summary. These slash commands are
separate from the CLI `harw settings` alias for `harw config`.

```text
/settings set tui.language ja
/settings set tui.theme light
/settings reset tui.language
```

| Interface key | Accepted values |
| --- | --- |
| `tui.language` | `en`, `de`, `es`, `fr`, `pt`, `ja`, `zh-CN`, `ko`, `vi`, `hi` |
| `tui.theme` | `auto`, `dark`, `light` |
| `tui.reasoning` | `message`, `collapsed`, `hidden` |
| `tui.child_stream` | `orchestrators`, `all`, `none` |
| `tui.status_expiry` | `consolidate`, `hide` |
| `dod.watch.mode` | `off`, `notify`, `triage` |

With no configured language the interface defaults to English (`en`); the English
activation label is exactly **Activated** (German: **Aktiviert**). The language
picker shows native language names. Language codes are case-sensitive; unsupported
codes are rejected.

These six preferences are operator-only and persist in the active profile's
`config.toml`: the five interface keys under `[tui]` and the DoD watch mode under
`[dod.watch] mode`. `/settings` also shows read-only DoD rows (same-terminal
approval with its weaker binding, triage model, effort and `max_tokens`); the
triage model is changed with `/dod model set <provider>/<model>`, see the DoD
section. They do not write the home-global config,
another profile or project settings. Successful changes update the current TUI
immediately and survive restart in that profile. Reset removes the profile key
and applies its inherited value or built-in default; it does not always mean
English. Invalid values and failures before the file commit leave disk and live
preferences unchanged. A directory-sync failure after the atomic rename reports
durability uncertainty while reconciling live preferences with the committed file.
Cooperating writers serialize updates; external editors that ignore the lock
remain outside that guarantee.

The Models and Behavior/Approvals controls delegate to the existing validated
model, effort, mode and permission commands. Their displayed session/profile scope
and apply timing remain authoritative: for example, UIA effort and UIA worker
model changes are configuration for the next session. Fixed-agent restrictions,
busy-turn staging and approval rules still apply. Provider controls show safe
summaries and existing configuration actions rather than credentials.

Localization is incremental. Settings, dialogs, pickers, help/setup, main chrome,
structured control feedback, history/tool/activity wrappers and agent/Mission
Control views have catalogs for all ten languages. Remaining app/async notices,
background-agent presentation and other pending view zones can still show German
or English. Backend/freeform operation errors and supplied warning/save details
retain their original language. User/model messages, historical transcript text,
code, paths, command tokens, provider/model IDs and tool payloads are preserved.
A language change redraws implemented live interface labels and affects future
notices; it does not translate completed historical content.

## Project memory read from another project

A project with its own memory can release it for other projects to read. In a
normal project, `/project memory` chooses which released projects its chat may
read. An open terminal chat that has read one gets no further answer once that
release ends. Open the chat again to continue. The model then no longer sees
what the chat said from its first read of that project until you reopened it.

## Personal UIA (`harw uia`)

### Choose the operation

- [Set up a device](guides/personal-device-access.md), [chat from a named
  host](setup/personal-uia-chat.md) or [diagnose a connection](setup/personal-uia-diagnosis.md).
- [Pause, resume, back up, restore, retire or
  transfer](setup/personal-uia-lifecycle.md) a
  specific personal assistant with `harw uia lifecycle`.
- [Limit the daily background work](#share-one-daily-budget) of all your
  personal assistants with `harw uia budget`.
- Review [personal memory spaces](guides/personal-memory-spaces.md),
  [corrections and learning](design/personal-uia-learning.md) and
  [opt-in contact](design/personal-uia-outreach.md) independently.
- Follow a [specific WorkDriver job](design/personal-uia-workdriver-observation.md)
  or grant [bounded peer work](planning/pr180-persistent-uia/19a-peer-runtime.md).
- View [assigned DoD incidents](design/dod-assigned-overview.md) using
  the operator visit appropriate for each gateway.

### Discover personal instances from an enrolled client

On Linux with `onion`, run `harw uia discover --host ALIAS` using an existing
Client Onion alias from `harw attach --host`. Use the same alias store, Harw
home and active profile as for attach. The profile needs its enrolled AuthHub
device identity and the pinned gateway key. A managed alias also needs its
existing rollover enrollment and checkpoint. There is no direct or local fallback.
To open one assistant on the server itself, see [below](#open-the-conversation-directly-on-the-server).

`harw --json uia discover --host ALIAS` returns `assistants` with `instance_id`,
`display_name` and `availability` for each visible instance. Use the ID to
distinguish identical names. Discovery opens no conversation and grants no
additional access. An empty array means no instance is visible to this device.
Check its membership and active Discover grants on the gateway. If the
command fails, check the selected profile, alias, pin and gateway support for
`assistant.discovery.v1`. A failed page discards the entire list.

### Use a personal instance from an enrolled client

Run these after `harw uia chat --host ALIAS --instance UIA`. The gateway checks
the permission of the device for each one. The [chat guide](setup/personal-uia-chat.md)
covers messages, notes and the remaining views.

| Command | Effect |
| --- | --- |
| `tasks [--state running\|waiting\|finished] [--after CURSOR]` | List what the assistant works on, what waits and what has finished. |
| `tasks --work HANDLE` | Show one entry of that list. |
| `activity --follow` | Read the running work every 30 seconds for at most one hour and print only changes. |
| `contact` | Show when the assistant may write first. Change one setting with `--contact-mode off\|follow-ups\|personal`, `--research on\|off` or `--interval-hours N`, together with `--review` from `data.review`. Less contact applies at once. More contact returns a preview. Repeat the same change with the new `data.review` to apply it. |
| `results list\|show\|compare\|decide` | Read verified results, compare the answers to one task and store a decision after a preview. `--work` names work on this server, `--peer` work of an assistant on another server. The list always names the other server. Its text is unverified evidence. A decision starts nothing and changes nothing on the other server. Only a device that may decide sees and compares results from other servers. An older server shows only its own results and says so. |
| `automation inspect\|remind\|research\|edit\|resume\|run-now` | Manage reminders and page checks with a timing rule. `run-now` adds one run and leaves the regular date. |
| `sessions list\|show\|history\|follow\|notices\|tell\|stop` | See other chats through this assistant. `tell` and `stop` need a preview first. An unknown outcome is never sent again. `notices` only shows that an approval is open. |
| `offline-copy show\|on\|off` | Keep an [encrypted copy](setup/personal-uia-chat.md#offline-kopie-des-gesprächs) of the newest messages on this device. Off by default. Without a connection it is shown read-only and never as the current state. |
| `proposals list\|show\|confirm\|dismiss\|withdraw\|status` | Decide on [suggestions](setup/personal-uia-chat.md#vorschläge-unter-einer-nachricht) from the main conversation. A decision needs a preview first and is sent once. `status` reads the outcome of a decision without an answer. |
| `work list\|show\|start\|stop\|pause\|resume\|tell\|receipt` | [Control the work](#control-the-work-of-an-assistant) of this assistant. A change needs a preview first and is sent once. `receipt` reads what became of it. |

No command sets which tools the conversation may use. You switch each class on in
the app, the web page or the full-screen view, see the
[chat guide](setup/personal-uia-chat.md#werkzeuge-im-gespräch).

`tasks` and `activity --follow` only read. They need an Owner device with the
`Discover`, `ReadConversation`, `SendMessage` and `ObserveActivity` permissions.

`automation` needs a release on the gateway. The three rights are separate and
off by default. Each requires the base release. Repeat each command with the
`--confirm` value of its preview.

```sh
harw uia notebook --device D --instance UIA scheduling --access on
harw uia notebook --device D --instance UIA scheduling --enrollment automation-reminders --access on
harw uia notebook --device D --instance UIA scheduling --enrollment automation-research --access on
harw uia notebook --device D --instance UIA scheduling --enrollment automation-thinking --access on
```

`automation-thinking` lets this device confirm later reflections and regular
overviews that the conversation proposes. Each run calls the model of the
assistant. A topic research needs `automation-research` as well.

Switching one right off revokes only the schedules that depended on it. A topic
research ends with either of its two rights. The preview lists the schedules
under `revokes_now`. One-time reminders stay under the base release.

A device can also be allowed to turn a proposal of the conversation into a new
plan. This needs its own right in the planning release of the project:

```sh
harw uia notebook --device D --instance UIA planning --workspace PATH --plan --access edit --new-plans
```

A confirmed proposal then creates a plan that is only proposed. It has no tasks,
nothing starts it, and the active plan stays active. A new plan changes the list
of plans that the planning release covers, so run the `planning` command again
afterwards to view or edit the project from the device.

The same switch includes goals. The device can create one draft goal of its own
with success criteria, priority, due date and dependencies, edit it, and make it
the current goal in a second confirmed step that shows which goal it replaces.
None of this starts work, and an active goal stays read-only for the device. Add
`--goal` to let the draft replace the current goal. Without it, the step works
only while the project has no current goal. A release that was given with
`--new-plans` before goals belonged to it covers only plans and must be confirmed
again. The preview shows this as `confirm_again_for_goals`. After a draft became
the current goal, a release with `--goal` must be confirmed again.

From the device, the same steps work in the terminal view (Ctrl+P, then "Own goal
draft") and on the command line:

| Command after `harw --json uia chat --host ALIAS --instance UIA` | Use |
| --- | --- |
| `planning inspect-draft` | Shows the draft, the released current goal and `data.result.state`. |
| `planning create-goal --expected N --review TOKEN` | `N` is `data.result.create_expected`, `TOKEN` is `data.create_review`. Reads the form from stdin. |
| `planning edit-goal-details --id ID --revision N --review TOKEN` | Values of the row in `data.targets`. Reads the form from stdin. |
| `planning activate-goal --id ID --revision N --review TOKEN` | Values of the draft in `data.targets`. With a current goal add `--replaces ID --replaced-revision N` from `data.result.current`. |

The form has one part per line. `priority` and `due` are always required, because
a missing value would remove the stored one. `none` removes a value or empties a
list. Without a `text`, `criterion` or `goal` line that part stays as it is:

```text
text: Plant a garden
priority: high
due: 2030-01-01T00:00:00Z
criterion: Two beds
criterion: One tree
goal: none
```

Each command first returns a preview. Repeat it with the same stdin and `--review`
from `data.apply_review`, `--confirm` from `data.result.review` and `--until` from
`data.result.review_until`. In the terminal the form must be finished within the 90
seconds of its view. The state `not_offered` in `data.state` means that the server
needs a newer harw version, not that there is no draft. If the outcome of a
confirmed step is unknown, do not repeat it. Read the state again with
`planning inspect-draft`. A goal, a due date or a dependency starts, blocks and
finishes nothing.

`remind`, `research` and `edit` take `--time-zone ZONE` and one `--timing` value:

| Timing | Use |
| --- | --- |
| `once DUE EXPIRES` | Reminders only. |
| `every:SECONDS FIRST xRUNS EXPIRES` | Page checks only, at least 300 seconds apart, 2 to 64 runs. |
| `daily HH:MM END EXPIRES` | Every day at this local time. `END` is `xRUNS` with 2 to 366 runs (at most 64 for a page check) or a last date `YYYY-MM-DD`. |
| `mon,fri HH:MM END EXPIRES` | On these weekdays, listed from `mon` to `sun`. |
| `monthly:15 HH:MM END EXPIRES` | On this day of the month. |

`DUE`, `FIRST` and `EXPIRES` are RFC 3339 times with an offset.

1. Run `automation inspect` with `--json`. Use `data.create_review` for a new
   schedule and the `review` of the matching row in `data.targets` for `edit`
   or `resume`.
2. Run the change with that value as `--review`. This is a preview and saves
   nothing.
3. Repeat the same change with `--review` from `data.apply_review`, `--confirm`
   from `data.result.review` and `--until` from `data.result.review_until`. A
   calendar rule also needs `--starts-at` from `data.change`. The text output
   of the preview prints these arguments.

### Control the work of an assistant

Each change needs [its own permission](#manage-personal-instances-on-the-gateway)
for this device.

| Command after `harw --json uia chat --host ALIAS --instance UIA` | Use |
| --- | --- |
| `work list` | Shows what this device may do and the running and waiting work it may stop or steer. |
| `work show --work HANDLE` | Shows one job and what this device may do with it now. |
| `work start --item MESSAGE` | Shows your own message and the offered workspaces. `MESSAGE` is its ID from `history`. |
| `work start --item MESSAGE --digest DIGEST --objective TEXT --review TOKEN --workspace NAME` | Previews a new job. `DIGEST` is `data.source_digest`, `TOKEN` is `data.review` and `NAME` is one of `data.result.workspaces` from the step before. With a single workspace `--workspace` can be left out. |
| `work stop\|pause\|resume --work HANDLE --expected REVISION --lease N --review TOKEN` | Previews the change. `REVISION` and `N` are `revision` and `lease_epoch` in `data.result.target` of `work show`, `TOKEN` is its `data.review`. |
| `work tell --work HANDLE --expected REVISION --lease N --review TOKEN --text TEXT` | Previews an instruction for the next step of the job. |
| `work receipt --request ID` | Reads what became of a sent change. It sends nothing again. |

To confirm, repeat the unchanged command with `--confirm` from `data.result.review`,
`--until` from `data.result.review_until` and `--request` from `data.request_id`
of the preview. Without `--json` the preview prints the full command. If the
answer is missing, do not send the change again. Read it with `work receipt`.

`--objective` and `--text` take at most 4096 bytes each. A pause takes effect at
the next safe point, and the time budget of the job keeps running. A stop is
final. What the job already did stays.

### Run a stored schedule now

Run this on the gateway. `N` is the revision from `scheduled`.

```sh
harw uia notebook --device D --instance UIA run-now --id ID --revision N
```

The schedule runs once more under its existing approval. Its regular dates do not
move. The extra run counts towards the approved number of runs, so at least one
regular run must remain afterwards and the series ends one regular run earlier. A
one-time reminder has no extra run, a paused schedule stays paused, and nothing
starts while another run is open. Pausing the schedule withdraws a run that is still
open. Repeating the command with the same revision starts nothing twice.
`--request ID` sets your own name for the run.

A device with the `automation-reminders` or `automation-research` right can ask for
the same with `automation run-now --id ID --revision N`. It is previewed and
confirmed like `automation resume`.

### Links of notes from a device

With `share --access edit` a device can add and remove links of a note or a research
topic. It can only link what it may already see. Saving a note as a memory also needs
the memory release of this device with `--save` for that space. Turning a note into a
task also needs `planning --plan --access edit`. A new task is a draft and starts
nothing.

The commands follow `harw uia chat --host ALIAS --instance UIA notebook`. Each one
returns a preview first:

| Command | Use |
| --- | --- |
| `link`, `unlink` | Add or remove one link of the note in `--id`, or of a research topic with `--topic`. `link-topics` shows the open topics. |
| `remember` | Save the text of a note as a fact and link both. |
| `task` | Make a draft task from a note and link both. |

If a confirmed `remember` or `task` gets no answer, repeat exactly the same line. It
adds only what is still missing.

### Research a topic from several sources

Run this on the gateway. The note holds the question and `TOPIC` is an active research topic. The first run without `--confirm` only shows a preview.

```sh
harw uia notebook --device D --instance UIA survey --id ID --note NOTE --revision N --topic TOPIC --due-at DUE --expires-at EXPIRES
harw uia notebook --device D --instance UIA website --id ID --host example.org --allow
harw uia notebook --device D --instance UIA website --id ID --host example.org --refuse
```

Add `--every`, `--at` and `--until` or `--count` to repeat it, and `--only-changes` to hear only about changes. A website outside your own list is not read until you decide with `website`. An app or terminal from an earlier version cannot show the schedule page while a topic research is on it, so update your devices first.

Add `--memory SPACE/FACT` up to eight times to let the assistant use saved
memories when it writes the findings. Each one needs its own `work` release
first, see `spaces grant --right work`. The preview names each memory, its
revision and its end, never its text. Planned searches, the search service and
websites never get it. If a release ends or a memory changes, the run ends
without a result and a repeated research pauses. Such a research suggests no
hypothesis changes and stays out of briefings.

### Let the assistant decide after a watched event

By default a watch only tells you that something changed. You can allow one short decision per event: wait, tell you, ask you, or suggest a plan or a task. It uses no tools and starts nothing. A suggestion waits for your confirmation like any other. The switch has no end and holds until you turn it off.

```sh
harw uia notebook --device D --instance UIA decisions on --per-day 3 --quiet-from 22:00 --quiet-until 08:00
harw uia notebook --device D --instance UIA decisions status
harw uia notebook --device D --instance UIA decisions off
```

`on` first shows a preview and applies it with `--confirm`. `status` lists the last decisions with their reason. No event is decided twice, also after a crash.

A device with the release for watches can also read and change this switch. A switch set by a device waits as soon as you withdraw that release. A switch set here does not depend on it.

On another server you can watch the server itself (not reachable, reachable again) and a chat or a job of the assistant there. A project or goal on another server is not offered. A refused watch names its reason. While the other server is being asked, the same request is repeated.

### Look back once a day

Once a day the assistant can look back over your conversation and report what it noticed. This is off by default. Run it on the gateway for an owner device. A device with the contact release `manage` can also switch it in its contact rules.

```sh
harw uia outreach --device DEVICE --instance UIA reflection
harw uia outreach --device DEVICE --instance UIA reflection on --at 04:00 --time-zone Europe/Berlin
harw uia outreach --device DEVICE --instance UIA reflection off
```

`on` first shows a preview with the provider, the model and the sources. Repeat it with `--confirm` and the value from `confirmation`. It has no end and holds until `off`. `off` applies at once and removes what the look back stored for itself.

- `--at` is the earliest local time, `04:00` by default. `--time-zone` defaults to the zone of this system. `--with-topics` also reads the topics that are allowed for the personal contact mode.
- It runs at most once a day, only while the gateway runs and only if there is something new. It makes one model request without tools. A day that was started stays used, also after an unclear answer.
- It reads messages sent after you turned it on. It also reads verified results if the device may observe activity. An excluded message or conversation is never read.
- It also reads ordinary named conversations, but never those of an isolated project. A look back that you turned on before this version reads only the main conversation until you confirm `on` once more.
- The [assistant policy](#limit-one-assistant) must allow memory capture and background observation.
- The result is one report in the notices inbox (`harw uia chat ... notices`) with at most five proposals. The report changes nothing by itself. Proposed notes wait in `learning note list`. If you turned on the automatic mode of a note field, notes from your own messages are taken over at once and marked as automatic. Whether the assistant writes to you first about a topic is still decided by your contact rules.

Without `on` or `off` the command shows the state, the last run and in `waiting_for` why it waits. The value is `conversation_excluded`, `assistant_policy`, `device_changed`, `route_changed`, `time` or `no_new_messages`. It shows no text from the conversation. A [backup](setup/personal-uia-lifecycle.md) does not include the look back.

### Give one background task selected memories

A background cycle (`harw uia cycle-personal`) sees none of your memories by default. You can release single records for it. The record needs a read release first, and its space must be [selected for reading](guides/personal-memory-spaces.md). Run both commands on the gateway. Each one shows a preview. Repeat it with `--confirm` and the value from `confirmation`.

```sh
harw uia memory --device D --instance UIA spaces grant --right read --space garden --fact water --mutation-id ID1
harw uia memory --device D --instance UIA spaces grant --right work --space garden --fact water --allow-canonical-readership --allow-background --mutation-id ID2
```

`work` covers one revision of the record, this device and the current model of the assistant. On an Owner device whose [device grant](guides/personal-device-access.md) lasts until you revoke it, a release without `--expires-at` does too. It ends with that device grant. The rights to read, to use a record in the conversation and to contact you do not include `work`. The phone neither offers nor lists this right.

Then name the records in the cycle document for `submit` or `prepare-for-device`:

```json
"memories": [{"space": "garden", "fact": "water"}]
```

- A cycle takes at most 8 records with 12 KiB of text together. Records that do not fit are refused, never shortened.
- The preview lists the names, revisions and ends of the records, the conversation that can read them and the model. It never shows their text.
- Such a cycle always uses the assistant's own model, even if you chose another one for background work.
- Derived and mounted records are refused, and so are records that contain a secret or read like an instruction. A project with its own memory cannot run such a cycle.

If you change, withdraw or release a record again, the work stops, also while it is still queued. `recover` shows `"launch": "source_withdrawn"` for a job that stopped before it began. To continue, release the current revision and use a new cycle document with another `trigger_id`. A start from the device also needs a new completed message. Repeating the old confirmation after such a change is refused. Use `recover` to see the status.

To withdraw the release:

```sh
harw uia memory --device D --instance UIA spaces revoke --right work --space garden --fact water --mutation-id ID3
```

### Keep conversations on this device

`harw uia local` opens conversations with your assistant that never leave this device. In the assistant view of a chat, Alt+L opens the same view.

```sh
harw uia local
harw uia local --mode private
harw uia local --mode temporary
```

- `local` stores the conversation here. A question may go to an API model that you choose for it.
- `private` stores it here too and uses only a model inside this program. It needs a build with the local model engine.
- `temporary` stores nothing and ends when you close it.

Every question is shown with its model, its memories and its destination before a separate key sends it. If the outcome is unknown, it is never sent again by itself. A device that does not host the assistant must have opened it once online with this version. On the machine that hosts it, allow the conversation once with `harw uia local-access enable`, or name your owner device with `--device`. An earlier version of Harw cannot read the chat state of a device after that.

A device that does not host the assistant asks its own key service before it opens a local conversation, and for that it reads the configuration of the active profile. This happens in every mode. If that configuration cannot be loaded, `private` is blocked too: `harw uia local` stops and changes nothing. It reports that the local assistants of this device cannot be read, or names a `config.toml` that it cannot read or parse. No provider is looked up for this.

### Open the conversation directly on the server

On the machine that runs the gateway, the owner can open the same conversation as on the phone. This is off by default. Allow it once as the OS user who owns the Harw home:

```sh
harw uia local-access enable --device DEVICE --instance UIA
harw uia local-access status
harw uia local-access disable
```

`enable` first prints a preview and the exact command with `--confirm`. The permission has no end and holds until `disable`. It is bound to this OS user, the profile, the assistant, the gateway key and the Owner device. If one of them changes, access is refused with a reason. `status` shows `on`, `off`, `invalid` or `unreadable`. `disable` also works when the device or the assistant is gone. Root gets no exception.

```sh
harw uia chat --local
harw uia chat --local history
printf '%s' 'What is planned for today?' | harw uia chat --local send --review TOKEN
harw uia chat --local receipt
harw uia chat --local acknowledge --review TOKEN
```

Without `--host` and `--local`, the command uses the conversation on this server only while it is allowed. `send` takes `TOKEN` from `data.review` of `history`, `acknowledge` takes it from `receipt`. Local access can read, send, check a receipt and show the status. Use `--host` for everything else. Messages written here carry `"origin": "local_device"`. A missing origin means that it is unknown.

Only one process writes. A running gateway serves the conversation over a private socket. Restart a gateway of an earlier version first. Without a gateway, the command hosts the conversation itself and ends as soon as a gateway starts. An unconfirmed message is never sent again by itself and blocks further messages until `receipt` confirms it or you run `acknowledge`.

### List installed definitions on the gateway

Run `harw --json uia list` on the server under the gateway account with its
normal Harw home (`~/.harw` by default) and active profile. Match any `--home`
and `HARW_PROFILE` overrides. The command reads installed `user-interface`
definitions from the home and profile layers. Use
`.definitions[].definition_id` to identify a definition with a safe display
name. `selected_for_profile` marks the local default. It grants no phone
access.

### Check setup for a phone on the gateway

On Linux with `onion`, run `harw uia list --device A` in the same gateway
profile. Use the exact enrolled device ID for `A`. This read-only check needs
an active membership and the local AuthHub public key for the configured
Client Onion listener. It opens no conversation and changes no grant.

`harw --json uia list --device A` lists definitions eligible for
`provision-personal` and every stored instance for that membership's owner.
Match `definition_id` and use the exact `instance_id` if several instances share
a definition. The name belongs to the installed definition. The phone may
show an edited Persona name. Check `definition_current` before changing grants.
If false, verify the installed definition against the approved snapshot.

If a configured instance has no catalog entry, `missing_catalog_instances`
lists its ID separately. The slot stays reserved. Its grant and model are
unknown. For definitions without a confirmed match, `provisioned` is then
`null`. Check the catalog before provisioning another instance. Corrupt
entries and owner mismatches still stop the entire check.

`device_grant` reports `selection`, `history` or `messages` for the stored access.
For `missing`, `expired`, `revoked` or `stale`, review the membership and decide
whether to grant access again. `owner_required` means that a grant until revocation is
stored but not in force, because the device is neither an active Owner device
nor has a permanent approval for its present role. Restore that role, or
review a new grant. Sending also needs `model_configured` and
gateway steering permission. `runtime_verified` is always false. After mounting
the configuration, verify the picker on the enrolled phone. No file is needed.

To let one device see the state of the setup steps, use `--share-steps`, see the
[chat guide](setup/personal-uia-chat.md#einrichtungsschritte-teilen).

### Manage personal instances on the gateway

The following operations require a Linux build with `onion` and the account
that owns the gateway state. First verify the [device membership](setup/cloud-device-membership.md).
Use its device ID for `A` and the provisioned instance ID for `I`.
Preview each change without `--confirm`, review the exact target and repeat
the same arguments with `--confirm TOKEN` from that preview. For a timed grant, keep
the same absolute expiry when confirming.

| Command after `harw uia` | Effect |
|---|---|
| `provision-personal --device A --definition ID` | Create a fresh instance and canonical conversation for that membership. Keep the returned `instance_id` for subsequent commands. Skip this step for an existing instance. |
| `configure-personal-model --device A --instance I --provider-id P --model-id M` | Record the approved route. Start or restart the gateway to mount the instance and route. |
| `configure-personal-model --device A --instance I --from-profile` | Review a one-time copy of the gateway profile's UIA model. Confirm with the same flag, then start or restart the gateway. |
| `configure-personal-model --device A --instance I --follow-profile [--allow-profile-provider P]` | Let this instance follow the saved UIA role within the approved provider destinations. Review and confirm on the gateway with the same arguments. |
| `grant-personal --device A --instance I [--until-revoked]` | Grant the selected permissions to the registered Owner device `A` on this exact instance until you revoke them. This is the default without `--expires-at`. Every permission flag is allowed. The grant replaces the previous one. |
| `grant-personal --device A [--instance I] --expires-at TIME` | Grant access to a device that is not an Owner device until an absolute RFC 3339 timestamp. Choose any end up to 366 days ahead. With `--for 12h` or `--for 30d` instead, the preview works out the end and prints the exact command to confirm. Without any end the default duration of the device's role applies, 30 days at first. This needs `--instance`. An access without an end must be stated with `--until-revoked`. It also needs `--instance` and rests as soon as the role of the device changes. For an Owner device `--expires-at` and `--for` are refused. Without further flags it covers discovery only. Include every intended permission on each grant. Add `--read-conversation` for history, both `--read-conversation --send-messages` for writing, and `--observe-activity` for job status as needed. Sending also requires gateway steering permission. |
| `revoke-personal --device A --instance I` | Revoke this device's grant on the selected instance. |
| `capabilities --device A --instance I --purpose converse` | Read the configured conversation surface and the tools that a turn from this device would get now, the same list as on the device. `configured_conversation` reports stored model metadata only. |
| `export-personal-reference --device A --instance I` | Optionally obtain an exact selector for diagnostics or an SDK client with a current grant. The selector conveys no authority. |

This example gives an Owner device the usual permissions until you revoke it.
Omit the flags you do not need. The rights over work and other sessions follow
below.

```sh
harw uia grant-personal --device A --instance I \
  --read-conversation --send-messages --observe-activity --delegate-tasks \
  --read-persona-revision --configure --manage-lifecycle \
  --allow-manage-devices
```

`--configure`, `--manage-lifecycle`, `--delegate-tasks` and
`--allow-manage-devices` still require an Owner device with `approve`. The CLI
checks this at preview and commit. Check
`"until_revoked": true` and `"expires_at": null` in the JSON preview and
confirmed output. Verify the same fields under `grant` with
`harw --json uia list --device A --instance I`.

`--allow-manage-devices` lets the device list all devices with access to this
instance and withdraw the access of another one. It can never grant access or
withdraw its own. It needs `--instance`, `--read-conversation` and
`--send-messages`, lasts until you revoke it and cannot be combined with
`--expires-at`.

`--allow-session-access observe,history,follow,approval-notices` lets the device
ask this assistant about your other sessions. Name the rights you want, and
choose the sessions with `--allow-session ID` (up to 32 times) or
`--allow-all-sessions`. This needs an Owner device with `approve`, `--instance`,
`--read-conversation`, `--send-messages` and `--observe-activity`. It lasts until
you revoke it, and the next grant replaces it. An approval notice never permits
an answer. Steering and cancelling other sessions need their own permission, see
[Let a device see your chats through an assistant](#let-a-device-see-your-chats-through-an-assistant).

Four flags of `grant-personal` let the device act on work of this assistant. All
are off by default:

| Flag | The device may |
| --- | --- |
| `--allow-cancel-tasks` | stop running work |
| `--allow-steer-tasks` | pause and resume work and give it an instruction |
| `--allow-start-tasks DIRECTORY` | start work from one of its own messages in exactly this project directory; repeat the flag for up to four |
| `--allow-approval-answers` | answer open questions and approvals of this work |

Each needs an Owner device with `approve`, `--instance`, `--read-conversation`,
`--send-messages` and `--observe-activity`. They last until you revoke the grant
and cannot be combined with `--expires-at` or `--for`. The device sees only the
name of a directory, so the names must differ. The next grant replaces all of
this, so repeat every flag you want to keep.

With the first three flags the device uses the
[`work` commands](#control-the-work-of-an-assistant). With
`--allow-approval-answers` it uses these after
`harw --json uia chat --host ALIAS --instance I`:

- `approvals list` shows the open questions and approvals.
- `approvals approve --id ID --review TOKEN` approves exactly this one step. `ID`
  is `approval_id` of the entry in `data.result.rows`, `TOKEN` is `data.review`.
  `--note TEXT` adds at most 4096 bytes, which may go to the approved model.
- `approvals deny --id ID --review TOKEN` refuses and ends the job for good.
- `approvals state --id ID` reads what became of an answer. It sends nothing again.

`approve` and `deny` send the answer at once, without a preview. If the reply is
missing, do not answer again. Read it with `approvals state`.

To end access, preview and confirm `revoke-personal` for the same device and
instance. A grant until revocation gives no access while the device is neither
an active Owner device nor has a permanent approval for its present role.
`uia list` then reports `owner_required` and no permissions.
The grant stays stored, so restoring the previous role makes an unrevoked
grant usable again. Revoke it before you hand over a device or change its role.
A new membership or key cannot inherit it.

Approving a different model menu on the gateway ends only the `--configure`
permission, but for every device. Without an approved model menu, that
permission only shows the current model. It survives pause and resume and, with
`--follow-profile`, a model change in the profile. It ends when you change the
fixed route or the profile binding, or approve a model menu. In each case,
review a new grant to restore it. A `--configure` grant issued without a menu
by an earlier build also needs one new grant. An existing timed
grant keeps its expiry. It becomes permanent only through a new confirmed
grant. Existing v1 gateways accept the stored upper-bound timestamp. Older
administration tools may display it as a date in year 9999.

`--from-profile` and `--follow-profile` use the saved UIA role selection from the gateway profile
(`uia_provider` and `uia_model`). Only when both fields are absent does it
use `default_provider` and `default_model`. An incomplete or unusable selection
stops the preview. Check the provider, model and history disclosure before
confirming. Repeat for each intended instance. Phone access stays unchanged.

Use `--from-profile` for a fixed copy. With `--follow-profile`, an authorized
change to the gateway's UIA role in the app or CLI can select another installed
model at an approved destination. The current provider is included automatically.
Repeat `--allow-profile-provider P` for each additional enabled provider, up to
eight distinct IDs in total. Check each provider's settings against the preview.
The preview shows IDs and fingerprints without printing endpoints or credentials.
Changing an endpoint, authentication reference or routing headers requires
fresh approval. Discovering, reading or messaging a UIA grants no model controls.

Saving the selection sends no history. Later messages can share earlier parts
of this conversation with **any approved destination**, including replies that
quote personal facts or results from a withdrawn grant. Persona, recall and
work budgets still need their own route-specific approvals. Following also
requires the original device membership to remain current.

To replace the approved set, preview and confirm `--follow-profile` with the
complete desired list of extra providers. To stop following, confirm
`--from-profile` or an explicit provider and model. Either change advances
the instance revision even when the selected model stays the same. Reopen
the instance before sending again and check the conversation before repeating
any message with an uncertain delivery status.

Android discovers authorized instances over the pinned Client Onion connection
without importing a file. See the [two-device walkthrough](planning/pr180-persistent-uia/v0-walkthrough.md#provision-and-grant-access)
for the commands, picker checks and [diagnostics](planning/pr180-persistent-uia/v0-walkthrough.md#diagnose-a-missing-server-choice).

On builds with [long-message support](planning/pr180-persistent-uia/android-walkthrough.md#long-message-checks-on-a-candidate-build),
**Read more** requests the next section of a stored reply on the same visit.
Each section contains up to 16 KiB of UTF-8. This display limit is independent of
the model's output budget. Reading never submits another prompt. An older gateway
may offer only an excerpt. After a lost connection, open a fresh history page
and check the latest messages before sending.


### Let a device create, update and retire assistants

```text
harw uia provisioning --device DEVICE --access allow [--confirm CODE]
harw uia provisioning --device DEVICE --access off [--confirm CODE]
```

The right is off by default, works only for an owner device and lasts until
revoked. A right given before updates existed must be given again. New and
updated assistants are available after the next gateway start. An update keeps
the conversation, your persona changes and learned values, but ends approvals
that are bound to the old definition.

### Share one daily budget

All personal instances of one owner on this gateway can share one budget for
background work. Without a configured pool nothing is limited. Run these
commands on the gateway with an active Owner device:

```text
harw uia budget --device DEVICE [--instance I] status
harw uia budget --device DEVICE [--instance I] set [LIMITS] [--confirm TOKEN]
```

`--instance` is needed only if you own several instances. It selects the
instance used to check ownership and does not narrow the budget.

`set` without `--confirm` shows a preview. Repeat the same arguments with the
value of `confirmation` to apply it. `set` replaces **all** limits and quotas.
An omitted limit no longer applies, and zero allows nothing. Without `--zone`
the previous time zone stays. The first time, the zone of the gateway system applies.

| Option of `set` | Effect |
|---|---|
| `--tokens N` | Tokens per day. |
| `--cost-usd USD` | Cost per day. Requires `--max-cost-per-mtok-usd`. |
| `--max-cost-per-mtok-usd USD` | Upper price per million tokens, used to reserve cost. |
| `--wall-secs N` | Total run time of all jobs per day in seconds. |
| `--concurrency N` | Jobs running at the same time. This is not a daily limit. |
| `--zone ZONE` | IANA time zone for the change of day. |
| `--reserve-tokens N`, `--reserve-cost-usd USD`, `--reserve-wall-secs N`, `--reserve-concurrency N` | Foreground share, which background work may not use. Each needs the matching limit, at least as high. |
| `--quota INSTANCE:tokens=N,cost-usd=X,wall-secs=N,concurrency=N` | Additional limits of one instance. Name at least one. Repeat the option for each further instance. |

This example allows two million tokens per day and three parallel jobs. One
place stays free of background work, and `studio` gets at most 500,000 tokens:

```sh
harw uia budget --device A --instance studio set --zone Europe/Berlin \
  --tokens 2000000 --concurrency 3 --reserve-concurrency 1 \
  --quota studio:tokens=500000,concurrency=1
```

**Daily window.** A day is a calendar day in the selected zone. Work counts on
the day on which it is settled. A quota applies in addition to the pool and
is checked first.

**Foreground share.** The shared budget never refuses chat and does not meter it.
Both commands report `chat_metered: false`. Today the share only holds
background work back.

**Accounting.** The largest possible use of a job is reserved before it starts.
It is settled once after the job ends. Unknown use counts the full reservation.
Measured cost is always unknown today, so the full cost reservation counts.
The `*_unmeasured` fields count such jobs.

The budget covers personal cycles, WorkDriver jobs and [scheduled research and
setup checks](setup/personal-uia-lifecycle.md#limit-background-work-with-a-shared-budget).
Team contributions are not covered yet. Work larger than a limit does not start.

`status` shows today's use, `held` reservations and `waiting` jobs.
`uncertain: true` marks a reservation whose process is gone. It stays charged
until the job record settles it. Damaged budget state blocks new background work.

### Limit one assistant

A policy limits what one personal instance does on its own, in the background.
Without a policy nothing changes. A pause or a background setting never stops
conversation. Only a daily limit that you set can refuse a reply, and only before
it starts.

```text
harw uia policy --device DEVICE [--instance I] show
harw uia policy --device DEVICE [--instance I] set [FIELDS] [--confirm TOKEN]
harw uia policy --device DEVICE [--instance I] pause [--confirm]
harw uia policy --device DEVICE [--instance I] resume [--confirm TOKEN]
harw uia policy --device DEVICE [--instance I] share --access read|restrict|manage|off [--confirm TOKEN]
```

`set` changes only the fields you name, after a preview. A list option replaces
its whole list. `none` removes a limit.

| Option of `set` | Effect |
|---|---|
| `--background off\|observe\|approved-work` | `off` starts nothing. `observe` allows checks and conversation openings. `approved-work` also allows approved jobs. |
| `--memory-capture on\|off` | Whether messages may store new preferences. |
| `--research suggest-only\|authorized` | Whether recurring research may run. A single check that you ask for is always possible. |
| `--topic`, `--source`, `--project`, `--session` | Allowed topics, host names, project paths and sessions. `--any-topic` and its siblings lift the limit, `--no-topic` and its siblings allow none. |
| `--model-calls`, `--tokens`, `--cost-usd`, `--wall-secs` | Daily limits of this instance, in addition to the shared budget. |

Topics limit research and conversation openings, not jobs, because a job has no
topic. Replies count towards the daily limits of this instance. A running
reply is never cut off. Use that a provider does not report is shown as unknown,
and replies go on unmetered if the policy cannot be read. Evidence of an active schedule stays until
the schedule ends. `--memory-days` forgets entries in the
assistant's own memory spaces that have not changed for that many days, and everything derived
from them. Shared, mounted, local and individually named memories stay. No limit is set unless
you set one. `pause` loses no work:
it continues after `resume`. `share` lets one device show, narrow or manage the
policy. It ends with the access of that device.

### Let a device see your chats through an assistant

```sh
harw uia grant-personal --device D --instance UIA --read-conversation --send-messages --observe-activity --allow-session-access observe,history --allow-session SESSION
```

`observe` shows name, state and times. `history` adds the messages without tools, files and reasoning. `follow` reads along, and `approval-notices` shows that an approval is open without letting the device answer it. `steer` sends an instruction into a chat, visible there and with the rights of that chat. `cancel` ends its running reply. Both work only for sessions named with `--allow-session`. Name up to 32 sessions with `--allow-session`, or use `--allow-all-sessions` for all present and future ones. The permission holds until you revoke it. A new grant replaces the previous one, so repeat every permission the device should keep. The first run only shows a preview.

### Compare the answers of several assistants

`harw uia team --device D compare show|assign|critique` gives one task to several
assistants and shows their answers side by side. Every recipient needs its own
grant. The budgets of all recipients together must fit the team limit. A
critique of the answers starts only after `grant` and `publish` and a separate
request.

### Grant one piece of work from a device

A device with `share --access manage` can create a grant for one use between two
assistants of a team. It names the assistant, the text, analysis or review, an
optional plan step, finished results of the same team and the limits, and shows
everything before you confirm. A new grant starts nothing. Releases from before
this version cannot create grants or accept proposals until you confirm
`share --access manage` again.

### Let one assistant ask another

```text
harw uia team --device DEVICE request allow --instance I --to J --team T \
  --purpose analysis --mode standing --max-requests 5 --max-tokens 20000 --id NAME
harw uia team --device DEVICE request withdraw --instance I --id NAME --expected REVISION
harw uia team --device DEVICE request list --instance I
```

This lets assistant I ask assistant J for one bounded piece of work by itself. It
is off by default.

- `--mode standing` allows up to `--max-requests` requests in any 24 hours
  without a further grant, also after a gateway start, until you withdraw it or
  it expires. The other assistant gets the question alone. The budget and the
  deadline of the team still apply.
- `--mode ask-first` takes the same options as `standing`, but each request only
  becomes a proposal. Nothing starts until you accept exactly this proposal on
  an owner device that manages the team. A proposal that you decline or leave for
  seven days ends. `--max-requests` counts proposals in any 24 hours.
  `request list` also shows the proposals.
- `--mode one-task` allows a single request. It uses up one unused `grant` with
  `work` terms for the same two assistants, team and purpose.
- A permission from before this version still needs such a grant for each
  request. To change that, withdraw it and allow it again.

### Share a plan between personal assistants

`harw uia team --device D plan show|propose|approve|link` works on one shared
team plan. A proposal is stored data and starts nothing.

- `approve` runs in the project directory. It needs an existing grant for the
  step at the current plan revision and submits the work once.
- `link` attaches a finished contribution to its step as evidence and raises
  the plan revision. It never completes a step. Afterwards the team goal and
  the grants must name the new revision.

## Devices (`harw device`)

These commands manage the devices that may use the gateway of the active
profile. Run them on the gateway with the account that owns its state.
`requests`, `approve`, `refuse`, `add` and `join` need a Linux build with `onion`.

| Command after `harw device` | Effect |
|---|---|
| `list` | List all devices with their role, status and the end of the role and of every assistant access. A device whose role has ended is shown as `beendet`. What cannot be read is shown as `unbekannt`, never as no access. |
| `set-tier DEVICE TIER` | Change the role to `observer`, `operator`, `maintainer` or `owner`. `owner` needs `--yes-owner`. A stored end of the role stays in force for every role except `owner`. |
| `revoke DEVICE` | End the device itself. New connections are refused at once. |
| `requests` | List the requests for device access with ID, key code, state and end. |
| `approve` | Answer the requests with questions in the terminal. The list also ends the access of a device to an assistant while the role of the device lasts, and sets the suggested duration per role. |
| `approve ID --for 30d` | Preview one approval for a script. `--until-revoked` replaces `--for`. |
| `refuse ID` | Refuse one request. The present access stays as it is. |
| `add [--file FILE]` | Add a new device with the code it shows. |
| `join [--name ALIAS] [--label NAME] [--file FILE]` | Run on the new computer: connect it to an existing server. |

With `--json`, `list` keeps `status` as `active` or `revoked`. The separate
fields `ended`, `role_end` and `assistant_access` describe the ends.
`assistant_access` is `null` while it is unknown.

### Approve a request in a script

The first call changes nothing. It shows the device, its key code, the access
now and afterwards, and a digest. Compare the key code with the device. The
second call decides, and only while everything the preview showed is unchanged.

```sh
harw device requests
harw device approve ID --for 30d
harw device approve ID --for 30d --confirm DIGEST
```

A duration is a number with `h` or `d`, from `1h` to `366d`. Rights that only
an Owner device with `approve` may have are left out and named. An Owner device
keeps its access until revoked, so it needs `--until-revoked`. No option of
`approve` gives the Owner role. Without `--confirm` and in every question, the
harmless choice is the default.

After a decision the command waits up to 90 seconds until the gateway has put
it into effect. If the outcome is uncertain, it never sends the decision again
and only reads the state.

### Add a new device

1. Run `harw device add` and paste the code of the device. It starts with
   `HARW:ENROLL:1:`. A file or standard input also works, but the questions
   always need a terminal.
2. Compare the key code with the one on the device.
3. Choose the role, the duration and, if you want, one personal assistant.
   The assistant access is a second request with its own confirmation.
4. Import the server profile that the command prints as text and QR code.

For an Owner device, choose `Owner` and type `yes-owner`. The command first adds
the device as `maintainer` until revoked and with `approve`, waits until this is
in effect, and then raises it to `owner`. Owner devices are permanent until you
revoke them. If a step stays open, the command names the one that finishes it.
You can also run `harw device add` again. It continues an open request and never
decides twice.

### Connect a computer as a client

1. Run `harw device join` on the new computer. It prints its own code. The key
   stays in the AuthHub of its profile, so `auth_socket` must be set there.
2. Run `harw device add` on the server and paste that code.
3. Paste the `HARW:PROFILE:` code of the server on the new computer, or enter
   the path of a file with the code or the JSON profile.
4. Compare the key code of the server. Only then are its key and its alias
   saved. An alias that means another server is replaced only if you say so.
5. Connect with `harw attach --host ALIAS`.

If you stop in between, run `harw device join` again. It shows the same code.
The first start in a terminal and `harw setup start` offer this as well.
`harw setup start --topology existing-server` prints this command and creates no
plan.

### Without a running gateway

Roles and new devices are then put into effect at once. Assistant access is
recorded and takes effect when the gateway starts. If the gateway's own key
cannot be read, a new device also waits for that start.

## Provider (`harw provider`)

`harw provider add NAME --api DIALECT --base-url URL` creates
`providers/NAME.toml` in the active profile, or overwrites an existing one.
The following options apply:

- `--auth REF` names a secret reference (`env:VAR`, `secrets:NAME`, …). A
  plaintext key is rejected.
- `--auth-header bearer|x-api-key|api-key|none` selects how the key is
  transported. Without it, the dialect's default applies (`bearer`).
- `--no-auth` means: no key and no auth header, e.g. for a local vLLM or
  LM Studio server. This option excludes `--auth` and `--auth-header`.
- `--allow-insecure-lan` allows `http` to a private LAN IP (`10/8`,
  `172.16/12`, `192.168/16`). Otherwise `http` is only allowed for loopback.

If the base URL points at the local machine (or into the LAN with
`--allow-insecure-lan`), `add` without `--auth` automatically writes
`auth_header = "none"` and `max_concurrency = 1`.

`harw provider scan [NAME]` queries `/models` and writes one
`models/<id>.toml` per model. The context window (`context_window`) comes
from `context_length`, from vLLM's `max_model_len`, or, for local providers,
additionally from LM Studio's `GET /api/v0/models`. If the server reports
`supported_parameters` without `"tools"`, the scan sets
`[capabilities] tool_calling = false`. An existing `context_window` is kept
if the server does not report one.

Optional fields in `providers/<name>.toml`: `request_timeout_secs`,
`stream_idle_timeout_secs`, `retry_timeouts`, `max_tokens_field`
(`"max_tokens"`, `"max_completion_tokens"` or `"both"`),
`send_reasoning_effort`, `strict_tools`, `parallel_tool_calls` and
`allow_insecure_lan`. Local providers have their own defaults. The overview
and the startup commands for vLLM and LM Studio are in
[setup/local-models.md](setup/local-models.md).

## Skills (`harw skill`)

`harw skill` shows the skill catalog, previews which skill sections a task
would trigger, and checks a skill directory. `list`, `show` and `preview` run
the same operation as the chat command `/skills` (`/skills list`,
`/skills show NAME`, `/skills preview …`), so terminal and chat answer
identically. With `--json`, `preview` and `validate` print their structured
data; `list` and `show` print `{"text": "…"}` with the text output.

| Action | Effect |
| --- | --- |
| `list` | The configured skills with status and description. |
| `show NAME` | Description, declared tools and MCPs of one skill. |
| `preview [TEXT…] [--tool NAME]… [--error TEXT]… [--path PATH]… [--command CMD]… [--budget BYTES]` | Without any model call: the skill sections the first round of a fresh session would inject (context section `skills.triggered`) for this input — each with skill, section, trigger kind and key, bytes and trust class — and every hit that was dropped, with its reason (`already_delivered`, `turn_budget`, `session_budget`). |
| `validate DIR` | Reads `DIR/skill.toml` and `DIR/triggers.toml` the way the skill index does (same file, size and safe-read checks) and prints every error and every warning of the `triggers.toml` check verbatim (e.g. `triggers.keywords: 17 Einträge, nur die ersten 16 behalten`). A `DIR` that is a symlink or whose name starts with `.` is an error, because the index skips such skill directories. Needs no Harwness home. |

The `preview` inputs stand for what the turn loop reads from a session's
history:

- `TEXT` — a user message (keywords and error codes),
- `--tool` — the first use of a tool,
- `--error` — tool output (error codes such as `E0505`),
- `--path` — a path argument of an `fs.*`/`doc.*` call,
- `--command` — a command line of a `shell.*`/`process.*`/`job.start` call.

At least one input is required; the options are repeatable. The selection
uses the same `[skills]` settings and the same selection code as the turn
loop. The skill index is the session's own when one is available; otherwise
it is built the same way the runtime builds it (the trusted config layers of
the bound home, including the project settings directory, plus the bundled
skills, each with its `triggers.toml`). The `Index:` line (JSON `index`) says
which one was used, and also lists skills the index skipped and trigger
warnings it recorded. A native build with an embedded bundle reads only that
bundle, so its sessions can differ from a rebuilt index.

The per-round budget is `[skills] per_turn_bytes` (or `--budget`, 256 to
65536 bytes); the session cap is `[skills] per_session_bytes`, at most four
per-round budgets. The preview assumes an unknown model window, for which the
per-round cap applies unchanged. A session uses about 3 % of its window
(4 bytes per token), capped at the same value, so it reaches the cap only
from a window of about `per_turn_bytes / 0.12` tokens (about 34k tokens for
the default 4096 bytes, about 546k for 65536) and selects less below that.
The `Budget:` line (JSON `budget.full_cap_window_tokens`) gives the exact
threshold. The preview also selects when `[skills] triggered_injection =
false` and then says that a session would inject none of it.

In the chat, `/skills preview "TEXT" --command "cargo test"` and
`/skills validate DIR` (relative to the workspace root) do the same. Both are
read-only and run immediately, even during a turn; they are not available
over channels such as Telegram.

Exit codes: `0` success, `1` failure (the operation fails, `validate`
reports an error or a warning, the directory cannot be resolved, or the
output cannot be written), `2` usage error (no `preview` input, a `--budget`
out of range).

```bash
# Which skill sections would a failing test pull in?
harw skill preview "cargo test fails with E0505 in src/lib.rs" --command "cargo test"

# Check a skill directory before bundling it
harw skill validate harw-tool-sys/skills/sys-tools
```

## Tools (`harw tool`)

`harw tool` shows the tool index of this build: the same data the model gets
from the read-only model tool `tool.index`. It reads only data built into the
`harw` binary (the capability catalog, the registry profiles, the real tool
descriptions and the bundled skill manifests), needs no configuration and no
Harwness home, and writes nothing. It lists every tool the build knows, not
only the tools a particular session or role may call.

| Action | Effect |
| --- | --- |
| `list` | The tool families with their tool counts. A family is the name prefix before the first `.` (`fs`, `git`, `dod`, …); names without a `.` belong to `core`. |
| `list FAMILY` | One line per tool of the family: name, capability class, the first sentence of its description, the skill that explains it (`skill: …`) and the profiles that register it (or `always available`). |
| `describe NAME` | One tool: family, provider and crate, capability class, profiles, linked skill, how the default approval policy treats a call in the `ask`, `auto` and `full` approval modes, the full description and every parameter with type, whether it is required, and its description. |

The linked skill comes from the bundled skills (the only skill that lists
the tool in `skill.toml` `tools = [...]` or fires on it through
`[triggers] tools` in its `triggers.toml`) and from `#[tool(skill = "...")]`
bindings of the tool providers; a tool that several skills list has no link.
The summary is the first sentence of the tool's real description. Tools
whose description only exists inside a running session (`job.*`,
`agents.build`, the spawn, delegation and message tools such as
`delegate_wave` and `agent.result`, `matrix.*`, `plan.*` and `ask_user`,
`host.sudo_exec`, `container.*`, `browser.*`) and the `cargo.*` rows no
profile registers yet have none. With `--json`, `list`
prints the families (or the tools of the family) and `describe` the entry,
the description, the parameter list and the parameter schema.

Exit codes: `0` success, `1` unknown family (the message lists the known
families) or unknown tool, `2` usage error.

```bash
# Which read-only Harw-DoD tools are there, and what do they take?
harw tool list dod
harw tool describe dod.findings --json
```

The system prompt of every session whose profile advertises tools carries a
`## Tool families` block: the families of the profile tools listed under
`## Available tools`, each with its count, and a pointer to `tool.index`.
Tools the composition root adds beside the profile (the operation model
tools such as `tool.index` and `dod.*`, and `job.*` or `skills.*`) are not
counted there, and `tool.index` lists every tool of the build without
marking which of them the calling session has.

## Global flags

Global flags may appear before or after any command and apply to every
command.

| Flag | Effect |
| --- | --- |
| `--home DIR` | Uses `DIR` instead of `HARW_HOME` or `~/.harw` as the Harwness directory. |
| `--profile NAME` | Uses profile `NAME` instead of the active profile (takes precedence over `HARW_PROFILE`). |
| `-C DIR`, `--cwd DIR` | Behaves as if `harw` had been started in `DIR` (project detection, session list, jobs). |
| `--log LEVEL` | Log filter, e.g. `info` (default), `debug`, or `harw_core=debug,info`. |
| `--log-sensitive` | Also logs prompts, tool arguments and responses. Debugging only. |
| `-v`, `--verbose` | Shows every tool call with all arguments instead of a short preview. |
| `--json` | Prints the result as JSON (see below). |

## Session flags

Session flags are accepted anywhere, like global flags, but only take
effect for `chat` (including `harw` with no command), `exec` and `analyze`.
On every other command `harw` aborts with an error message pointing at
`chat`, `exec` and `analyze`, rather than silently ignoring the flag.

| Flag | Effect |
| --- | --- |
| `--mode MODE` | Starts in the given interaction mode (`chat`, `plan`, `explore`, `work`, `shell`). |
| `--approval ask\|auto\|full` | Approval mode for this session only: `ask` prompts on every tool call, `auto` lets uncritical calls through and checks the rest with a pre-filter and classifier, asking when in doubt, `full` never asks (not even for `process.kill`, `host.sudo_exec` or remote OCR uploads; only an explicit deny rule refuses a call). Overrides the configured default. |
| `--model ID` | Uses model `ID` for this session instead of the default model. |
| `--goal TEXT` | Sets a goal for the session to work towards at startup. |
| `--agent NAME` | Starts the session with agent definition `NAME` as its root (a built-in role such as `root-orchestrator`, or a custom definition) instead of the configured `active_agent_definition`. Applies to this session only; to make it permanent use `/agent use NAME` (remove with `/agent use --clear`), effective from the next session. |
| `--add-dir PATH` | Allows file access without confirmation under `PATH` as well (repeatable). |

The chat flags `-r/--resume` and `--all` are not global: they only apply to
`harw` with no command and to `harw chat`. `--all` also exists for
`harw session list`.

Sessions with no user turn at all are no longer saved. Older empty sessions
are hidden from the `harw -r` picker; they remain reachable via `--all` or
an explicit ID. A resumed session shows a resume notice instead of a new
greeting.

`harw session backfill-projects` looks for a project in the paths of old
sessions that have none and stores it. `--dry-run` only counts, `--since` skips
sessions last changed before that date. It prints numbers only, also with
`--json`. Sessions with unreadable metadata are skipped and left unchanged.

## Checking credentials (`harw auth`)

- Credentials are normalized on read: all ASCII whitespace (newlines, CRLF
  from `.env`, wrapped pastes) is stripped. This also applies to
  `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_API_KEY`.
- `harw auth token` validates the format of an Anthropic token before
  storing it: setup/OAuth tokens start with `sk-ant-oat`, API keys with
  `sk-ant-api`, and only printable ASCII is allowed. The error message
  names the cause, never the token value.
- `harw auth status` appends a short format check to each Anthropic token
  file, likewise without printing the value.

## Output with `--json`

Commands with a JSON form write exactly one formatted JSON document to
standard output with `--json`; notices and errors still go to standard
error.

- **Tables** (e.g. `harw session list`) become an array of objects whose
  keys are the column headers.
- **Single values** (e.g. `harw session show ID`) become an object.
- **Operations** (`harw jobs …`, `harw cycle …`, `harw agent skills|plugins`,
  `harw knowledge memory|diary|proposals`) return their structured data where
  available, otherwise `{"text": "…"}` with the text output.
- **`harw dod …`** prints one object per action (the same structure as the
  `/dod` command and the `dod.*` model tools; service actions report the
  `systemctl` steps they ran).
- **`harw tool …`** prints the same structure as the `tool.index` model tool
  (`describe` adds the description, the parameters and their schema).

Commands without a JSON form — such as interactive dialogs like
`harw agent uia-new`, `harw knowledge index` or `harw provider …` — abort
with `--json` with the message `` `<command>` does not support --json ``
instead of ignoring the flag. The exit status is then non-zero.

## Diagnose an endpoint (`harw diagnose`)

On Linux with `onion`, `harw diagnose` reads released diagnosis data of a phone or a server. It never reads chat text. The [device guide](guides/personal-device-access.md#diagnose-an-endpoint) describes the whole procedure and the grants.

```sh
harw diagnose --host ALIAS list
harw diagnose --host ALIAS compare --phone PHONE --server SERVER --seconds 20
harw diagnose --host ALIAS bundle --device DEVICE --output diagnosis.json
```

`PHONE`, `SERVER` and `DEVICE` are values from `list`. `compare` and `bundle` need an interactive terminal and ask you to type a confirmation.

- `compare` records steps and times on both devices for one chat and says where it hangs: the phone, the connection or the server. It also says if the server is only waiting or has finished, if the phone shows another chat, if nothing hangs or if the place is not known. The phone must share its display with recording, and the server grant must allow recordings. `--seconds` takes 5 to 600, 20 by default. `--purpose` is `stalled` (default), `slow`, `connection` or `other`. Ctrl+C ends it early.
- `bundle` shows the complete file and saves exactly that after you confirm. It never overwrites a file. The file holds no chat text and no device or session IDs. The grant must allow the export separately, on the server with `harw diagnose allow --export`. `--capture ID`, up to four times, keeps only those recordings. `--seconds` takes 10 to 600, 120 by default, and sets how long the source keeps the reviewed content.

## Harw-DoD (`harw dod`)

`harw dod` reads and controls the Harw-DoD suite (Detect · Orient · Defend,
see [DoD setup](setup/dod.md)). The read-only actions work as any user and
on hosts without the suite (they report "not installed"); everything goes
through the read-only client `harw-dod-client`, so the CLI, the `/dod` chat
command and the model tools `dod.status`, `dod.findings` and `dod.sensors`
agree.

| Action | Effect |
| --- | --- |
| `status` | Install state, system config and active profile, the six units, Warden state, sentinel health and the high/critical finding counts of the `[dod] findings_window_hours` window. Counts are prefixed `≥` and marked "partial" when older export data was not read (`lower_bound: true` in `--json`). |
| `doctor` | Read-only prerequisites: cgroup v2, kernel BTF, Landlock, `systemctl`/`systemd-sysusers`/`systemd-tmpfiles`, the daemons, the unit files, the config and both exports, plus three warning-only cgroup-root checks (`cgroup-root`, `profile-root`, `allowed-prefixes`, see [DoD setup](setup/dod.md#observe-harw-jobs-pl-97-e3)), the triage lines (`triage-model`, `triage-provider`, `triage-limits`, `triage-egress`, `watch-mode`, `watch-connect`, `approve-tty`, see [Triage model](#triage-model-harw-dod-model-dod-model)) and the execution chain table (below). Exit 1 when a prerequisite is missing. The build toolchain checks stay with `make -C harw-dod doctor`. |
| `findings [-n N] [--severity S] [--rule ID] [--since SPAN] [--job ID]` | The newest findings of the bounded export tail (default 50, at most 200), at or above severity `S`, of one rule, observed within `SPAN` (`90m`, `24h`, `7d`). `--job ID` keeps only findings whose `scope` lies within that job's own cgroup (path-component prefix, read from the job records of the project in the working directory); a job without a dedicated cgroup (no delegated cgroup root) gets none. |
| `sensors` | The sentinel health report (`health.json`): per-sensor state, readings, errors, last success, IPC counters; flagged stale after 2 minutes without an update. |
| `config check [--config PATH]` | Validates `/etc/harw-dod/config.toml` (or `PATH`) exactly like the daemons do (no symlinks, root-owned, not group/world-writable). Exit 0 only for a valid config that selects an `active_profile`. |
| `config suggest [--drop-in]` | Prints the DoD profile for harw's job cgroups under the resolved delegated cgroup root (`[jobs] cgroup_root`, `HARW_CGROUP_ROOT`, own delegated cgroup) plus the matching `[dod] allowed_cgroup_prefixes`; without a root, the template and a hint. `--drop-in` prints the sentinel `--cgroup-root` drop-in and the `harw-probe-bpf` ordering drop-in instead (see `docs/setup/dod.md`). |
| `enable` | Root only. Checks the config, then `systemctl daemon-reload` and `systemctl enable --now harw-dod.target` (`make -C harw-dod enable`). The Warden stays disabled. |
| `disable` | Root only. `systemctl disable --now harw-dod.target harw-sentinel.service harw-probe-bpf.service harw-probe-fs.service`, then disables `harw-warden.socket` and `harw-warden.service` (errors there are ignored), like `make -C harw-dod disable`. |
| `restart` | Root only. Checks the config, `systemctl daemon-reload`, `systemctl restart harw-dod.target`. |
| `warden status` | Warden state, guard file and socket unit. |
| `warden enable` | Root only. Creates `/etc/harw-dod` (mode `0750`, only when missing) and the guard file `/etc/harw-dod/warden.enable`, then `systemctl daemon-reload` and `systemctl enable --now harw-warden.socket` (`make -C harw-dod enable-warden`). `kill_requires_human` stays true. |
| `warden disable` | Root only. `systemctl disable --now harw-warden.socket harw-warden.service`, then removes the guard file. |
| `install --print-systemd [UNIT]` | Prints the embedded units (see above). |
| `model show` | The DoD triage model `[dod.triage]` (model, provider and its locality, effort, `max_tokens`, `max_parallel`) and the configured and effective `[dod.watch] mode`, see [Triage model](#triage-model-harw-dod-model-dod-model). Exit 1 when the harw home does not exist. |
| `model set <provider>/<model>` | Writes `[dod.triage] model` into the home config (`<home>/config.toml`). Refused under `sudo` (exit 3). |
| `model clear` | Removes `[dod.triage] model` from the home config. Refused under `sudo` (exit 3). |

On Linux with `onion`, a personal assistant may look at a new finding of its own assignment by itself. This is off until you allow it and holds until you withdraw it. It also ends with the read grant of the assignment, and after a new assignment, a new grant or a new diagnostic permission. It needs the `diagnose` release of the assignment and a permission from `harw uia notebook ... diagnose requester allow`. `--source` takes the position of a source in that permission.

```sh
harw dod assistant --owner-device D --instance UIA --rule RULE checks allow --permission REVISION --source 1 --status
harw dod assistant --owner-device D --instance UIA --rule RULE checks show
harw dod assistant --owner-device D --instance UIA --rule RULE checks withdraw
```

`allow` and `withdraw` first show a preview and are repeated with `--confirm`. The checks only read. By default there are at most 4 in 24 hours, each with at most 12 queries and 45 seconds. See [Assign a DoD incident](setup/dod-assistant.md#cover-several-rules).

The service actions only call `systemctl` and write (or remove) the one
guard file; they never run `cargo` or `make`, and harw never talks to the
Warden or the escalation binaries. Membership in `harw-dod-readers` (needed
to read the exports as a regular user) is still granted by hand, see
[DoD setup](setup/dod.md).

Only the system export `/var/lib/harw-dod/export` (`source: system`),
which only the sentinel writes, is verified. Findings and sensor health
from the harw home fallback (`<home>/dod/export`, used only when the system
export directory does not exist) or from a configured `[dod] export_dir`
are labelled `UNVERIFIED` with the source and its hint in the text output
of `status`, `findings` and `sensors`, and carry `"verified": false`,
`"source"` and `"hint"` in `--json` (the same as `/dod` and the `dod.*`
model tools); they are not Harw-DoD facts, and `doctor` reports these
exports as `WARN`. A system export that exists but cannot be read is
reported as unreadable with the hint to add the user to `harw-dod-readers`;
it is never replaced by the home fallback.

### Triage model (`harw dod model`, `/dod model`)

The model that receives DoD findings for automatic triage is chosen by a
human and set only in a trusted layer (PL-100 §3.2): `[dod.triage]` counts
from the home config and the active profile, never from a project. Every
triage view (`harw dod model`, `/dod model`, both doctors) reads these two
layers only, including the `providers/<name>.toml` of the triage provider,
so a project cannot change the locality shown; these are also the only
layers a per-host `harw-dod-watch` (phase 2, no project) has. `harw dod
model` and the chat command `/dod model` (TUI and CLI sessions; remote
channels cannot reach it) share one implementation:

```text
harw dod model show
harw dod model set local/qwen2.5-coder
harw dod model set openrouter/openai/gpt-4o
harw dod model clear
```

A bare `harw dod model` (like `/dod model`) is `show`.

- `set` validates the reference before anything is written: `<provider>/<model>`,
  printable ASCII without whitespace, at most 256 bytes, no empty, `.` or
  `..` segment; the model part may contain further `/`. Whether the provider
  and the model exist is not checked. A rejected value is not echoed back
  (exit 2).
- `set` and `clear` edit only `[dod.triage] model` in `<home>/config.toml`,
  keeping comments and all other keys, and never create the home. A model
  in the active profile takes precedence; the output says so
  (`"overridden": true` in `--json`). The session that ran `/dod model`
  updates its live configuration; other running sessions pick the change up
  on their next configuration load.
- `show` (and the output of `set`/`clear`) names the provider and its
  locality: `lokal` when the provider's `base_url` is loopback (exactly
  `localhost`, `127.0.0.0/8`, `::1`) or a Unix socket (`unix:`,
  `http+unix:`, `https+unix:`), `remote` for any other host, including a
  subdomain such as `foo.localhost` (without an RFC 6761 resolver it may be
  resolved through DNS to another host), `unbekannt` when the provider is
  not configured. The locality is shown, not enforced. A provider with
  `enabled = false` (every catalog-seeded provider starts so) is marked
  disabled with the hint `harw provider enable <id>`.
- Without a model there is no automatic triage and no fallback to the
  session model: with `[dod.watch] mode = "triage"` the watch acts as
  `notify`, and every view says `kein Triage-Modell gesetzt → notify`. The
  same holds for a model whose provider has no `[providers]` entry or is
  disabled: `show` reads `triage (effective notify)` with the note
  `Triage-Provider nicht konfiguriert → notify` or `Triage-Provider
  deaktiviert → notify` (`notes` in `--json`).
- The effective mode in `show` and `/settings` (`watch.effective_config` in
  `--json`) only applies that rule. Whether `egress_allow_cidrs` in
  `/etc/harw-dod` blocks triage is checked by the doctor alone; `show` points
  there (`egress allowlist: see /dod doctor`).
- `set` and `clear` are refused under `sudo`: the resolved home would be
  root's, or a user's home would get a root-owned config file. `show` under
  `sudo` notes that it shows root's home.

`/dod model` is no model tool and is in no tool profile. `/settings` shows
the session's values read-only (and offers `dod.watch.mode` as a choice); it
also looks the triage provider up in home and profile only. The TUI
settings panel and the TUI output of `/settings show` list four read-only
DoD rows: `[dod.approve] tui_tty`, labelled `schwächere Bindung, nur
Freeze/Thaw` (it changes only in the config file), the triage model with
the hint `/dod model set <provider/model>` (no free-text edit), and the
triage `effort` and `max_tokens` (unset: model or dispatcher default). A
value that is not valid (no `<provider>/<model>` reference, an unknown
effort, `max_tokens` outside 1 to 32768) is not echoed; the row reads
`invalid (see /dod model show)`.

`harw dod doctor` and `/dod doctor` end with the triage lines, read from the
home and the active profile (PL-100 WP 1.9 and WP 0.3). None of them is ever
`MISS`, so they never change the exit code:

| Check | Content |
| --- | --- |
| `triage-model` | The model. Without one and with `[dod.watch] mode = "triage"`: `WARN kein Triage-Modell gesetzt → notify` (no fallback to the session model). |
| `triage-provider` | Only with a model: the provider and its locality, `lokal` or `remote` (`OK`, shown, not enforced) or `unbekannt` (`WARN`, no `[providers]` entry or a `base_url` without a host). A disabled provider is `WARN … deaktiviert` with the hint `harw provider enable <id>`. |
| `triage-limits` | `effort`, `max_tokens`, `max_parallel` (unset values show the model or dispatcher default). |
| `triage-egress` | The `egress_allow_cidrs` of the active profile in `/etc/harw-dod/config.toml`. Empty, no `active_profile` or no valid system config while triage is requested: `WARN triage blockiert: egress_allow_cidrs leer → effektiv notify`. An unreadable system config (a regular user) is `WARN … nicht prüfbar`; check it as root. |
| `watch-mode` | The configured mode and what it effectively does, e.g. `triage → effektiv notify (kein Triage-Modell; egress_allow_cidrs leer)`; a provider without a `[providers]` entry adds `Provider nicht konfiguriert`, a disabled provider `Provider deaktiviert` (no fallback to another provider or the session model). |
| `watch-connect` | `[dod.watch] autoconnect`: whether `harw-dod-watch` connects to the gateway on start. |
| `approve-tty` | `[dod.approve] tui_tty`; while on it is labelled `schwächere Bindung, nur Freeze/Thaw` (kill and isolation only through approval path A or B). |

When the harw configuration cannot be read, one `WARN triage-config`
replaces every line except `triage-egress`. The same happens under `sudo
harw dod doctor`: the home would be root's, so `triage-config` says to run
`harw dod doctor` without sudo for the triage settings, while `triage-egress`
(readable only as root) stays. `harw dod doctor` without an existing harw
home (e.g. a mistyped `--home`) does the same (`harw-Home nicht gefunden`)
instead of printing the defaults as settings, as `harw dod model show`
fails in that state. In `--json` the lines are ordinary entries of
`checks` (`id`, `level`, `detail`); no other key changes.

### Execution chain (`harw dod doctor`, `harw doctor`)

`harw dod doctor` ends with one table that answers "can harw run a
sandboxed, cgroup-limited, Harw-DoD-observed job on this host?"
(`harw_dod_client::chain::ExecutionChainReport`). The first line names the
highest stage reached (`execution chain: ready`, or `none`); each further
line is `stage  item  level  detail`. The items per stage:

| Stage | Items |
| --- | --- |
| `installed` | `harw`, `killer`, `harw-agent-runner`, `harw-job-exec` |
| `configured` | `config` (the harw config loads), `cgroup-root` (the delegated root resolves and is delegated) |
| `running` | `harw-serve` (`harw service status`), `harw-dod.target` |
| `ready` | `bwrap`, `trampoline`, `landlock-abi`, `dod-profile-covers-root`, `warden`, `serve-workspace` |

Levels are `ok`, `warn` (works, but weaker than the full chain), `miss`
(the stage is not reached) and `skip` (not applicable here, e.g. every DoD
item on a host without the suite). A stage counts as reached when no item
in it or below it is `miss`. `serve-workspace` is `ok` only when the serve
worker's root (its HARW home) is the project workspace of the invocation,
`skip` outside a project or while `harw-serve` is not running, and a
standing `warn` otherwise. With `--json` the same report is the
`execution_chain` key of the doctor object (`installed`, `config`,
`cgroup_root`, `serve`, `dod_target`, `bwrap`, `trampoline`, `landlock_abi`,
`dod_profile_covers_root`, `warden`, … — each item with `id`, `stage`,
`level`, `detail`). The table is informational: it never changes the exit
code of `harw dod doctor`.

`harw doctor` reports the same report as one check per stage,
`chain/installed`, `chain/configured`, `chain/running` and `chain/ready`;
each is `ok` (all items `ok` or `skip`, "n ok (m skipped)") or a warning
that lists the `warn`/`miss` items, never a failure. The verify runner logs
the same table. There is no TUI mark for it yet.

`/dod config suggest` in the chat prints the static template with `<R>`
placeholders; only `harw dod config suggest` fills in the resolved root.
Run `config suggest` and `doctor` as the harw user: under `sudo` harw reads
the home of root's environment (unless `--home`), and as euid 0 the
cgroups of the harw service units only count as candidates.

Exit codes: `0` success, `1` failure (a `systemctl` step failed, a
prerequisite is missing, an export is unreadable), `2` usage error, `3`
refused (not root, or no valid `active_profile` for `enable`/`restart`).

## `harw kill`

`harw kill` selects processes precisely and terminates them reliably. It is
a thin wrapper: every argument after `kill` is forwarded unchanged to the
bundled `killer` binary (crate `harw-killer`; see `harw-killer/README.md`
and `harw-killer/src/cli.rs` for the full flag reference), so
`harw kill --help` shows `killer`'s own help. Linux only.

The engine uses **pidfd**-based process selection: it matches processes by
exact executable basename and/or PID, sends **SIGKILL immediately**
(no SIGTERM phase), waits, and sends a **second SIGKILL** to survivors.
Both signal attempts use the same pidfd handle, so a killed PID cannot be
reused by an unrelated process in between. PID 1, `killer` itself and its
own ancestors (such as the calling shell) are always protected.

Common flags (see `harw-killer/src/cli.rs` for the authoritative list):

| Flag | Effect |
| --- | --- |
| `-p`, `--process NAME…` | One or more exact executable basenames to match (repeatable). |
| `--pid PID…` | One or more explicit PIDs to match (repeatable). |
| `--uid UID` | Restricts the selection to this effective UID. |
| `-n`, `--dry-run` | Preview the selection only; no signal, no confirmation, no sudo. |
| `-y`, `--yes` | Skip the interactive confirmation. |
| `-t`, `--timeout SECONDS` | Seconds to wait before the second SIGKILL (default 5). |
| `--kill-wait SECONDS` | Seconds to wait after the second SIGKILL before reporting a survivor (default 2). |
| `--json` | Machine-readable report on stdout; diagnostics on stderr. |
| `--no-sudo` | Never invoke `sudo` for processes owned by another user. |

At least one selector (`--process` or `--pid`) is required; `harw kill`
never selects "all processes". Processes owned by another user are handled
as a separate group via `sudo` unless `--no-sudo` is given.

```bash
# Preview which rustc/cargo processes would be selected
harw kill -p rustc cargo -n

# Kill all `node` processes owned by the current user, no confirmation
harw kill --process node -y

# Kill an explicit PID
harw kill --pid 12345 -y

# Wait 3 seconds before the second SIGKILL instead of the default 5
harw kill -p cargo -y -t 3
```

The agent tool `process.kill` uses the same underlying engine
(`harw_killer::api`) but is more restricted: it only ever terminates
processes owned by the current user (processes of other users are reported
as errors, never killed — no `sudo`), it always requires user approval
before running, and it is never invoked via `sudo`. It also requires the PID
and start time of each target from `process.list` and refuses a call without
them; `harw kill` does not.

## Older spellings

The following spellings still work but no longer appear in `--help`. On
use, `harw` prints a note on standard error pointing at the new name, e.g.
``Note: `harw lens` is now `harw knowledge index`.`` `settings` and `models`
are aliases of `config` and `model` respectively, and remain valid
permanently.

| old | new |
| --- | --- |
| `harw settings …` | `harw config …` |
| `harw settings provider …` | `harw provider …` (or `harw config provider …`) |
| `harw models …` | `harw model …` |
| `harw models delete TARGET` | `harw model remove TARGET` |
| `harw models scan …` | `harw provider scan …` (or `harw model scan …`) |
| `harw catalog [--refresh]` | `harw model catalog [--refresh]` |
| `harw connect --channel telegram [--pair CODE]` | `harw channel connect telegram [--pair CODE]` |
| `harw lens [build\|status]` | `harw knowledge index [build\|status]` |
| `harw uia new` | `harw agent uia-new` |
| `harw run TEXT…` | `harw debug echo TEXT…` |
| `harw classify TEXT…` | `harw debug classify TEXT…` |
| `harw install --print-systemd [UNIT]` | `harw dod install --print-systemd [UNIT]` |
| `harw analyze --bottom-up` / `--top-down` | `harw analyze --order bottom-up` / `--order top-down` |
| `/skills`, `/plugins` (chat only) | `harw agent skills …`, `harw agent plugins …` |
| `/memory`, `/context-proposal` (chat only) | `harw knowledge memory …`, `harw knowledge proposals …` |
| Jobs, chat only | `harw jobs list\|show\|approve\|deny\|cancel\|retry` |
| `/cycle` (chat only) | `harw cycle list\|status\|stop` |
| `harw -r SESSION` | still valid; also `harw session resume SESSION` |
| `HARW_PROFILE=NAME harw …` | still valid; also `harw --profile NAME …` |

`--bottom-up` and `--top-down` are mutually exclusive with each other and
with `--order`; combining them is a parse error.

## Local diary (`harw knowledge diary`)

These commands use the same active local profile and access rules as TUI
`/diary`. They do not contact a model or a Gateway. Days use UTC. Without
`--agent`, `show` reads your own diary; `search` searches all visible diaries
unless you specify an agent. `note` always appends to your own diary and
reads the text from standard input until EOF (UTF-8, at most 16 KiB), so
the note does not need to appear in the command line.

```bash
harw knowledge diary today
harw knowledge diary show --agent root --from 2026-11-20 --to 2026-11-24
harw --json knowledge diary search --agent root -- "--from=example"
harw knowledge diary note < note.txt
```

## Examples

```bash
# Start chat in explore mode with a different model
harw --mode explore --model openrouter/qwen/qwen3-coder "How is the project structured?"

# One-shot request in a different directory, without confirmation prompts
harw -C ~/src/project --approval full exec "Format all Rust files"

# List sessions across all projects as JSON and resume one
harw session list --all --json
harw session resume 3f2a

# Add a provider, query its models, set the default model
harw provider add local --api ollama --base-url http://localhost:11434
harw provider scan local
harw model default local/qwen3

# Attach a local vLLM server without a key and read its context window
harw provider add vllm --api openai-chat --base-url http://localhost:8000/v1 --no-auth
harw provider scan vllm

# Refresh the provider catalog from models.dev
harw model catalog --refresh

# Approve or deny a pending job
harw jobs list
harw jobs approve job-17 --note "Reviewed"
harw jobs deny job-18 --reason "Too broad"

# Search memory, manage skills
harw knowledge memory search "build failure"
harw agent skills list

# Connect Telegram and finish pairing
harw channel connect telegram
harw channel connect telegram --pair ABCD-EFGH

# Check with a different profile
harw --profile work doctor

# Analyze bottom-up from the roots, preview only
harw analyze --order top-down --dry-run

# Kill stray build processes
harw kill -p rustc cargo -n
harw kill -p rustc cargo -y
```
