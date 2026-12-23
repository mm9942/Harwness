# Files: editing, assistant file work, sealed parallel transfers (PR 180) - final plan

Basis: source of the integration tree including uncommitted edits. Nothing was built or run. Line numbers move while other teams edit; the names count.

Wishes: T7, T8, T9 (terminal sessions) and F1 to F6 (files). All belong to PR 180.

`K` = `mobile/android/app/src/main/kotlin/dev/harw/mobile`.

## Result for the user

- In Files you create, edit, rename, move, delete and restore on a host. If the file changed meanwhile, you see the difference and nothing is overwritten.
- Large files and folders load in several parts at once, continue after an interruption, and appear only when complete and checked.
- "Update file X on my development server", "find the file in the project" and "copy these files to the server" work in the assistant chat.
- A folder has a terminal icon that opens a terminal there. A terminal session has an X, a "+" and a long-press menu with "Duplicate" and "Files".

## What exists today

| Fact | Where |
|---|---|
| Read only: list exports, list folder, open, cancel | `harw-protocol/src/cloud_files.rs:10` |
| One 64 KiB block in flight, 256 MiB limit, tickets bound to one connection | `harw-cloud-files/src/browse.rs:23`, `harwness-sdk/src/cloud_files.rs:22`, `mobile/rust/src/core/cloud_files.rs:21` |
| The server rejects binary frames from clients | `harw-session-ws/src/codec.rs:377` |
| Files runs only over a pinned Onion connection with mutual node authentication. Agents are refused. There is no route through a gateway. | `harw-session-host/src/host.rs:3246`, `mobile/rust/src/core/route.rs:1069` |
| Four Files connections per device, two Terminal connections, twelve in all | `harw-node-listener/src/revoke.rs:148-163` |
| A sealed envelope exists (hybrid post-quantum HPKE, signed). It needs an issuer, a signing and a receiving key, and a card lives at most 7 days. | `harw-session-remote/src/endpoint_credentials/sealed.rs`, `harw-protocol/src/e2ee/credential.rs:24` |
| Atomic replace exists but keeps only the mode | `harw-fsutil/src/atomic.rs:197` |
| A file revision is a hash of metadata, not of the content | `harw-cloud-files/src/boundary.rs`, `revision` |
| Two terminal sessions per device by default; owner terminals start only in `/root` | `harw-terminal/src/broker.rs:33`, `harw-job-exec/src/terminal.rs:279` |
| In on-device mode the phone has no host anchor | `K/PinnedOnionAccess.kt:18`, `mobile/rust/src/core.rs:2140` |

## Design in one paragraph

A second protocol version, `cloud_files.v2`, stands beside v1. It has one operation: send an opaque sealed frame, get an opaque sealed frame. Listing, searching, editing, transfers and commands are messages inside the seal. The host decides rights, writes safely and remembers changes. One shared Rust engine does transfers for phone, server and desktop. v1 stays unchanged for old peers. v2 is granted only on a visit that carries nothing but Files.

## The seal

A new crate `harw-sealed-files` builds on the existing envelope. It adds no cryptographic crate to the lock files.

1. **Keys.** Each end has its own file keys: issuer, signing and receiving. Private keys stay in the host state directory or are wrapped by the phone's Keystore. The node identity key remains for the handshake only.
2. **Key cards.** A card holds the public keys, signed by the end's own issuer key. The first card is accepted only over the pinned, mutually authenticated connection, must name exactly that node and fingerprint, and its issuer key is then pinned. Renewal is automatic; there is no approval step. A different issuer key is refused until it comes over the pinned connection again.
3. **Visit.** Each connection has its own visit. The host sends a fresh random context and its time. The client opens the visit with one signed HPKE envelope carrying a random 32-byte secret. An old envelope is useless because its context no longer exists. Using the host's time avoids refusals when a phone clock is wrong.
4. **Records.** Everything after that is ChaCha20-Poly1305 with separate HKDF keys per direction, a counter as nonce and a replay window. A visit ends before the counter could repeat.
5. **Parts.** The starting device creates a fresh content key per transfer. The binding is the BLAKE3 hash of transfer id, origin, revision, size and part size. Part key = HKDF(content key, binding). Each part is XChaCha20-Poly1305 with its own random nonce, so sending a part again can never reuse a nonce, even if a local program changed the file without a visible revision change. Binding, index, total and length are authenticated.
6. **Whole file.** The sending end supplies a BLAKE3 digest of the whole file. The receiver checks it before the file becomes visible.

