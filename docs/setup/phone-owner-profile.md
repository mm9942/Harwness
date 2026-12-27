# Owner host access for the gateway-mobile phone

This procedure applies to Owner phones in tenant `mobile` on the existing `gateway-mobile` Onion listener, shown here as `<phone-device-id>`. The `owner-root` terminal opens an interactive Bash under UID 0 with `/root` as its starting directory. This is host-wide administration. The `owner-root` command profile advertises the exact `/usr/bin/id` argv and `/root` cwd. The phone must confirm the operation with a client that displays these details. Terminal and command grants are independent, and both require the current human Owner, exact enrolled device and node, full key pin, unexpired grant and named profile.

The two root launchers use separate sockets and journals. Their execution cgroups sit below a shared systemd custody service that stays up across routine launcher restarts. The custody service requests unrestricted memory and task counts for the Owner operations. Any higher-level host limits still apply. A local systemd drop-in on `harw-owner-execution-cgroups.service` is the place to set explicit limits for both Owner profiles. Drain active operations before changing or stopping the custody service. Keep the custody root and journals for unresolved operations in the current boot. Host profile cleanup only owns its recorded cgroup and launcher metadata. `/root` is outside cleanup, and completed host effects can survive cancellation or rollback.

The unprivileged `harw-dod-owner` has its own UID and `harw-dod-readers` membership. It reads Sentinel's protected exports and writes private state under `/var/lib/harw-dod-watch/owner`. The gateway and dispatcher authenticate their private Unix peers. The durable decision directory and its lock stay in place across restarts. The daemon starts in `notify` mode and can show an empty inbox. A live answer requires an actual ticket and phone roundtrip. Test answer and recovery behavior on the isolated triage fixture. Warden and model approvals remain outside the scope of this rollout.

## Review the existing host and candidate artifacts

1. Confirm the root user `harw-gateway.service` still runs `/root/.local/bin/harw gateway` with `/root/.harw` and the `default` profile. The profile's registry is `/root/.harw/profiles/default/session-host/remote/node-devices.conf`. Confirm the gateway has no terminal or operator-command service selectors and that `owner-dod.conf` loads the existing read grant. The provisioner adds one late user drop-in without changing the existing unit, profile or Onion keys.
2. Confirm system `harw-sentinel.service` still executes `/usr/local/libexec/harw-dod/harw-sentinel` and writes `/var/lib/harw-dod/export/findings.jsonl`. The matching producer writes sibling `health.json` with the current `--findings-export` flag. Keep the existing arguments, exports, instrumentation and disabled Warden.
3. Verify focused server tests and client compatibility. Use the reviewed source revision and build settings for the current gateway features including terminal, operator command and DoD Onion ingress. Stage the matching Sentinel and `harw-dod-owner` plus the two launchers and `harw-job-exec`. The six executable basenames appear in the manifest example below. Keep the build source revision and verification results alongside the recorded hashes.
4. Put the candidate executables in a protected root-owned directory, each as a regular single-link file with mode `0555`. Put the reviewed hash manifest in that directory. All components of the path must be root-owned and protected against nonroot writes. Use the full 40-digit Git revision and lowercase SHA-256 digests.

```json
{
  "source_revision": "<40 lowercase hex digits>",
  "sha256": {
    "harw": "<64 lowercase hex digits>",
    "harw-sentinel": "<64 lowercase hex digits>",
    "harw-terminal-launcher": "<64 lowercase hex digits>",
    "harw-operator-command-launcher": "<64 lowercase hex digits>",
    "harw-job-exec": "<64 lowercase hex digits>",
    "harw-dod-owner": "<64 lowercase hex digits>"
  }
}
```

If the matching Sentinel was verified and installed from an earlier source revision, include its full revision in the optional `sentinel_source_revision` field and stage the recorded binary. The preview lists only executable paths whose current bytes differ from the manifest.

## Prepare and install

From the reviewed checkout, use explicit grant expiry and increasing revision values. The default prepare operation reads the live installed CLI's device-list JSON and the protected pin file, verifies the candidate digests and prints the files it would install. Directory identities and the DoD owner UID appear as `null` in the preview and resolve from the provisioned paths and account at install. The tool refuses malformed registry rows or malformed and duplicate-node pin rows because the gateway refuses those policies. It also refuses unknown, ambiguous, revoked or non-Owner phone identities for every requested `--device`, checks that the phone key is unique to its node, and uses the CLI's full `cloud_files_fingerprint`.

