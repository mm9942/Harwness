# Filesystem metadata in a disposable Linux VM

**Design and verification plan. Independent acceptance is pending.**
The installed filesystem probe stays disabled. The systemd units retain
their existing restrictions and Sentinel continues to export filesystem
coverage as `unsupported`. A successful guest run cannot change that status.

## Security boundary

[F1](../100-dod-ai-integration/OPEN-FINDINGS.md) identified readable
file descriptors in write events from the former privileged fanotify source.
Even a probe that used the descriptor only to obtain a path could read
the file if compromised. That source stays unavailable.

The VM mode uses unprivileged `rustix` inotify. The probe reads the
inotify queue. Its watch identifiers name directories and convey no
descriptor for a monitored file. The probe never opens a child to resolve
a name, read bytes or compute a digest. Landlock must grant no file reads
under the watched roots. Seccomp restricts the collection loop after setup.
Failure to establish either restriction must stop collection.

Only a direct child's `CLOSE_WRITE` can produce `FileWrite { path }` with
`actor: None`. A process closed a writable handle. This observation establishes
neither a content change nor the writer's identity. Names can themselves
be sensitive. Use synthetic paths only. Nested writes, files renamed into
place and changes outside the selected directories can go unseen. Inotify
may coalesce events. This experiment provides no recursive or mount-wide
fanotify coverage.

## Guest setup

Use an isolated, disposable Linux guest with only loopback, guest-local
mounts and no host bridge. Set each kernel argument below exactly once.
Omit the installed, gateway, analysis and terminal markers, including
`harw_pr180_installed`.

```text
harw_pr180_disposable=1 harw_pr180_suite=fs harw_pr180_fs=1
```

For a separate CLI exercise, give the probe a dedicated non-root identity
with no capabilities. A root-run guest fixture must listen on the exact
Unix `SOCK_SEQPACKET` path below. The socket must have one link, root
ownership, mode `0660` and a dedicated non-root group for the probe.
Keep `/run` and `/run/harw` root-owned without group or public write
permission. The probe checks the peer UID and endpoint identity before
sending. The example assumes a pre-existing synthetic guest directory.

```sh
harw-probe-fs --metadata-only --scope-root /srv/harw-fs-fixture \
  --sentinel-socket /run/harw/sentinel.sock
```

Supply one to 32 existing absolute directories with repeated
`--scope-root` arguments. Exclude `/` and paths with symlink components.
Keep the sensor ID `fsmon-0`. The mode has no default watch list and
rejects `--config`, `--home-root`, `--home-entry` and `--proc-root`.
Do not grant the probe root, `CAP_SYS_ADMIN` or read access to a
protected file to make a watch work.

The [reader](../../../harw-dod/crates/harw-probe-fs/src/metadata/reader.rs)
checks root identity before and after each bounded batch. Queue overflow,
watch loss, invalid names or changed roots invalidate the batch. The probe
attempts to send `SensorDegraded` and exits with an error. A failed socket
send also terminates collection, so degradation may never reach Sentinel.

## Evidence required

Use the sealed `guest.py` suite `fs`. Its guest-only test command is

```sh
/opt/harw-pr180/artifacts/probe-fs \
  metadata::vm::disposable_root_write_is_metadata_only \
  --ignored --exact --test-threads=1 --show-output --color never
```

1. The root fixture prepares an ephemeral `0750` directory with owner root
   and group `63180` under `/run`, a root-owned `0600` target and a `0644`
   control file. Before confinement
   the child running as `63180:63180` with no supplementary groups must
   fail to read the target and succeed in reading the control.
2. After installing the watch and entering the probe sandbox, the child
   must fail to open **both** files for reading. The control distinguishes
   sandbox enforcement from ordinary file permissions.
3. Root writes and closes the synthetic target. Require exactly one
   matching event with no actor or content. Check the child's descriptors
   before and after the production reader. Neither snapshot may contain
   the target.
4. Require exit zero, one successful result for that exact test, one
   `HARW_PR180_FS_METADATA_ONLY_OK` marker and a summary of one passed,
   zero failed and zero ignored. Preserve the `fs_fixture` receipt for
   case `F1` alongside the exact revision, guest kernel and exit status.

The second [guest check](../../../harw-dod/crates/harw-probe-fs/tests/metadata_check.py)
uses the production binary, a private socket and another synthetic root
write. It requires the ordinary invocation to refuse, a single unattributed
file-write event, a degradation event after directory replacement and a
failed exit. Require the exact `HARW_PR180_FS_PROGRAM_OK` marker.

Include missing guest
markers, invalid or excess roots, conflicting configuration, a nested
write, queue overflow, watch loss and a broken receiver. Record lost
coverage as degradation or failure. Silence alone establishes no coverage.
Broader deployment requires a separate [D1 review](01-dod.md).
