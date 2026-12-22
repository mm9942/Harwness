# DoD BPF build domain

This directory is intentionally independent of Cargo.  Its four C sources
produce one program per ELF: `sched_process_exec`, `sched_process_exit`, and
task-context `tcp_v4_connect`/`tcp_v6_connect` fentry hooks.  All share the
byte-addressed header in `include/harw_dod_wire_v1.h`.

The exec and exit programs are BTF tracepoints (`tp_btf/...`), the TCP
programs are fentry. Both kinds attach through `bpf(2)`
(`BPF_RAW_TRACEPOINT_OPEN`) and need kernel BTF, `CAP_BPF` and
`CAP_PERFMON`. None of them reads `/sys/kernel/tracing`, which is accessible
to root only on common hosts: a classic tracepoint attach looks its event id
up there and can never succeed as the unprivileged probe user.

The current objects produce wire ABI 2. Install readers first, including the
probe binary, and switch objects and their manifest together. The new reader
also accepts ABI 1, with process start unknown. ABI 2 preserves the 56-byte
prefix, reserved bytes and payload formats. The additional eight bytes encode
the kernel thread-group leader start time in boot-relative nanoseconds.
Zero means unavailable. Compare a process only within the independently
observed boot, cgroup, UID and PID. No path, timestamp or PID grants authority.

The exec hook writes the initialized prefix and captured path with
`bpf_ringbuf_output`. Its two string boundary guards remain local. The TCP
and exit hooks use constant-sized reservations. The same scope, four maps,
loss counters and payload limits apply to all versions. The TCP payload
carries a 16-byte address field; IPv4 uses the first four bytes and the
remaining twelve are zero, which the host parser requires. Before deployment,
verify the target BTF, object manifest and the complete verifier result in
the isolated VM. An unavailable hook or field leaves coverage unknown.

`make` first requires exact `clang`, `bpftool`, and `llvm-objdump` output
lines in `toolchain.lock.toml`. The checked-in lock records the Ubuntu
toolchain validated on the target host. A different distribution or tool
upgrade can change any of these lines; a mismatch reports the expected and
actual versions and stops the build. Use the locked tools, or record the
installed versions in a candidate lock and validate them with
`make -C harw-dod/bpf TOOLCHAIN_LOCK=/path/to/candidate.lock.toml OUT=/tmp/dod-bpf-check`
before updating the committed lock. The build:

- records the target BTF's SHA-256 in a content stamp
  (`$(OUT)/vmlinux.btf.sha256`, `scripts/btf-stamp.sh`) that is rewritten only
  when the BTF content changes, and derives `vmlinux.h` from that BTF; the
  header, and through it every object, depends on the stamp, so reusing `OUT`
  after the BTF changed (same path, new content, or another `VMLINUX_BTF`)
  rebuilds the header, all four objects and the manifest;
- builds `bpfel` objects with deterministic source paths;
- checks each expected program symbol, ELF section, and map name; and
- writes a manifest binding object SHA-256 values, target BTF SHA-256, ABI,
  program/attach names, architecture, and locked tool versions. `attach`
  keeps `sched:...` as the identity of the kernel tracepoint; it does not
  name the attach mechanism. That is bound by the ELF section
  (`scripts/verify-object-contract.sh`) and by the program type check of the
  loader.
  `write-manifest.sh` refuses (and keeps the previous manifest) when the stamp
  is missing, does not match the BTF it is about to record, or is newer than
  an object, so it never attests objects built for other BTF content.

Despite its `.json` name, `manifest.json` is TOML (schema 1). `install.sh`
installs it root-owned with mode 0644 next to the objects, and
`harw-probe-bpf --bpf-manifest <BPFDIR>/manifest.json` verifies every object
against its `sha256` entry at runtime, before Landlock and before any load
(`harw-dod/crates/harw-probe-bpf/src/bpf_manifest.rs`). The manifest and every
directory above it must be root-owned and neither group- nor world-writable,
so a manifest inside a developer checkout is rejected; install first. A
missing flag, an untrusted or malformed manifest, a missing entry or a digest
mismatch makes the probe report `SensorDegraded` and exit with status 78
(`EX_CONFIG`). So does a selected object that was removed after install or is
empty, truncated or not ELF (it has no bytes to verify), and a configured
manifest is read even when no object resolves. The systemd unit sets
`RestartPreventExitStatus=78`, so the refusal is not retried. Only the
development flag `--dev-allow-missing-bpf`, which requires `--bpf-manifest`
and is never set in the unit, degrades such a sensor instead (with one
startup warning). It relaxes only that rule: every object that does resolve,
including the resolved sibling of a missing one, is still verified against
the manifest, so a partial build (e.g. only `exec.bpf.o`/`exit.bpf.o`) runs
its complete sensors but never loads unverified bytes. A tampered object is
reported before a missing one, also within the same sensor.

Exit status 69 (`EX_UNAVAILABLE`) is the other start failure that must not
be retried: a verified object could not be loaded or attached for a reason
that does not change on its own, for example a kernel without the hook. The
log line names the program (`exec`, `exit`, `tcp v4`, `tcp v6`), the step
(`load`, `attach`, `event map`) and the system error number, never a path or
verifier output. Transient errors (interrupted, busy, out of memory or file
descriptors) keep the generic status 1 and are retried.

`scripts/write-manifest.sh` writes every value on one line and checks that
shape before it replaces the old manifest.
`make -C harw-dod/bpf check-manifest-writer` needs no BPF toolchain: it re-runs
the writer on fixed dummy inputs and diffs the result against
`harw-dod/crates/harw-probe-bpf/src/testdata/manifest.sample.toml`, the golden
file the probe's parser test reads. After an intended schema change,
update the parser first, then run `scripts/check-manifest-writer.sh --update`.
`make -C harw-dod/bpf check-btf-stamp` needs no BPF toolchain either: it
drives a copy of this Makefile with fake `clang`/`bpftool`/`llvm-objdump` and
checks that changed fixture BTF content regenerates the stamp, `vmlinux.h`,
all four objects and the manifest, that unchanged content rebuilds nothing
(also under `make -n`), and that `write-manifest.sh` refuses a stale stamp.

**Rollout:** manifests written before PL-100 Phase 4 are not valid TOML (the
BTF digest line contained `sha256sum`'s newline inside the string), so the new
probe refuses to start with them. On every existing host, rebuild and
reinstall the BPF artifacts (`make -C harw-dod build-bpf`, then
`harw-dod/scripts/install.sh`, e.g. via `make -C harw-dod install`) before or
together with the new `harw-probe-bpf` binary and unit. `make` rebuilds the
manifest by itself because it depends on `scripts/write-manifest.sh`.

Objects built before exec and exit became BTF tracepoints carry
`tracepoint/sched/...` sections. The manifest cannot tell them apart by
`attach`, but the new loader rejects them as an invalid object contract even
when their digests match, and the affected sensor is then only degraded. An
old binary rejects the new objects in the same way. Rebuild and install
objects, manifest, binary and unit together.

The loader must use the manifest-verified bytes exactly once to construct a
`BpfObjectContract`; it rejects substituted programs/maps and populates the
profile cgroup map before attaching a hook.  A profile with descendants must
already contain every resolved descendant cgroup ID at attach time.  A new or
recreated cgroup is not silently added; it requires the configured restart.