```sh
owner_manifest=/root/harw-verification/owner-profile-candidates/provenance.json
owner_grant_revision=$(date -u +%s)
owner_grant_expires=$(date -u -d '+30 days' +%s)
python3 -B scripts/provision-owner-profile.py --prepare \
  --manifest "$owner_manifest" --revision "$owner_grant_revision" --expires "$owner_grant_expires" \
  --device PHONE_DEVICE_ID
```

The provisioner and `scripts/verify-owner-host.py` read build inputs under `/root` by default. Use `--input-root /absolute/protected/tree` when the reviewed build is staged elsewhere. The manifest and all binary inputs must be inside that tree. Its directories and ancestors must be root-owned and protected from group or other writes. Symlinks in input paths are rejected. The verifier's `--evidence-dir` selects the separate location for test output.

Set terminal limits with a repeatable `--terminal-limit NAME=VALUE` on both `--prepare` and `--apply`. Installed limits are kept on later runs, and `NAME=default` removes one. `harw-terminal/README.md` lists the names and bounds.

`--device NAME` is required on `--prepare`, `--apply` and `--check-identity`, and repeatable. A name takes 1 to 256 characters from letters, digits, `.`, `_`, `:` and `-`. Give each name once, and at most 128 names. A grant policy that would exceed the gateway read limit is also refused. Every named device must pass the same identity and peer pin checks: an exact active mobile Owner, with device and node id both equal to `NAME` and its own key. A run without `--device` is refused. Name every device that should keep access on every run, on both `--prepare` and `--apply`.

Each device gets its own terminal and command grants with the same revision and expiry. The gateway accepts one security-watch device, which holds both the read and the answer grant. The watch stays on the device that already has it, whatever the order of the names. Otherwise the first `--device` gets it. `--apply` prints the devices installed without it.

```sh
python3 -B scripts/provision-owner-profile.py --prepare \
  --manifest "$owner_manifest" --revision "$owner_grant_revision" --expires "$owner_grant_expires" \
  --device PHONE_DEVICE_ID --device SECOND_DEVICE_ID
```

The preview's `owner_devices` shows `dod_watch`, `stay`, `added`, `would_be_removed` and `without_dod_watch`. Installed grants count even when expired. `--apply` refuses to remove a granted device unless each one is named with `--confirm-remove NAME` (repeatable). Naming a device that stays or has no installed grant is refused. If the removed device held the security watch and no remaining one has it, the watch moves to the first `--device`. `--prepare` accepts the same option and marks those rows `confirmed`.

```sh
python3 -B scripts/provision-owner-profile.py --apply \
  --manifest "$owner_manifest" --revision "$owner_grant_revision" --expires "$owner_grant_expires" \
  --device PHONE_DEVICE_ID --confirm-remove SECOND_DEVICE_ID
```

