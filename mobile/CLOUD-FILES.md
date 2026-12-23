# Cloud Files on a Linux source

Cloud Files gives each explicitly selected, enrolled device access to individual exports over the authenticated Onion session. Sharing an export gives reading only. Writing is a separate right for one export and one device. Commands are a third, separate right. A freshly initialized source exposes an empty catalog. Device administration and publication run locally as the same unprivileged OS account as the listener.

Current gateways and apps use the sealed version `cloud_files.v2` next to the unchanged read-only `cloud_files.v1`. Both run only over the authenticated Onion connection.

## Build and select the source

Build the source components with `cargo build -p harw-cli --features onion --bin harw` and `cargo build -p harw-cloud-files --bin harw-cloud-files`. The gateway discovers an initialized store in the active profile's `session-host/remote/cloud-files-v1` directory at listener startup. Grant changes then take effect on the next request or bounded chunk.

Set `SOURCE_ID` to the local node ID in the source's session listener configuration. Select the same Harw home and active profile as that listener. The following example shows the default Harw home and an example profile name.

```sh
HARW_ROOT="${HARW_HOME:-$HOME/.harw}"
PROFILE=default
STATE_DIR="$HARW_ROOT/profiles/$PROFILE/session-host/remote/cloud-files-v1"
admin() { harw-cloud-files --source "$SOURCE_ID" --state-dir "$STATE_DIR" "$@"; }
admin init
admin list
```

The parent directory must exist and its ancestors must protect the store against replacement by other accounts. The publisher creates the final directory with mode 0700. The source ID binds the store to one local node. Ordinary publication requires an unprivileged account. An unsupported filesystem or a kernel that cannot enforce confinement prevent publication.

Version 2 is offered only if the store lies in the profile's own directory `$HARW_ROOT/profiles/$PROFILE/session-host/remote/cloud-files-v1` of the Harw home that the gateway uses. If it lies elsewhere, or if the file keys cannot be used, the gateway logs a warning that Cloud Files offer reading only and keeps running with version 1. If the store itself cannot be opened, the gateway logs that Cloud Files are unavailable and runs without them.

Run only one gateway process on a store. A second one offers reading only over version 1 and cleans nothing up. This stays so until it is started again after the first one has ended.

## Explicit Owner access to /root

A root-operated gateway can opt into `/root` publication with the service environment `HARW_CLOUD_FILES_OWNER_ROOT=1`. Initialize and administer that store using `harw-cloud-files --owner-root --source "$SOURCE_ID" --state-dir "$STATE_DIR" …`. For example, `init` creates the empty policy and `share-device --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT" --confirm` explicitly grants Home to that selected device.

Every administration command for this store needs `--owner-root`, also `list`, `allow-write` and `revoke-write`.

The source accepts only devices whose authenticated registry role is currently Owner. The per-device grant, tenant and pinned key must also match. Demotion ends existing file access on the next bounded operation, including active download blocks. The private-path exclusions still apply. The Android client uses the existing gateway profile and Onion endpoint.

