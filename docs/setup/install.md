# Installation

> Status: implemented · Last reviewed: 2026-11-30

This page covers installing Harwness (`harw`, the agent harness, and
`killer`, its process-termination helper) on a machine, from first run
through updating and uninstalling. Building from source is covered only as
one of three installation paths; for the full build toolchain (Rust version,
platform notes) see [`docs/setup/build-prerequisites.md`](build-prerequisites.md).

## Requirements

- **Platform:** Linux, and Android under Termux (arm64, see
  [Android (Termux, no root)](#android-termux-no-root)). The source
  installer works on the host architecture supported by the repository's
  pinned Rust toolchain.
- **Sandbox:** [bubblewrap](https://github.com/containers/bubblewrap)
  (`bwrap`) and util-linux, for the sandboxed execution the harness uses to
  run agent commands. The source installer installs the distribution package
  when `bwrap` is missing; it requires root privileges or sudo/doas for that
  step.
- **Optional — PDF reports:** a TeX Live distribution with XeLaTeX, if you
  want `harw`-generated reports rendered to PDF.
- **Optional — `killer`:** Linux kernel ≥ 5.3 for `pidfd`-based process
  identity. On older kernels `killer` ends nothing; it never falls back to
  plain PIDs, because a PID can be reused.
- **Building from source:** rustup. The toolchain is pinned in
  [`rust-toolchain.toml`](../../rust-toolchain.toml) (currently `1.98.1`)
  and installs automatically on first `cargo`/`make` invocation — see
  [`docs/setup/build-prerequisites.md`](build-prerequisites.md) for details
  and Raspberry Pi notes.

## Installing

Pick one of three paths.

### (a) Release tarball

Download the tarball and `SHA256SUMS` for your platform from the
[releases page](https://github.com/mm9942/Harwness/releases), verify, and
copy the binaries yourself:

```sh
tag=vX.Y.Z   # the release tag you're installing
target=x86_64-unknown-linux-gnu   # or aarch64-unknown-linux-gnu
curl -fsSLO "https://github.com/mm9942/Harwness/releases/download/$tag/harw-$tag-$target.tar.gz"
curl -fsSLO "https://github.com/mm9942/Harwness/releases/download/$tag/SHA256SUMS"

sha256sum -c SHA256SUMS --ignore-missing

tar -xzf "harw-$tag-$target.tar.gz"
install -Dm755 "harw-$tag-$target/harw" ~/.local/bin/harw
install -Dm755 "harw-$tag-$target/killer" ~/.local/bin/killer
install -Dm755 "harw-$tag-$target/harw-job-exec" ~/.local/bin/harw-job-exec
install -Dm755 "harw-$tag-$target/harw-cloud-files" ~/.local/bin/harw-cloud-files
install -Dm755 "harw-$tag-$target/harw-terminal-launcher" ~/.local/bin/harw-terminal-launcher
install -Dm755 "harw-$tag-$target/harw-operator-command-launcher" ~/.local/bin/harw-operator-command-launcher
install -Dm755 "harw-$tag-$target/harw-agent-runner" ~/.local/bin/harw-agent-runner
```

The Linux product tarball holds one directory `harw-<tag>-<target>/` with
the executables above, the `release-layout` manifest, `LICENSE-MIT`,
`LICENSE-APACHE` and `README.md`. To verify and install in one step, run

```sh
curl -fsSL https://get.harw.dev/harw/install.sh | bash -s -- --binary
```

`--binary` picks the latest release (`HARW_RELEASE_TAG=vX.Y.Z` pins one) and
the target of this machine: `x86_64-unknown-linux-gnu`,
`aarch64-unknown-linux-gnu`, or `aarch64-linux-android` under Termux. It
reads the mirror at `get.harw.dev/harw` (the tag from `version.json`, else
`latest`, then `<tag>/harw-<tag>-<target>.tar.gz` and `<tag>/SHA256SUMS`); with
`HARW_RELEASES_URL` set it reads a GitHub-style release layout instead. It
never falls back to a source build: without a release for this machine it
stops with an error and installs nothing. The `*-unknown-linux-gnu`
releases need glibc (`getconf GNU_LIBC_VERSION`); on musl systems such as
Alpine `--binary` refuses and the source installer is the way. Before it
replaces anything, `--binary` runs the new `harw --version` from the staging
directory, so a release that cannot execute here leaves an existing
installation untouched. It adds `~/.local/bin` to `.bashrc`/`.zshrc` like
the source installer.
Releases are built by `.github/workflows/release.yml` when a `v*` tag is
pushed (or by hand for an existing tag). Tag pushes and the default dispatch
only validate/build; they never publish. Publication requires a dispatch **from
the tag itself** with `publish=true` and `ci_run_id` naming a successful full
manual CI run on that exact commit. A dated changelog, both native Linux
package/installer/runner smoke checks and all three R2 credentials are mandatory.
Android cross-builds remain experimental and are excluded from published assets
until native Termux execution becomes an enforced gate. `make release` builds a
local tarball; `make release-publish` refuses unverified publication.
The [v0.10.0 readiness review](../releases/0.10.0-readiness.md) records the
previous milestone. The [v0.11.0 integration checks](../planning/pr180-persistent-uia/20a-acceptance.md)
follow the PR #180 candidate.

Starting with v0.11.0, binary installers require a `release-layout` manifest
and every executable declared by that layout. The official Linux layout
(`1 linux-product`) requires both launchers, the Cloud Files helper and
the job trampoline. Pre-v0.11.0 archives without a manifest continue to
use their existing installation and update rules.

The release workflow also builds
`harw-linux-agent-channels-<tag>-<target>.tar.gz` with the layout
`1 linux-agent-channels`. It is a workflow artifact, not a published asset, and
is unpacked by hand. `install.sh --binary` and `harw update` install the
`linux-product` archive and would replace it.

For the first upgrade from a pre-v0.11.0 installation, use the current
binary installer or `make install` to install both launchers. The updater
in the old executable copies the helper names it shipped with.

### (b) Source installer

```sh
curl -fsSL https://raw.githubusercontent.com/mm9942/Harwness/main/scripts/install.sh | bash
# from an existing checkout:
bash scripts/install.sh --source
```

Without an argument the piped script always builds from source; prebuilt
binaries are opt-in with `--binary` (above).

`version.json` is the release manifest of the mirror, written by
`scripts/release-manifest.sh` from the release's `SHA256SUMS`: `version`,
`tag`, `published_at`, the `source` tarball and one entry per target, each
with its `file` (relative to the mirror base) and `sha256`. After a
successful install the script seeds `~/.harw/version.json` (the update
notice's state, see below) with the installed version, unless that file
already exists.

The source path takes the versioned source tarball of the latest release
(tag from `version.json`, else `latest`),
`<tag>/harwness-<version>-source.tar.gz`, checked against the release's
`SHA256SUMS` like a binary tarball. Only a mirror without one falls back to
`Harwness-main.zip` (no checksum). It extracts the source under
`$HARW_SOURCES_DIR` (default `~/.local/share/harw/sources`) and leaves the
source in place for later agent builds. It installs Rustup from
`https://sh.rustup.rs` if needed, then installs missing dependencies such as
Bubblewrap with apt, dnf, yum, pacman, zypper, apk or xbps. Only `unzip` may
be installed earlier to unpack the archive. Rustup starts with stable and
its default profile; `rust-toolchain.toml` selects the pinned version for the build.
Finally the script runs `make install BINDIR=…`. Unknown package managers
produce a manual-install error listing what is missing. The source archive
is fetched over HTTPS; a separate checksum is not published for it yet.
`HARW_INSTALL_DIR` defaults to `~/.local/bin`. See `--help` for overrides.

#### Android (Termux, no root)

The same one-liner works in [Termux](https://termux.dev) on an arm64
phone. The installer detects Termux (`uname -o` = `Android`) and then:

- installs missing build tools with `pkg install` (no root, no sudo):
  `rust clang make cmake pkg-config git binutils`. `rust` comes from
  Termux because rustup has no Android host toolchain; the pinned
  `rust-toolchain.toml` is therefore not applied, any Rust ≥ 1.89 builds.
- does **not** require `bwrap`, `prlimit` or the D-Bus development files.
  Android has no bubblewrap and no user namespaces, and the keyring does not
  use D-Bus there; secrets live in the encrypted SecretStore.
- builds and installs `harw` and `harw-agent-runner` only. `killer` needs
  Linux procfs and pidfd and is skipped (`make install` detects Android).

Without a sandbox, harw runs shell commands on the host **only after your
approval**: once per command, or a host phase that you end with Ctrl+H.
Without an approval channel (non-interactive use) commands are refused.
In FullAccess mode an Android build runs them on the host without asking.
Linux builds are unaffected: there FullAccess stays sandboxed.

```sh
pkg install -y curl
curl -fsSL https://get.harw.dev/harw/install.sh | bash
harw doctor
```

### (c) From source via `make install`

The root `Makefile` is the single build/install entry point. From a
checkout:

```sh
make install                 # release-build harw, Linux helpers and runner into ~/.local/bin
make install BINDIR=/usr/local/bin   # or PREFIX=/usr/local (BINDIR wins if both are set)
make install HARW_FEATURES=  # explicitly disable optional CLI features
```

Linux source installs and native Linux release builds default to the
`linux-product` CLI feature profile. It includes Onion Fleet and owner placement,
pinned Onion sessions, terminal and fixed operator commands, Cloud Files and DoD
client surfaces, and the EOP client. Run `harw features` to see which optional
capabilities are compiled into the installed executable. For scripts, run
`harw --json features` to get the same names in the `features` array. The list
describes the build. Check the host setup and device grants separately.
The client entry points
include `harw attach --host <alias>` from an interactive terminal,
`harw terminal`, `harw command` and `harw cloud fleet`.

The source installer honors `HARW_FEATURES` from its environment. For a
local binary archive, `make release RELEASE_FEATURES=` selects the minimal
CLI and omits the launchers. Custom feature selections include the launcher
for each enabled Linux server capability. Experimental Android builds use a
minimal default and only package `harw` and `harw-agent-runner`.

Installers put the Linux helpers in the selected binary directory as ordinary
mode-0755 files. The terminal and operator-command server routes need explicit
launcher and broker configuration, dedicated non-root accounts, delegated
cgroup v2 trees, trusted paths and current grants. For the host configuration
and recovery requirements see [Terminal and operator command setup](../../harw-terminal/README.md).
Cloud Files export administration uses the configured source, private state
directory and recipient grants. Run `harw-cloud-files --help` for its local
commands.

`make help` lists every target:

| Target | What it does |
|---|---|
| `help` | Lists targets (default goal) |
| `build` | Release-build `harw`, the selected Linux helpers and the agent runner |
| `install` | Build, then install the binaries into `BINDIR` |
| `uninstall` | Remove the installed binaries (never touches `~/.harw`) |
| `service` | Install and enable the user systemd services (`harw serve`, `harw gateway`) |
| `check` | Fast workspace type check |
| `fmt` | Format check |
| `clippy` | Clippy, warnings as errors |
| `tests` | Test suite |
| `clippy-tests` | Canonical verification: clippy + tests + gates |
| `gates` | Dependency-edge, privilege, Warden structure and architecture-layer (`arch`, policy in `xtask/arch-policy.toml`) gates (`xtask gates`, reads the root workspace including the DoD crates under `harw-dod/crates/`) |
| `dod-build` / `dod-install` / `dod-enable` / `dod-uninstall` | Delegate to `harw-dod/Makefile` — see [`docs/setup/dod.md`](dod.md) |

## First run

Run `harw` once installed. On first start it creates `~/.harw` (the "root
space": config, agent definitions, logs, plugin/tool state) and walks
through the onboarding wizard (`harw onboard`) if it hasn't run before,
then drops into the interactive chat TUI. `harw init` re-runs the root-space
scaffolding step on its own (useful after a fresh checkout of config, or to
repair a damaged `~/.harw`) without also invoking onboarding.

During onboarding you pick and configure at least one model provider —
cloud (OpenAI, Anthropic, OpenRouter, …, via an API key or an imported CLI
credential) or local. For running against a local model server (vLLM, LM
Studio, Ollama), see
[`docs/setup/local-models.md`](local-models.md).

Remote OCR for `doc.read_pdf` is off unless you turn it on. With a Mistral
provider configured (provider key `mistral` or base URL host
`api.mistral.ai`), set `[tools.doc].remote_ocr` in `config.toml` to upload
workspace PDFs to the Mistral API for text extraction: `"ask"` asks for
approval before each upload, `"on"` uploads without asking. Without the
setting (`"off"`, the default) PDFs are always extracted locally. See
[`docs/design/config-scopes.md`](../design/config-scopes.md) §1.8a.

## Optional: user services

`harw` can run its MCP listener/job worker and its gateway as background
user services (systemd on Linux):

```sh
make service            # equivalent to: make install && harw service install
# or, once harw is already installed:
harw service install
```

`harw service status` / `harw service uninstall` manage the same two
services afterwards. Installing harw never starts a service; `make service`
(or `harw service install`) is the explicit step.

The rendered user units set `Delegate=yes` and `DelegateSubgroup=harw-main`,
so `harw serve` owns its own cgroup R, sits itself in the leaf `R/harw-main`
(systemd 254 or newer; older systemd ignores the key with a warning) and
runs each job in a `harw-job-<attempt>` cgroup below R (the delegated
cgroup root, PL-97 E3). The system unit
`deploy/systemd/harw-control.service` sets both keys as well.
`HARW_CGROUP_ROOT` picks another delegated root for every entry point.
`[jobs] cgroup_root` in the home or profile config applies to the
interactive and one-shot `harw` paths (chat, TUI) and to the verify runner
only; `harw serve` and `harw web` do not read it yet and use
`HARW_CGROUP_ROOT` or their own delegated cgroup. Without any delegated
root, jobs run without their own cgroup. See
[`docs/setup/dod.md`](dod.md#observe-harw-jobs-pl-97-e3) for the resolution
order and the matching DoD profile.

### The job sandbox trampoline (`harw-job-exec`)

Sandboxed jobs on Linux start through `harw-job-exec`: it joins the job
cgroup, applies rlimits, `NO_NEW_PRIVS`, the capability drop and Landlock,
then runs the job. Every install path puts it next to `harw` (`make
install`, the release tarball, `scripts/install.sh --binary`, `harw
update`). If it lives somewhere else, set an absolute path in the home or
profile config (an untrusted repository layer cannot set it):

```toml
[jobs]
trampoline = "/opt/harw/libexec/harw-job-exec"
```

`[jobs] trampoline` applies to the same paths as `[jobs] cgroup_root`
(interactive and one-shot `harw`, the verify runner); `harw serve` and
`harw web` always look for the trampoline next to `harw`. `harw doctor`
warns when the trampoline is missing (at `[jobs] trampoline`, else next to
`harw`).

## Optional: DoD (Detect · Orient · Defend)

Harwness ships a separate, privileged, opt-in observation subsystem ("DoD")
that watches host activity around agent execution. It is a distinct
system-level install (own crates under `harw-dod/crates/` in the root workspace,
own Makefile, root-owned service accounts) and is never installed or enabled by `make install`/`make
service`. See [`docs/setup/dod.md`](dod.md) for what it is and how to set
it up; `make dod-build`, `make dod-install` (run unprivileged: the build
refuses root, and `install` asks for sudo itself) and `make dod-enable` are
thin delegations to `harw-dod/Makefile` from the repository root.

All system units (DoD and the infrastructure daemons), the `sysusers.d`
accounts and the `tmpfiles.d` directories live in one canonical tree,
`deploy/`, which is also compiled into `harw`. `harw install
--print-systemd [UNIT]` prints the shipped units; see
[DoD setup](dod.md#systemd-units-and-the-deploy-tree).

## Updating

`harw update` checks for a newer version in your channel and installs it:

```sh
harw update                   # check, ask, then install
harw update --channel beta    # switch to beta and remember it
harw update --channel stable  # switch back
harw update --yes             # install without asking (scripts, no terminal)
harw update --yes --restart   # also restart services still on the old version
harw update --check           # only check; exit code 10 = a newer version exists
harw update --rollback        # put the previous executables back
harw update --dismiss         # hide the start notice for the known newest version
```

- **Channels.** `stable` is the default, `beta` carries prereleases.
  `--channel` stores the choice in `~/.harw/update-channel` once the query has
  succeeded, and plain `harw update` follows it. `--check --channel beta` only
  looks and remembers nothing. If the file holds anything else, `harw update`
  stops until you choose again with `--channel`.
- **Update service first.** The source is `https://upd.harw.dev`, the service
  the app uses, over HTTPS only and without redirects. If it cannot be reached
  or has nothing for this target, `stable` falls back to the latest GitHub
  release. `beta` has no fallback: without a published beta nothing is
  installed. A manifest that breaks the contract is an error, not a reason to
  fall back. An Android/Termux update exists only if an archive was published
  for that target.
- **Own endpoint.** `HARW_UPDATE_API` names an endpoint in the format of
  GitHub's `releases/latest`. When it is set, `harw` asks only that endpoint,
  and only for `stable`.
- **Checks before anything is replaced.** `harw` compares the archive with its
  published SHA-256 (from the update service also its size), refuses unexpected
  archive entries, requires the executable set of the release layout, and
  starts the new `harw --version` once. **The checksums come from the same
  server as the archive. They detect a damaged download, not a compromised
  server. A signature is not checked yet.**
- **One set.** All executables in the directory recorded in
  `~/.harw/install.toml` (else next to the running `harw`) are replaced
  together. If a step fails, the ones already replaced are put back and the old
  installation keeps running. The previous version of each stays as
  `<name>.old`.
- **Rollback.** `harw update --rollback` swaps the installed set with its
  `<name>.old` files; a second rollback undoes the first. It relies on
  `.harw-update-previous.json` in the same directory and refuses if that file is
  missing or does not match the executables. Updates by older `harw` versions
  and source updates leave no such record, and a later manual `make install` is
  not part of it. Only the last update can be undone. Data in `~/.harw` is not
  rolled back.
- **Downgrade.** An older version is installed only with an explicit
  `--channel` and a confirmation. `--yes` replaces the confirmation only in the
  run that actually changes the channel, so a scheduled
  `harw update --channel stable --yes` does not go back again and again.
- **Services.** After an install or rollback, `harw` lists the running harw
  services that still use the old version and offers to restart exactly those.
  `--yes` alone restarts nothing; `--restart` does. Without a terminal it prints
  the command. It looks at the main process of your `harw*.service` user units
  and at the detached gateway. System units, services that run a copy from
  another place, and the machine itself are never touched. If the state cannot
  be read, it says so. The same goes for user units on a systemd host when
  `HARW_GATEWAY_BACKEND=detached` keeps `harw` from asking systemd; `--restart`
  then ends with an error after the install, because those units stay unchecked.
- **Otherwise from source.** With neither a version from the update service nor
  a published GitHub release, `stable` updates the source directory
  `make install` recorded: a Git checkout with `git pull --ff-only` and
  `make install`, a source archive by re-running its `scripts/install.sh`.
- **Start notice.** When the chat starts, `harw` reads `~/.harw/version.json`
  and names a newer, not dismissed version of your channel. If the last check is
  older than 20 hours or was for the other channel, it runs
  `harw update --check` detached in the background; the chat start never waits
  for the network. `HARW_NO_UPDATE_CHECK=1` turns the notice and the background
  check off.

Re-running an install path by hand still works the same way: it overwrites
`harw` and `killer` in place and does not touch `~/.harw`.

`~/.harw`'s bundled assets (agent definitions, prompts, and similar shipped
files under the root space) are updated according to the bundle manifest
(`harw-home/src/bundle_manifest.rs`, `harw-home/src/scaffold.rs`):

- A file you never modified, whose bundled contents changed, is updated in
  place.
- A file you modified yourself is **left alone**. If the bundled version
  also changed, the new version is written next to it with a
  `<file>.harw-neu` suffix instead of overwriting your edit, and this is
  reported so you can review and merge the diff by hand.
- The same `<file>.harw-neu` behavior applies to a file that predates the
  manifest (an old installation) and whose on-disk contents no longer match
  what the current bundle would write.

Nothing under `~/.harw` is ever silently overwritten once you've edited it.

### If the app cannot load a list over Onion

The Android app shows one of these notices for the list of chats, the projects
or the chats of a project:

| Notice | What to do |
| --- | --- |
| "This server is older than the app and does not know this list yet. Run harw update on the server. The app itself is fine." | Run `harw update` on the server and let it restart the services it lists, or run `harw update --yes --restart`. If there is nothing newer, the running gateway may still be the old version. Then run `harw gateway restart`. |
| "The server cannot be reached for this list right now. Check your internet connection and try again in a moment." | Check the connection and try again. |
| "This list could not be loaded over Onion. Possible reasons: the server cannot be reached right now, or it is older than the app and needs harw update." | Try again first. If the notice stays, update the server as above. |

The first notice only means that the server does not offer this list. An update
may not remove it in every case.

## Uninstalling

```sh
make uninstall        # removes harw, Linux helpers and runner from BINDIR
# or, if installed via scripts/install.sh:
rm "$HARW_INSTALL_DIR/harw" "$HARW_INSTALL_DIR/killer" "$HARW_INSTALL_DIR/harw-job-exec" \
   "$HARW_INSTALL_DIR/harw-cloud-files" "$HARW_INSTALL_DIR/harw-agent-runner" \
   "$HARW_INSTALL_DIR/harw-terminal-launcher" "$HARW_INSTALL_DIR/harw-operator-command-launcher"
```

`~/.harw` (config, agent state, logs, credentials) is **kept** — uninstalling
the binaries does not touch it. To remove it as well (irreversible: this
deletes your configuration and any locally stored history/credentials):

```sh
rm -rf ~/.harw
```

If you installed the user services (`make service` / `harw service
install`), uninstall them first with `harw service uninstall` before
removing the binaries, so systemd doesn't keep unit files pointing at a
missing executable.

If you installed the DoD subsystem, it has its own uninstall path — see
[`docs/setup/dod.md`](dod.md#uninstall) — `make uninstall` never touches it.
