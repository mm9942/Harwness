# Update service

> Status: implemented in source · Last reviewed: 2026-12-22

`mobile/update-service/updsrv.py` serves the updates of the Android app and
of the CLI from one data directory. It only reads that directory. The app is
published with `mobile/scripts/publish-update`, the CLI with
`scripts/publish-cli-update`.

## Routes

| Route | Answer |
| --- | --- |
| `/v1/latest`, `/v1/events`, `/apk/<file>` | App manifest, event stream and download |
| `/v1/cli/latest?channel=stable\|beta` | CLI manifest; without `channel` it is `stable` |
| `/cli/<file>` | CLI release archive |
| `/healthz` | Liveness |

`GET /v1/cli/latest?channel=beta` returns:

```json
{
  "schema": 1,
  "channel": "beta",
  "version": "0.12.0-beta.1",
  "tag": "v0.12.0-beta.1",
  "publishedAt": 1797897600,
  "notes": "What changed",
  "artifacts": [
    {
      "target": "x86_64-unknown-linux-gnu",
      "url": "https://updates.invalid/cli/harw-v0.12.0-beta.1-x86_64-unknown-linux-gnu.tar.gz",
      "sha256": "<64 lowercase hex digits>",
      "size": 73400320
    }
  ]
}
```

`publishedAt` is in Unix seconds and `size` is the archive size in bytes. An
unknown or repeated channel answers 400, a channel without a release 404.
Only regular files with a release archive name are served below `/cli/`.
There is no directory listing.

## Settings

| Variable | Used by | Default |
| --- | --- | --- |
| `HARW_UPD_ROOT` | service, publishers | `~/harw-updates` |
| `HARW_UPD_BASE` | publishers | `https://upd.harw.dev` |
| `HARW_UPD_LISTEN` | service | `127.0.0.1:7451` |

The CLI part of the data directory:

```text
cli/                       release archives
cli-latest.json            stable manifest
cli-latest-beta.json       beta manifest
cli-previous.json          earlier stable releases (not served)
cli-previous-beta.json     earlier beta releases (not served)
.publish.lock              lock shared with the app publisher
```

## Publish a CLI release

Run the publisher on the host and as the user that owns the data directory.

1. Set the workspace version in `Cargo.toml` to the version being released,
   including a prerelease suffix such as `-beta.1`. `harw` reports this
   version, so it must match the tag.
2. Build each target into the same `DIST`:

   ```sh
   make release RELEASE_TARGET=x86_64-unknown-linux-gnu
   make release RELEASE_TARGET=aarch64-unknown-linux-gnu
   ```

3. Publish what was built and tested:

   ```sh
   make publish-cli-update NOTES="What changed"
   make publish-cli-update CHANNEL=stable NOTES="What changed"
   ```

   The default channel is `beta`. `stable` accepts only `X.Y.Z`. The target
   builds nothing and uses no network.

Publish all targets of a version together: the same version cannot be
published twice on a channel. The same archives can go to `beta` first and
to `stable` later.

Before anything becomes visible, the publisher checks every archive of the
tag: name and target, checksum in `SHA256SUMS`, 512 MiB limit packed and
unpacked, only plain files and directories, the complete Linux product
layout, and that `harw` contains the version text. The version must be newer
than the live one of that channel. One broken archive stops the whole
publication. Other tags, the source archive and the
`harw-linux-agent-channels` archives in `DIST` are ignored.

Each channel keeps its last three versions. Older archives are deleted after
a successful publication unless the other channel still uses them.

## After an interruption

The manifest is replaced last, so an interrupted run leaves the previous
release live. Run the same command again. If the publisher reports that a
name already exists with different bytes, release a new version number. A
published archive is never overwritten. If it reports that the update is
published but its durability is unconfirmed, check the disk and the manifest
instead of publishing again.

## Trust

The checksums prove that a download arrived intact. They do not prove who
built it: there is no signature, and manifest and archive come from the same
service. Trust rests on HTTPS and on the host that publishes.

## Update the service itself

A running service uses its installed copy of `updsrv.py`. Install the new
file and restart its unit to get the CLI routes. A reverse proxy in front of
it must also pass `/v1/cli/` and `/cli/`.