The content key travels only inside a sealed record. A new revision always means a new transfer and key.

### What is protected against whom

| Route or place | Cannot read | Can still see |
|---|---|---|
| Direct Onion (today's only Files route) | Network, relays; already so today | Traffic volume and times |
| A forwarder or gateway in between (not offered today) | Names, contents, keys, edits, commands | Sizes, times, device identities |
| Unfinished parts on phone or host | Anyone who copies the storage without the Keystore. The host stores no upload key. | Sizes |
| The two end hosts and root on them | Not protected | Everything they process |
| Assistant running on a gateway | Not protected against that gateway: it is an end of the transfer and holds the content key | What the assistant reads and sends; its model provider sees that content too |
| Interactive terminal | Network, relays (TLS inside Onion, direct to the host) | Not part of this seal |

One limit: somebody who recorded traffic at a future forwarder and later steals the host's receiving key can open the recorded visits. The Onion route itself does not have this weakness. The app must not claim more than this table.

## Rights

- **Writing is separate.** A new table `writers` holds export, tenant, device, fingerprint and export generation. It works only together with a valid read grant. Existing grants stay read-only.
- **Who gives it.** Locally: `harw-cloud-files allow-write` and `revoke-write`, with preview and `--confirm`. On the phone: a device with the Owner role confirms once per export with PIN or biometrics. The host checks the current Owner role itself; the PIN protects only against another person holding the phone. Any other device needs the local command.
- **How long.** Until revoked, with no expiry and no repeated questions. Losing the Owner role or the read grant ends it at the next operation.
- **A local `revoke-write` wins.** The phone cannot switch it on again; only the local command can.
- **Revoking one device** does not end the writing right of others, although the export generation changes.
- **Agents** are refused by the host as today. An assistant works through the device it runs on, and that device needs the right. On the phone the assistant also needs its own switch: off, read, or read and change.
- **What writing means.** Whoever may write to a home folder or to the whole filesystem can place programs and start files there. This is as strong as running commands. Preview and phone dialog say so.
- Existing exclusions stay: no links, no other mounts, no private paths, no credential-like names, no names starting with a dot unless published as documents, no files with several hard links. When a search or list leaves names out, it says that some were left out, without naming them.

## Changing files

Operations: create file, create folder, edit, rename, move, delete, restore, empty trash, list trash. Edits come as exact text, unified patch or full text. Text above 512 KiB is read and stored through the transfer path.

1. Every change has a `change_id` and an expectation: the known revision with the digest of the text that was read, or "must not exist". The digest catches a change that left the metadata equal.
2. The host writes a temporary file in the same directory, syncs it, checks right and revision once more, renames and syncs the directory. Mode, owner, group, extended attributes and ACL are kept. If they cannot be kept, the change is refused. Programs with set-uid, set-gid or file capabilities are refused.
3. Create and rename never overwrite.
4. A journal entry is written directly before the rename and names the temporary file. After a crash the host compares that file with the target and usually knows the result. Only if it cannot, the answer is "outcome unknown"; the client reads the file again and never repeats silently. Repeating the same id returns the stored result. The same id with other content is a conflict.
5. If the file changed, the answer is `Changed`. The editor shows both versions and offers "apply my change to the new version" or "save as copy". There is no "overwrite anyway".
6. Delete moves the item to a trash on the same filesystem for 30 days. If that is impossible, the host says so and permanent deletion needs its own confirmation.
7. A folder that contains a private path (for example the harw state) or the root of another export cannot be renamed, moved or deleted. Otherwise the protection would be lost with the old path. If a deleted folder contains entries the device cannot see, their number is shown first.

Honest limit: a local program can still write between the last check and the rename. The gap is very short but cannot be closed for programs that take no lock.

## Transfers

| Topic | Rule |
|---|---|
| Part size | 64, 128, 256 or 512 KiB, fixed per transfer, chosen from size and last measured speed |
| Parallelism | 1 to 8 parts, adapted to speed and errors. At most 4 MiB of parts in phone memory. Host: 8 workers shared fairly. |
| Lanes | Up to 3 connections on separate Onion circuits for all transfers with one host, because one circuit limits speed. The fourth allowed connection stays free for browsing. |
| Size | 64 GiB per file in v2, with a check of free space before start |
| Resume | Transfer id, revision and a map of finished parts are stored. A part counts only after it is synced. Only missing parts are requested. |
| File changed | Received parts are discarded and the user is told. Two revisions are never mixed. |
| Retry | Growing pauses; continues when the network returns, after a process restart and after a reboot |
| Folder | One job with a state per file; several files in parallel; one failure does not stop the others |
| Download end | Check all parts and the digest, then write to the chosen place. An interrupted write is started again from the complete parts. |
| Upload end | The host decrypts into a temporary file beside the target, checks digest, right and revision, then renames |
| Host to host | The device relays encrypted parts unchanged and seals the key for the target. The target learns the binding, not the path on the source. The hosts need no trust in each other. |
| Clean-up | Unfinished transfers are removed after 7 days, or at once when cancelled |

An upload first encrypts the source into private storage, so later changes to the source cannot mix in. This needs free space of the same size on the phone. The host needs room for the parts and for the finished file; both are checked before the start.

On Android 14 and later a user-initiated job runs transfers. Older versions use the foreground service plus a job that waits for the network. The notification shows speed and progress and offers pause, continue and cancel. If the app's secure storage is locked, the transfer waits and says so.

## Assistant

Ten tools: `hosts.list`, `hosts.find`, `hosts.read`, `hosts.edit`, `hosts.write`, `hosts.manage`, `hosts.purge`, `hosts.copy`, `hosts.run`, `hosts.status`.

- Listing, finding, reading and status run without a question, like `device_read` today. Changes use the normal approval path and show the difference in the question. The approval is valid only for exactly this change and revision.
- `hosts.purge` (permanent deletion) and `hosts.run` (fixed commands) always ask in `ask` and `auto`. Full mode runs them without a question, unless a deny rule applies.
- A free shell line is a human action by contract. The assistant can propose one; it is sent only after a person has confirmed the full text, in every mode.
- The tools cannot give rights. "Allow writing" is not a tool.
- File names, contents and command output are untrusted data for the model.

| Where the assistant runs | Route |
|---|---|
| On the phone | Phone core with the phone's saved, pinned hosts. This also works in on-device mode, which needs a new anchor. |
| On a gateway or desktop, other hosts | SDK client with that machine's own device enrolment. It needs its own grants on the other hosts. |
| On a gateway, its own files | The same rules and exports without a network, with the rights of the device that sent the message |

In the personal chat the tools come through the registry of `chat-tools`: reading as tools, every change and command as a proposal that the user confirms. The confirmed proposal is then carried out exactly as shown.

## Commands on another host

Commands travel as sealed records to the existing operator-command service. Its grants, receipts and rule "an unknown outcome is final" stay. The sender stores a receipt before sending and afterwards asks only for the status. It never sends the same command again and never changes route after an uncertain result. Free shell lines and folder choices come from `command-shell-expression-mode`; no second mechanism is built. The existing command screen uses the sealed route when the host offers it.

## Terminal

- **Start folder (F1).** `harw.terminal.v3` adds the message `OpenIn` with an absolute folder. The launcher opens the folder without following links and the child process verifies that it is the same folder. HOME stays unchanged. Contained profiles accept only folders inside their workspace. Nothing is typed into the shell. The phone remembers the folder with the session.
- An old host gets no folder request. The app says that this host needs an update.
- The host names the absolute folder to Owner devices on every publisher in v2. Today only a root publisher does (`browse.rs`, `catalog`).
- **X (T7).** At the right edge of the open session with a small margin. It ends the remote session, then closes the tab. If the end is not confirmed, the tab stays and shows that.
- **"+" (T8).** Opens another session, on the same or another host, without closing the current one. The default limit rises from 2 to 4 per device, matching the app's four tabs. The listener's limit of 2 Terminal connections must rise too, otherwise the third tab is refused.
- **Long press (T9).** "Duplicate" opens a new session with the same host, profile and start folder. "Files" uses the same label as the Files entry (`cloud_files_title`) and opens that host.

## Special cases

| Case | Rule |
|---|---|
| Old host, new app | Reading works as today; writing shows "needs an update" |
| Old app, new host | v1 unchanged |
| Old host program after a rollback | Ignores the new tables. If it changes shares, the writing rights of those exports must be given again. |
| Right revoked during a transfer | Stops at the next part; stored parts are deleted |
| Host restarted | New visit; the client sends the key again and continues |
| Export rotated by an unrelated grant change | Reload and continue if path and revision still match |
| File name is not valid text | Shown but not editable, never guessed |
| Patch does not fit exactly | Refused with the first place that differs; no fuzzy matching |
| Binary or very large file in the editor | Editor refuses; download and upload remain |
| Disk full | Refused before start where known; a partial file never becomes visible |
| Two devices edit the same file | The second gets `Changed` |
| App update during a transfer | Continues; an unreadable older store is reported and restarted, never guessed |

## Packages

One package is one job for reviewer, coder and controller. Paths overlap only where one package depends on the other. Lock files are updated by the central build and belong to no package.

| Key | Content | After |
|---|---|---|
| `files-wire` | v2 messages, port method | - |
| `files-seal` | Keys, visit, records, parts | `files-wire` |
| `files-text-change` | Exact, patch, full text, diff | `files-seal` |
| `files-frames` | Binary frames both ways, 8 in flight | `files-wire` |
| `files-write-right` | Writers, journal, trash and upload tables, commands | `files-wire` |
| `files-safe-write` | Safe replace, create, move, delete, restore | `files-write-right`, `files-text-change` |
| `files-host-read` | Sealed visit on the host, listing, search, sending parts | `files-safe-write` |
| `files-host-upload` | Receiving parts | `files-host-read` |
| `files-host-wiring` | Connect all of it to the running host | `files-host-upload`, `files-frames` |
| `files-transfer-engine` | Client, store, resume, copy | `files-text-change` |
| `files-lanes` | Separate Onion circuits | `files-frames`, `terminal-folder-clients` |
| `files-sealed-commands` | Commands through the seal | `files-host-wiring`, `command-shell-expression-mode` |
| `files-phone-core` | Phone interface | `files-transfer-engine`, `files-lanes` |
| `files-phone-background` | Background transfers | `files-phone-core` |
| `files-phone-editing` | Editor, upload, copy, trash | `files-phone-background` |
| `files-assistant-tools` | The ten tools | `files-transfer-engine` |
| `files-phone-assistant` | Tools on the phone | `files-assistant-tools`, `files-phone-background` |
| `files-sdk-assistant` | Tools on gateway and desktop | `files-assistant-tools`, `files-lanes`, `files-host-wiring`, `chat-tools` |
| `files-command-clients` | Sealed route for the command screen and SDK | `files-sealed-commands`, `files-phone-assistant`, `files-sdk-assistant` |
| `terminal-folder-host` | Start folder, limit 4, connection limits | - |
| `terminal-folder-clients` | Start folder in the clients | `terminal-folder-host`, `files-frames` |
| `terminal-tabs` | X, "+", long press | `terminal-folder-clients`, current terminal team |
| `files-terminal-links` | Files to terminal and back | `terminal-tabs`, `files-phone-editing` |
| `files-docs` | User documentation | all |

`command-shell-expression-mode` and `chat-tools` come from other plans. Packages touching files that another team holds start after that team.

The TUI Files page keeps v1 for now. The assistant in the same program uses v2.

## Done when

1. A file edited on the phone is changed on the host with owner, mode and ACL intact. A file changed meanwhile is not overwritten.
2. A device without the writing right is refused. An Owner device confirms once and is not asked again after restart or update.
3. A large file and a folder finish after the network was cut, the app was stopped and the host was restarted. No finished part is loaded twice.
4. A changed source, a swapped part, a wrong total or a wrong digest never produces a visible file.
5. A forwarder in a test sees only opaque frames. Repeated frames change nothing.
6. The assistant finds, edits and copies files on a host: on the phone (also in on-device mode), on a gateway and from the personal chat. Changes follow the approval mode.
7. A command with an uncertain result is never run twice.
8. The terminal opens in the chosen folder. Four sessions stay open side by side. X, "+", Duplicate and Files work in English, German, Spanish and French.
9. An old app with a new host, and a new app with an old host, still list and download.
