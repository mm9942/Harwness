# Cloud Files on a Linux source

Cloud Files gives each explicitly selected, enrolled device read-only access to individual exports over the authenticated Onion session. A freshly initialized source exposes an empty catalog. Device administration and publication run locally as the same unprivileged OS account as the listener.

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

## Explicit Owner access to /root

A root-operated gateway can opt into `/root` publication with the service environment `HARW_CLOUD_FILES_OWNER_ROOT=1`. Initialize and administer that store using `harw-cloud-files --owner-root --source "$SOURCE_ID" --state-dir "$STATE_DIR" …`. For example, `init` creates the empty policy and `share-device --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT" --confirm` explicitly grants Home to that selected device.

The source accepts only devices whose authenticated registry role is currently Owner. The per-device grant, tenant and pinned key must also match. Demotion ends existing file access on the next bounded operation, including active download blocks. The private-path exclusions still apply. The Android client uses the existing gateway profile and Onion endpoint.

To let a selected Owner browse from Home up to `/`, publish the separate filesystem export with `--owner-root … share-filesystem --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT"`. This previews the read-only scope and recipient. Add `--confirm` to grant it and restart the listener after the first filesystem export is created. Subsequent grant changes use the same revocation rules as other exports. Android shows the absolute paths advertised by the Owner publisher.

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

The command previews the local scope and complete recipient set. Repeat it with `--confirm` to publish. Repeat `--recipient` for additional devices in that tenant. Confirming an existing export replaces its recipient set and expires previously issued selectors. Each folder keeps its own export ID. To publish the operating-system account's Home, preview `admin share-device --tenant "$TENANT_ID" --recipient "$DEVICE_ID=$FULL_FINGERPRINT"`, inspect the scope and repeat with `--confirm`.

```sh
admin list
admin disable-home
admin revoke-grant --export "$EXPORT_ID" --tenant "$TENANT_ID" --device "$DEVICE_ID"
admin revoke-device --tenant "$TENANT_ID" --device "$DEVICE_ID"
admin revoke-export --export "$EXPORT_ID"
admin revoke-all
admin audit
```

Disabling Home preserves independently published folders. Device, grant and export revocations take effect for outstanding tickets on the next chunk. Recipients can retain previously completed copies. The audit retains the latest 2048 source events with the action, device, tenant, export, decision and relevant byte count.

## Effective filesystem scope and quotas

The Linux account database determines Home. Explicit folders must lie within that account's Home and on its approved mount. The source recognizes local ext, XFS, Btrfs, tmpfs and overlayfs when directory birth times and strict kernel lookups are available. It binds approved roots to the directory identity at publication and rechecks them on access. Changing a root through replacement requires publishing it again.

Hidden directories, configured Harw/XDG private trees, credential names and private-key formats are excluded across all exports. The hidden-files preference can reveal hidden document files after these checks. Symlinks, bind mounts, submounts, hard-linked files and special files are excluded. A user's ordinary document can itself contain sensitive material. A narrow folder limits what a recipient can browse.

The limits are 128 exports per source, 64 grants per export, 4096 visited directory entries and 64 results per page. Up to 16 connections can hold listing references on one source. Files may be up to 256 MiB. Requests transfer at most 64 KiB per chunk, with two tickets per connection and 16 across the source. Each chunk rechecks authority, identity and file revision, and the final chunk includes SHA-256 of the complete stream. Directory cursors and entry references expire after 15 minutes. Tickets expire after two hours or two minutes idle.

## Browse from Android

Open **Cloud Files** in the Cloud window. **Devices** groups the available exports by source. **Shared folders** shows each folder together with its source. To browse another Linux node, open **Manage sources → Add source profile** and select its public Harw profile. The phone must be enrolled and granted access on that source. Each source profile needs its own verified Onion address.

Tap a file to open the verified download in a viewer, or choose **Save as…** to select a destination. The viewer receives temporary read access. A saved copy remains with the recipient after a grant is revoked.

## Isolated CLI smoke

On Linux with bubblewrap and user namespaces, run the following from the repository root. The script uses a network-isolated namespace with a generated passwd record, an empty temporary account home, a synthetic device and a short document. It exercises dry-run previews, explicit grants and revocation.

```sh
cargo build -p harw-cloud-files --bin harw-cloud-files
harw-cloud-files/tests/admin-smoke.sh "${CARGO_TARGET_DIR:-target}/debug/harw-cloud-files"
```
