# Logs and disk limits

> Status: implemented · Last reviewed: 2026-12-22

What harw logs, where it goes, how much disk it may use, and how to change
that. The last section limits syslog and journald on the host.

## What harw writes

Paths are relative to the harw home (`~/.harw`, or `HARW_HOME`).

| Path | Content | Limit |
|---|---|---|
| `telemetry/` | metrics as JSON lines, with a checksum file per rotated file | 8 MiB per file, at most 20 rotated files, 256 MiB for the whole directory including the active file and the checksums |
| `logs/tui.log*` | log of the interactive UI | rotated at 10 MiB; 64 MiB or 5 files in total |
| `logs/harw-gateway.log` | output of a gateway that runs without systemd or launchd | shortened at 8 MiB, 3 older generations |
| `logs/work-driver.log` | errors of background work drivers | shortened at 8 MiB, 3 older generations |
| `input_history` | the prompts you typed | shortened to the newest 1000 entries when the UI starts; the limit counts entries, not bytes |
| journal | output of the services `harw-serve` and `harw-gateway` under systemd, and of the embedded transport, owner-profile, isolated-launcher and website units | 500 lines per 30 seconds and service, then the host limits below |
| journal | output of the DoD and infrastructure services | 300 lines per 10 minutes and service, see [DoD](dod.md) |

`harw-gateway.log` and `work-driver.log` are checked every 30 seconds by a
running gateway, and `harw-gateway.log` also when a detached gateway starts.
Both are also checked when the interactive chat starts with background work
drivers enabled, and before each worker launch from it. An older generation
(`.1` is the newest) normally holds up to 16 MiB. Between two checks a log can
be larger than 8 MiB.

The launchd agent on macOS writes no log file: launchd cannot rotate one.

## What happens at a limit

- **Telemetry:** the oldest rotated files go first. If the active file cannot
  be rotated, for example because the disk is full, new records are dropped
  and counted instead of appended; harw tries again after 30 seconds. If the
  gateway and the sentinel share one telemetry directory, it can exceed the
  total by about one file.
- **`harw-gateway.log`, `work-driver.log`:** the newest part is copied to `.1`
  and the log is emptied, because running processes keep it open. Lines
  written in that instant can be lost. The oldest generation is removed first
  to make room for the copy. If the disk is still too full, the log stays as
  it is and the gateway tries again at the next check.
- **Repeated warnings:** the gateway writes a warning or error once. The same
  message from the same place is then only counted and appears as
  `log.repeated` with the number of repetitions, at most once per hour while
  it goes on and once after it stops.
- **`input_history`:** the older entries are dropped and the newest stay. If
  another running harw is writing the file at that moment, it is shortened at
  the next start of the UI. If an older harw version is still running next to
  this one, an entry it writes at that very moment can be lost.
- **Files that are too large from an earlier version** are shortened after the
  start and keep their newest part. The start does not wait for it, except
  for the short copy of `harw-gateway.log` when a detached gateway starts.

## Change the limits

In `~/.harw/config.toml`:

```toml
[retention.telemetry_rotated]
max_bytes = 134217728   # whole telemetry directory: 128 MiB
max_files = 10          # rotated telemetry files
```

`enabled = false` only lifts the limit on the number of files. The byte total
always applies; raise `max_bytes` to keep more. The setting is read by the
gateway. The DoD services always use the 256 MiB total.

Less output in the first place: set the level with `[logging] level` in the
config, `--log` on the command line, or `RUST_LOG`. The default is `warn`.

## Services installed by an earlier version

Older unit files keep working but have no rate limit in the journal. To add
it to the gateway:

```sh
harw gateway install
harw gateway restart
```

`harw service install` rewrites the units of both services; a running
service uses the new limit after its next restart.

systemd may apply only its host-wide rate limit to user services. harw's own
limits above do not depend on it.

## Not logs

These limits never delete session transcripts, evidence, audit logs,
journals or state files. The one exception is `input_history`: it is not a
log, but it is shortened as described above. Files you create yourself by
redirecting output, for example `sentinel-serve.log`, are not managed by harw
either.

## Limit syslog and journald on the host

journald, 1 GB in total:

```sh
sudo mkdir -p /etc/systemd/journald.conf.d
printf '[Journal]\nSystemMaxUse=1G\n' | sudo tee /etc/systemd/journald.conf.d/size.conf
sudo systemctl restart systemd-journald
```

rsyslog: edit the **existing** block in `/etc/logrotate.d/rsyslog` and set
these two lines in it. Do not add a second block for `/var/log/syslog`;
logrotate rejects duplicates.

```text
    rotate 1
    maxsize 900M
```

logrotate normally runs once a day, which is too rare for a size limit. Run
`sudo systemctl edit logrotate.timer` and enter:

```ini
[Timer]
OnCalendar=
OnCalendar=hourly
```

This keeps one active file and one old file, together below 2 GB unless more
than about 1 GB arrives within one hour.

Check the result:

```sh
journalctl --disk-usage
sudo logrotate -d /etc/logrotate.d/rsyslog   # dry run, changes nothing
```