To let a selected Owner browse from Home up to `/`, publish the separate filesystem export with `--owner-root … share-filesystem --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT"`. This previews the scope and the recipient. Sharing gives reading only; see [Allow and withdraw writing](#allow-and-withdraw-writing). Add `--confirm` to grant it and restart the listener after the first filesystem export is created. Subsequent grant changes use the same revocation rules as other exports. Android shows the absolute paths advertised by the Owner publisher.

## Preview, publish and revoke

Use the source's device registry to select the tenant, enrolled device ID and full pinned public-key fingerprint.

```sh
harw --json device list
```

Use the same active device row's `tenant`, `device` and `cloud_files_fingerprint` fields. The full fingerprint is the 64 hex digits of the BLAKE3 digest of the 1952-byte raw ML-DSA-65 public key pinned for that row's node in `node-peers.conf`. The shorter `fingerprint` field is for display. A missing fingerprint or a revoked device cannot establish file access. After a key rotation the owner must approve the replacement fingerprint.

```sh
admin share-folder --path "$HOME/Documents" --label Documents \
  --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT"
```

The command previews the local scope and complete recipient set. Repeat it with `--confirm` to publish. Repeat `--recipient` for additional devices in that tenant. Confirming an existing export replaces its recipient set and expires previously issued selectors. A device that stays in the set with the same key keeps its writing right. A device that is left out loses reading and writing. Each folder keeps its own export ID. To publish the operating-system account's Home, preview `admin share-device --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT"`, inspect the scope and repeat with `--confirm`.

```sh
admin list
admin disable-home
admin revoke-grant --export "$EXPORT_ID" --tenant "$TENANT_ID" --device "$DEVICE_ID"
admin revoke-device --tenant "$TENANT_ID" --device "$DEVICE_ID"
admin revoke-export --export "$EXPORT_ID"
admin revoke-all
admin audit
```

`admin list` ends the line of each device with its right: `read`, `read, write`, `read, write while Owner` or `read, writing blocked`.

Disabling Home preserves independently published folders. Device, grant and export revocations take effect for outstanding tickets on the next chunk. Recipients can retain previously completed copies. The audit retains the latest 2048 source events with the time, action, device, tenant, export, result and relevant byte count. The result is `allow`, `deny` or `unknown`. Version 2 records writing rights, changes, trash, uploads, downloads, text reading and searches. It does not record search words or the listing of folders.

## Allow and withdraw writing

```sh
admin allow-write --export "$EXPORT_ID" --tenant "$TENANT_ID" \
  --recipient "$DEVICE_ID=$FULL_FINGERPRINT"
admin revoke-write --export "$EXPORT_ID" --tenant "$TENANT_ID" \
  --recipient "$DEVICE_ID=$FULL_FINGERPRINT"
```

Both commands only show a preview. Repeat them with `--confirm` to apply it. They take exactly one recipient per call. For `allow-write` the device must already be able to read this export with exactly this key. Otherwise share the export first.

**Writing to a home folder or to the whole filesystem is as strong as running commands there**, because programs and start files can be placed. A narrow folder limits this.

The right has no expiry, and nobody is asked again. It ends with `revoke-write`, with the read grant, with another device key and with the revocation of the device.

`revoke-write` leaves reading as it is. It blocks this device for this export, also after a later share or with a new key. No phone can lift the block. Only `allow-write` can.

There is a second way for a device whose current registry role is Owner. The app shows **Allow changes**, names the exports of this source that it covers, and asks for the PIN or biometrics of the phone. The host checks the Owner role itself on every operation. The PIN only protects against another person who holds the phone. A right given this way rests while the device is not Owner and works again when it is. Other devices, and devices blocked by `revoke-write`, see **How to allow** with the local command.

On a store with `--owner-root` only Owner devices have access, also with a right from `allow-write`. An assistant cannot give, ask for or widen any right.

## Change, delete and restore

A device with the writing right can create files and folders, edit text, rename, move inside one export, delete and restore. Creating, renaming, moving and restoring never overwrite anything.

- **Editing.** A change needs the version that was read. If the file changed meanwhile, nothing is written. The app then offers **Apply my change to the new version** or **Save as copy**. There is no way to overwrite anyway. Text can be edited directly if it is UTF-8 and at most 8 MiB. If more than 512 KiB must be sent to save it, the app uses a transfer.
- **Attributes.** An edit keeps owner, group, mode, ACL and extended attributes. If that is not possible, it is refused. Files with set-uid, set-gid, file capabilities or an integrity signature cannot be edited or replaced.
- **Refused places.** Nothing is changed in a folder that everybody may write to and that has no sticky bit. A folder that holds a private path or the root of an export cannot be renamed, moved or deleted.
- **Trash.** Deleted items lie in `.harw-trash/<id>/<name>` in the home of the publishing account, which is `/root` with `--owner-root`. For the filesystem export they lie in `/.harw-trash`. The directory has mode 0700. Items are removed after 30 days. The clean-up runs when the gateway starts and then every hour.
- **Permanent deletion.** If the trash cannot be used, for example because the item lies on another filesystem, the app asks separately before it deletes permanently. Deleting a folder also deletes entries that the device cannot see. The app shows their number first.
- **Unknown outcome.** After a lost answer the app says that the change may already have been made. **Check again** asks for the same change and does not make it twice. If the host itself cannot tell, look at what is there now before you do anything else.

One limit remains: a local program on the host can still write between the last check and the final rename.

## Upload, download and copy

A file can have up to 64 GiB, and a folder up to 10,000 entries and 64 levels. Files travel in sealed parts. The digest of the whole file is checked before the file is put in its place. Up to four files per host run at once. If a name is taken, the app keeps both files and calls the new one `name (2).ext`.

**Copy to another device** passes the sealed parts from one host to the other without storing them on the phone. The phone must stay running and connected to both. The target host needs the writing right.

**Resume.**

- Finished parts stay, and only missing parts are sent. If the source of a download or copy changes before the end, its parts are dropped and the file has to be started again.
- Unfinished uploads stay on the host until they were not used for 7 days, with at most 16 per device. Unfinished transfers on the phone also stay until 7 days without use.
- After 15 idle minutes or a gateway restart the host has forgotten the content key. The phone sends it again and continues the same transfer.
- Withdrawing the writing right stops a running upload and removes its parts. Losing only the Owner role stops it and keeps them.

**Space.**

- The host first collects an upload encrypted in `$STATE_DIR/uploads/`. If that directory and the target share a filesystem, an upload needs about twice its size for a while.
- The host always keeps the smaller of 1 GiB and 5 % of the filesystem free.
- The filesystem of `$STATE_DIR` must support space reservation (`fallocate`). Otherwise the host refuses uploads.
- The phone first seals an upload into its private storage. It also collects a download there before it writes the file to its destination. Both need that much additional space on the phone.

**On the phone.** **Transfers** shows the progress and offers **Pause**, **Continue** and **Cancel**. Transfers go on when you leave the screen: as a user-initiated data transfer job on Android 14 or later, and with a foreground service on older versions. **Only over Wi-Fi** is off by default. When it is on, transfers pause on mobile data and other metered networks. **Unlock to continue** means that the keys on the phone are locked. **Forget source** deletes the transfers with that source, unless another setup in the app still has it saved. Removing the setup deletes all transfers and their keys.

**Limits on the phone.**

- In a chosen folder, a download has a temporary name `harw-….part` until it is complete.
- Some storage providers cannot rename. The file then has its final name from the start. If the app is killed in the middle, the incomplete file stays visible under that name and is not overwritten later.
- A single document chosen in the system picker is written in place. After a failure or a cancel it can stay behind empty. If the app is killed while it writes, the document stays incomplete until the transfer continues. If you cancel instead, a document that already had content before the download stays incomplete.

## Effective filesystem scope and quotas

The Linux account database determines Home. Explicit folders must lie within that account's Home and on its approved mount. The source recognizes local ext, XFS, Btrfs, tmpfs and overlayfs when directory birth times and strict kernel lookups are available. It binds approved roots to the directory identity at publication and rechecks them on access. Changing a root through replacement requires publishing it again.

Hidden directories, configured Harw/XDG private trees, credential names and private-key formats are excluded across all exports, for reading and for writing. Folders whose name starts with a dot are never served. The hidden-files preference can reveal hidden document files after these checks. Symlinks, bind mounts, submounts, hard-linked files and special files are excluded. A user's ordinary document can itself contain sensitive material. A narrow folder limits what a recipient can browse. If version 2 leaves out names in a list or search for safety, the app says **Some names are not shown for safety.** and does not name them.

Both versions allow 128 exports per source and 64 grants per export, and neither lists a folder with more than 4096 entries. The other limits in this paragraph apply to version 1. A page has 64 results. Up to 16 connections can hold listing references on one source. Files may be up to 256 MiB. Requests transfer at most 64 KiB per chunk, with two tickets per connection and 16 across the source. Each chunk rechecks authority, identity and file revision, and the final chunk includes SHA-256 of the complete stream. Directory cursors and entry references expire after 15 minutes. Tickets expire after two hours or two minutes idle.

Version 2 lists pages of 256 entries and transfers files up to 64 GiB. A device can have up to four Files connections to one gateway.

**Search** looks for **Names** or **Contents** below the open folder and ignores upper and lower case.

- One search ends after 10 seconds, 200,000 entries, 256 MiB of read data or 200 matches.
- Contents of binary files and of files over 8 MiB are not searched. Each file shows only its first matching line.
- Names that start with a dot are not searched at all.
- A search that reached a limit or left out a large file is shown as incomplete. This does not mean that nothing else exists.
- Two searches run at a time per source, and one per device.

## Browse from Android

Open **Cloud Files** in the Cloud window. **Devices** groups the available exports by source. **Shared folders** shows each folder together with its source. To browse another Linux node, open **Manage sources → Add source profile** and select its public Harw profile. The phone must be enrolled and granted access on that source. Each source profile needs its own verified Onion address.

Tap a file to open the verified download in a viewer, or choose **Save as…** to select a destination. The viewer receives temporary read access. A saved copy remains with the recipient after a grant is revoked.

With the writing right, **Add** offers **New file**, **New folder**, **Upload files** and **Upload a folder**. The actions of an entry include **Edit**, **Rename**, **Move**, **Copy to another device**, **Download** and **Delete**. The menu of the folder leads to the **Trash**. The icons at the top open **Search** and **Transfers**.

If a folder can only be read, the app says why: Harw on that device needs an update, changes are not allowed for this phone, or the keys on this phone cannot be opened at the moment.

## Commands

Commands through the sealed connection use the grants of the [operator command service](../harw-terminal/README.md#human-operator-command-service). A file right never includes them. Without that service the host offers no commands, and files keep working.

- A fixed command runs exactly as its profile says. A free command line needs a [shell expression profile](../harw-terminal/README.md#shell-expression-profiles) with its own grant and a human Owner. It can have up to 4096 bytes.
- A command runs for at most 30 seconds. At most 64 KiB are kept from each output stream.
- If the Files connection ends, the host stops the command. The output can be read only over the connection that started it.
- The receipt is stored before anything is sent, and a command is started at most once. After a lost answer only its state is asked. If the state is unknown, check on the host what happened. The command is never repeated automatically.

## Assistant

**On the phone.** Open **Personal UIA on this device** and set **Assistant works on my hosts** to **Off**, **Read** or **Read and change**. **Off** is the default and also applies when the setting cannot be read. The choice applies to the assistant that runs on this device, for all hosts that are set up on the phone. Lowering it acts at once. Tools that change something appear in new chats.

The assistant uses the right that each host gave this phone. In the asking and the automatic approval mode, commands and permanent deletion always ask. Other changes and copies ask too, unless one of your permission rules allows them. With full access only a free command line still asks: a person must confirm it in every mode.

**On a computer.** A local chat gets the same tools when a pinned Onion host is enrolled there. The build needs the feature `onion-files-client`, which `onion` includes. The assistant uses the right that each host gave this computer. There is no separate switch, and a free command line is refused there because no window can confirm it.

With the model of a provider, the names and contents that the assistant reads go to that provider.

## What is protected against whom

| Route or place | Cannot read | Can still see |
|---|---|---|
| Direct Onion connection (the only Files route today) | Network and relays | Traffic volume and times |
| A forwarder or gateway in between (not offered today) | Names, contents, keys, edits, commands | Sizes, times, device identities |
| Unfinished parts on phone or host | Contents: anyone who copies the storage without the keys. The host never stores an upload's content key | Sizes, counts, kinds, states and times; on the host also the target path |
| The two end hosts and root on them | Not protected | Everything they process |
| An assistant running on a gateway | Not protected against that gateway: it is an end of the transfer and holds the content key | What the assistant reads and sends; its model provider sees that content too |
| Interactive terminal | Network and relays, through the direct Onion connection | Not part of this seal |

On the phone the Android Keystore wraps the keys. On a computer they lie in a file with mode 0600 beside the transfers, so a copy of the whole directory includes them. Finished files lie unencrypted at their destination.

One limit concerns a future forwarder: somebody who recorded traffic there and later steals the receiving key of the host could open those recorded visits. The direct Onion route does not have this weakness.

## Key files and backup

- **Gateway:** `$STATE_DIR/file-keys.v1`, mode 0600. The gateway creates it at the first start that offers version 2 and reads it only at its start.
- **Computer that uses other hosts:** `$HARW_ROOT/profiles/$PROFILE/session-host/remote/host-files/keys.v1`, mode 0600, created at the first use.
- **Phone:** the Android Keystore and private storage that is excluded from backup. There is nothing to back up. A new phone needs its own enrolment and grants.

A key file that is damaged, linked or readable by others is never replaced or repaired automatically. The gateway then offers reading only. Restore the file or its mode, or move it away, and then restart the gateway. If the file was moved away, that start creates a new one. The same rule applies to `keys.v1`, and the assistant's tools for other hosts and `harw command` do not work until it is usable again.

If file keys are lost, no file on a host is lost and no right changes. Other devices accept the new keys of a host only over the direct, pinned Onion connection. Unfinished transfers whose keys are gone must be started again. Moving `keys.v1` away also makes the stored transfers and command records under `host-files` unreadable, so do it only if the file cannot be restored.

These files are secrets. A backup is optional and must be protected as well as the original. The database `$STATE_DIR/harw-cloud-files.sqlite3` holds grants and writing rights. Restoring an older copy also brings back rights that were withdrawn since then, so check `admin list` afterwards.

## Older versions and rollback

- An old app with a new gateway reads over version 1 as before. A new app with an old gateway also only reads, with files up to 256 MiB, and says that Harw on that device needs an update.
- An older gateway or `harw-cloud-files` binary on the same store ignores the new tables and offers reading only. If it changes the shares of an export, writing to that export must be allowed again afterwards.
- The trash stays on disk. An old version neither shows nor empties it. To restore an item by hand, work as the publishing account, look into `.harw-trash/<id>/` and move `<name>` to a free place. The original path is stored only in the database.
- What unfinished work left behind, such as `uploads/` and hidden `.harw-new-…` files, is cleaned up only by a new version.
- Before you go back to an older gateway with commands, read the note at the end of [Shell expression profiles](../harw-terminal/README.md#shell-expression-profiles).

## Isolated CLI smoke

On Linux with bubblewrap and user namespaces, run the following from the repository root. The script uses a network-isolated namespace with a generated passwd record, an empty temporary account home, a synthetic device and a short document. It exercises dry-run previews, explicit grants and revocation.

```sh
cargo build -p harw-cloud-files --bin harw-cloud-files
harw-cloud-files/tests/admin-smoke.sh "${CARGO_TARGET_DIR:-target}/debug/harw-cloud-files"
```
