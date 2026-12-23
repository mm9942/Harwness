#!/usr/bin/env bash
# Package one built target into a release tarball and refresh SHA256SUMS.
#
# Usage: scripts/package-release.sh TAG TARGET [DIST [LAYOUT]]
#
# Expects the binaries of a `--target TARGET` build under CARGO_TARGET_DIR
# (default: target):
#   target/TARGET/release/harw, target/TARGET/release/killer,
#   target/TARGET/release/harw-job-exec, target/TARGET/release/harw-cloud-files,
#   target/TARGET/release/harw-{terminal,operator-command}-launcher (by layout),
#   target/TARGET/release-runner/harw-agent-runner
# Writes DIST/harw-TAG-TARGET.tar.gz (one directory harw-TAG-TARGET/ with
# the binaries (no Linux helpers on Android), release-layout, README.md and
# both licenses) and rewrites
# DIST/SHA256SUMS over every tarball in DIST. This is the layout
# `harw update` and `scripts/install.sh --binary` read; `make release` and
# `.github/workflows/release.yml` both call this script. The layout
# linux-agent-channels is a separate archive with the same binaries,
# DIST/harw-linux-agent-channels-TAG-TARGET.tar.gz.
set -euo pipefail

die() { printf 'package-release: %s\n' "$*" >&2; exit 1; }

[[ "$#" -ge 2 && "$#" -le 4 ]] || die "usage: $0 TAG TARGET [DIST [LAYOUT]]"
tag="$1"
target="$2"
dist="${3:-dist}"
layout="${4:-}"
case "$tag" in v[0-9]*) ;; *) die "TAG must look like vX.Y.Z, got '$tag'" ;; esac

stage_name="harw-${tag}-${target}"
target_dir="${CARGO_TARGET_DIR:-target}"
release_dir="$target_dir/$target/release"
runner_dir="$target_dir/$target/release-runner"
# `killer` needs Linux procfs and pidfd (harw-killer refuses other target
# OSes at compile time); Android releases ship without it. `harw-job-exec`
# is the job sandbox trampoline (Landlock, cgroup join, rlimits) that harw
# looks up next to itself; like `make build` it is Linux-only.
binaries=("$release_dir/harw" "$runner_dir/harw-agent-runner")
case "$target" in
  *android*)
    layout="${layout:-android}"
    [[ "$layout" == android ]] || die "Android requires the android layout"
    ;;
  *-linux-*)
    layout="${layout:-linux-product}"
    binaries+=("$release_dir/killer" "$release_dir/harw-job-exec" "$release_dir/harw-cloud-files")
    case "$layout" in
      linux-product|linux-agent-channels|linux-custom-terminal-command)
        binaries+=("$release_dir/harw-terminal-launcher" "$release_dir/harw-operator-command-launcher") ;;
      linux-custom-terminal) binaries+=("$release_dir/harw-terminal-launcher") ;;
      linux-custom-command) binaries+=("$release_dir/harw-operator-command-launcher") ;;
      linux-minimal|linux-custom) ;;
      *) die "unknown Linux layout '$layout'" ;;
    esac
    ;;
  *) die "unsupported target '$target'" ;;
esac
for binary in "${binaries[@]}"; do
  [ -x "$binary" ] || die "missing $binary (build with --target $target first)"
done

# This profile never takes the name of the product archive, and release
# tooling matches targets by the prefix harw-TAG-.
if [[ "$layout" == linux-agent-channels ]]; then
  stage_name="harw-linux-agent-channels-${tag}-${target}"
fi

mkdir -p "$dist"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
stage="$work/$stage_name"
mkdir -p "$stage"
cp "${binaries[@]}" "$stage/"
cp README.md LICENSE-MIT LICENSE-APACHE "$stage/"
printf '1 %s\n' "$layout" > "$stage/release-layout"
# ustar only: harw update and install.sh --binary reject GNU long-name and
# pax headers, links and special files before unpacking.
tar --format=ustar -C "$work" -czf "$dist/$stage_name.tar.gz" "$stage_name"

(
  cd "$dist"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- *.tar.gz > SHA256SUMS
  else
    shasum -a 256 -- *.tar.gz > SHA256SUMS
  fi
)
printf 'packaged %s/%s.tar.gz\n' "$dist" "$stage_name"