A malformed installed grant file or `gateway.env` is refused rather than treated as empty. Neither option applies to `--rollback` or `--dod-handoff`. A removal, like any install, is followed by the steps in [Activate and verify](#activate-and-verify).

Use the protected preview and the verified integrated client/server artifacts before the next step. Start with an inactive Owner profile or drain operations before updating an existing deployment. Provision the dedicated account with the checked-in definition and apply the reviewed installation.

```sh
systemd-sysusers "$(pwd)/deploy/owner-profile/harw-dod-owner.sysusers.conf"
python3 -B scripts/provision-owner-profile.py --apply \
  --manifest "$owner_manifest" --revision "$owner_grant_revision" --expires "$owner_grant_expires" \
  --device PHONE_DEVICE_ID
```

`--apply` re-checks live identity, creates protected state directories where needed, installs content-verified binaries under `/usr/local/lib/harw-owner-profile`, and replaces the known executable files whose bytes differ. It saves prior executables and touched configuration files under the printed rollback receipt. Existing read-grant configuration, journals, decision lock, registry, peer pins, keys and telemetry stay in place. The command installs files only. It also performs file rollback if publication fails after saving the receipt. Keep the receipt and its directory for service-level rollback.

## Hand over existing DodWatch state (optional)

This step is only for keeping the history of the gateway's local dispatcher in `/root/.harw/dod/watch-v1`. Run it after `--apply`, because the installed release must match the manifest, and before `harw-dod-owner.service` has ever started. Add the same `--input-root` as for `--apply` if you used one.

```sh
systemctl --user stop harw-gateway.service
systemctl stop harw-dod-owner.service
python3 -B scripts/provision-owner-profile.py --dod-handoff --manifest "$owner_manifest"
```

The first call is a preview. It reports counts and a digest and publishes no state, although it may create the empty installed owner directory and its lock. Review the report, then pass its digest in place of `DIGEST`. This second call publishes only the handoff that the digest describes. A changed source gives another digest and is refused.

```sh
python3 -B scripts/provision-owner-profile.py --dod-handoff --manifest "$owner_manifest" \
  --confirm-digest DIGEST
```

Only then continue with [Activate and verify](#activate-and-verify), which starts the daemon for the first time. A daemon that already has its own state is refused with `installed DoD owner already has its own state`, and that state is never replaced. A staged answer is refused, as is a source that cannot be bound to the installed Sentinel export.

The source stays in place. Its `state.v1` is unchanged and a `handed-over.v1` mark is added, so a gateway that knows the mark refuses to claim the source again. A profile file rollback keeps the mark, but a restored gateway executable from before the handoff support does not check it. The handoff always records a coverage gap. Attempts in flight are closed as failed and never run again. Verdict records are not moved. The report history (`history.v1`) is not moved either; the installed owner fills its own from the retained Sentinel export.

If a confirmed run is interrupted or reports an unknown outcome, run the same command again before starting either service. Once either owner has gone on, the rerun can be refused and the source then stays unmarked.

## Activate and verify

```sh
systemd-analyze verify /etc/systemd/system/harw-owner-execution-cgroups.service \
  /etc/systemd/system/harw-owner-terminal.service /etc/systemd/system/harw-owner-commands.service \
  /etc/systemd/system/harw-dod-owner.service
systemctl daemon-reload
systemctl --user daemon-reload
```

Run `systemctl restart harw-sentinel.service` if the installation replaced its binary. Check that the verified producer writes a fresh health report and retains the existing finding export. Verify the state directory is `0710`, export directory is `2750` and export files are `0640`, owned by `harw-sentinel:harw-dod-readers`. Confirm the dedicated Owner account can read both exports. A schema v4 finding with an instance, sequence and `dispatch` attribution requires a matching real event with a complete trigger set. Older records and missing sensor coverage are expected to remain visible. Record actual freshness, source and sensor coverage including any persisting BPF and netlink problems. If startup fails, use the receipt to restore the executable and configuration.

```sh
systemctl start harw-owner-terminal.service harw-owner-commands.service harw-dod-owner.service
systemctl is-active --quiet harw-owner-execution-cgroups.service &&
  systemctl is-active --quiet harw-owner-terminal.service &&
  systemctl is-active --quiet harw-owner-commands.service &&
  systemctl is-active --quiet harw-dod-owner.service &&
  test -S /run/harw-owner-terminal/launcher.sock &&
  test -S /run/harw-owner-commands/launcher.sock &&
  test -S /run/harw-dod-owner/owner.sock &&
  systemctl --user restart harw-gateway.service
```

The system and user managers are separate, so start and check the system services before restarting the gateway. Verify the unchanged pinned Onion route and real ready profiles with the matching client. Check the fixed command emits the UID 0 identity. Open an authenticated Owner PTY and run `id`, `pwd` and a bounded file roundtrip under a fresh disposable directory in `/root`. Verify the negative device and agent cases and that existing isolated usage remains independent. Check current DoD observation, inbox and coverage with the phone. Record successful phone actions separately from server checks. Verify Warden remains inactive. After these checks, enable the new system services for boot.

```sh
systemctl enable harw-owner-terminal.service harw-owner-commands.service harw-dod-owner.service
```

## Rollback

Record live and unresolved execution and DoD operations. Close the active Owner transports before stopping launchers and leave the custody anchor available until exact operations have been reconciled. Preserve private state directories and unresolved receipts. If the new system services were enabled, disable them before restoring files.

```sh
systemctl --user stop harw-gateway.service
systemctl stop harw-owner-terminal.service harw-owner-commands.service harw-dod-owner.service
systemctl stop harw-sentinel.service
python3 -B scripts/provision-owner-profile.py --rollback /absolute/path/to/receipt.json
systemctl daemon-reload
systemctl --user daemon-reload
systemctl start harw-sentinel.service
systemctl --user start harw-gateway.service
```

The receipt verifies current content before restoring prior files or removing the deployment's newly installed files. An independent change is reported for manual reconciliation. The protected release directory, DoD account, evidence, decision lock and all execution and DoD state remain available. Stop the custody anchor after its dedicated leaves have been reconciled. Retain the rollout evidence, including the actual health limitations and the phone roundtrips that were verified.
