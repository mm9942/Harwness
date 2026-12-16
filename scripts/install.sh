#!/usr/bin/env bash
# Install Harwness from get.harw.dev: built from the release's source tarball
# by default, or a prebuilt release with --binary.
# Usage: curl -fsSL https://get.harw.dev/harw/install.sh | bash
set -euo pipefail

base_url="${HARW_BASE_URL:-https://get.harw.dev/harw}"
archive_name="Harwness-main.zip"
install_dir="${HARW_INSTALL_DIR:-$HOME/.local/bin}"
sources_dir="${HARW_SOURCES_DIR:-$HOME/.local/share/harw/sources}"

log() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }

case "${1:-}" in
  -h|--help)
    cat <<'EOF'
Usage: curl -fsSL https://get.harw.dev/harw/install.sh | bash
       curl -fsSL https://get.harw.dev/harw/install.sh | bash -s -- --binary
       bash scripts/install.sh [--source | --binary]

Without an argument the piped installer builds from source: it downloads
the release's harwness-<version>-source.tar.gz (tag from
$HARW_BASE_URL/version.json or /latest, checked against SHA256SUMS) or, when
the mirror publishes none, Harwness-main.zip. It installs Rustup with the
stable default toolchain when needed, installs missing Linux build
dependencies including Bubblewrap, then runs make install.

--binary (opt-in) installs harw, its Linux helpers and harw-agent-runner from a
prebuilt release and fails instead of falling back to a source build (no
Rust toolchain): it needs glibc (x86_64 or aarch64 Linux) or Termux,
downloads harw-<tag>-<target>.tar.gz and SHA256SUMS, refuses a tarball whose
checksum does not match, that lacks a binary or whose harw does not run
here, and only then replaces an existing installation. The mirror is the
default source; with HARW_RELEASES_URL set it reads a GitHub-style release
layout (<url>/download/<tag>/...) instead.

Environment: HARW_BASE_URL, HARW_INSTALL_DIR, HARW_SOURCES_DIR, HARW_HOME,
HARW_RELEASE_TAG (default: the latest release), HARW_RELEASES_URL.
Source builds honor HARW_FEATURES (Linux default: linux-product).
EOF
    exit 0 ;;
  ''|--source|--binary) ;;
  *) die "unknown argument: $1 (see --help)" ;;
esac
[ "$#" -le 1 ] || die "too many arguments (see --help)"
[ "$(uname -s)" = Linux ] || die "this source installer currently supports Linux only"

# `sudo` and `doas` use /dev/tty for a password when this script is piped.
as_root() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  elif command -v sudo >/dev/null 2>&1; then
    sudo "$@"
  elif command -v doas >/dev/null 2>&1; then
    doas "$@"
  else
    die "missing system packages; install them as root or provide sudo/doas"
  fi
}

# Termux on Android: uname -s says Linux, uname -o says Android. Termux
# installs packages without root (`pkg`), has no bubblewrap, no user
# namespaces and no prlimit, and links no D-Bus (the keyring uses its
# Android fallback, secrets live in the encrypted SecretStore).
is_termux() {
  [ "$(uname -o 2>/dev/null)" = Android ]
}

install_packages() {
  local phase="$1"
  local packages=()
  if is_termux; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(rust clang make cmake pkg-config git binutils); fi
    pkg install -y "${packages[@]}"
  elif command -v apt-get >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then
      packages=(unzip)
    else
      packages=(bubblewrap util-linux build-essential pkg-config cmake libdbus-1-dev git)
    fi
    as_root apt-get update
    as_root apt-get install -y "${packages[@]}"
  elif command -v dnf >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux gcc gcc-c++ make pkgconf-pkg-config cmake dbus-devel git); fi
    as_root dnf install -y "${packages[@]}"
  elif command -v yum >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux gcc gcc-c++ make pkgconfig cmake dbus-devel git); fi
    as_root yum install -y "${packages[@]}"
  elif command -v pacman >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux base-devel pkgconf cmake dbus git); fi
    as_root pacman -S --noconfirm --needed "${packages[@]}"
  elif command -v zypper >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux gcc gcc-c++ make pkg-config cmake dbus-1-devel git); fi
    as_root zypper --non-interactive install "${packages[@]}"
  elif command -v apk >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux build-base pkgconf cmake dbus-dev git); fi
    as_root apk add "${packages[@]}"
  elif command -v xbps-install >/dev/null 2>&1; then
    if [ "$phase" = unzip ]; then packages=(unzip)
    else packages=(bubblewrap util-linux base-devel pkg-config cmake dbus-devel git); fi
    as_root xbps-install -Sy "${packages[@]}"
  else
    die "unsupported package manager; install missing packages manually ($phase)"
  fi
}

ensure_unzip() {
  if ! command -v unzip >/dev/null 2>&1; then
    log "Installing unzip to extract the downloaded archive"
    install_packages unzip
  fi
  command -v unzip >/dev/null 2>&1 || die "unzip is still missing after package installation"
}

install_linux_dependencies() {
  local missing=() tool
  for tool in make cc pkg-config cmake bwrap prlimit git; do
    command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
  done
  if command -v pkg-config >/dev/null 2>&1 && ! pkg-config --exists dbus-1; then
    missing+=("dbus-1 development files")
  fi
  [ "${#missing[@]}" -eq 0 ] && return 0

  log "Installing missing Linux dependencies: ${missing[*]}"
  install_packages build
  for tool in make cc pkg-config cmake bwrap prlimit git; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is still missing after package installation"
  done
  pkg-config --exists dbus-1 || die "dbus-1 development files are still missing"
}

# Build dependencies on Termux: the Rust toolchain from Termux (rustup has
# no Android host toolchain), a C toolchain and cmake for aws-lc-sys. Not
# needed: bwrap, prlimit, dbus-1 (no sandbox and no D-Bus on Android).
install_termux_dependencies() {
  local missing=() tool
  if is_termux; then
    # Prefer Termux's native Android toolchain over any rustup binaries.
    local termux_bin="${PREFIX:-}/bin"
    [[ -n "${PREFIX:-}" && -d "$termux_bin" ]] || die "Termux PREFIX/bin is unavailable"
    export PATH="$termux_bin:$HOME/.cargo/bin:$PATH"
    for tool in cargo rustc; do [[ -x "$termux_bin/$tool" ]] || missing+=("$tool"); done
    for tool in make cc pkg-config cmake git; do command -v "$tool" >/dev/null 2>&1 || missing+=("$tool"); done
    if [[ "${#missing[@]}" -gt 0 ]]; then
      log "Installing missing Termux packages for: ${missing[*]}"
      install_packages build
      missing=()
      for tool in cargo rustc; do [[ -x "$termux_bin/$tool" ]] || missing+=("$tool"); done
      for tool in make cc pkg-config cmake git; do command -v "$tool" >/dev/null 2>&1 || missing+=("$tool"); done
      [[ "${#missing[@]}" -eq 0 ]] || die "Termux build tools still missing after pkg install: ${missing[*]}"
    fi
  fi
  log "Android/Termux: no sandbox (no bubblewrap, no user namespaces)."
  log "  Shell commands run on the host only after your approval (once, or a"
  log "  host phase you end with Ctrl+H). In FullAccess mode they run without asking."
}

fetch() {
  local url="$1" output="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 "$url" -o "$output"
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$url" -O "$output"
  else
    die "curl or wget is required to download $url"
  fi
}

# Like `fetch`, but silent and without dying: for probing optional files.
fetch_quiet() {
  local url="$1" output="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 2 "$url" -o "$output" 2>/dev/null
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$url" -O "$output" 2>/dev/null
  else
    return 1
  fi
}

ensure_rustup() {
  if ! command -v rustup >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/rustup" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  if ! command -v rustup >/dev/null 2>&1; then
    local rustup_script="$1/rustup-init.sh"
    log "Installing Rustup and the stable Rust toolchain"
    fetch https://sh.rustup.rs "$rustup_script"
    sh "$rustup_script" -y --default-toolchain stable --profile default
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  command -v cargo >/dev/null 2>&1 || die "Rustup was installed, but cargo is unavailable"
  command -v rustc >/dev/null 2>&1 || die "Rustup was installed, but rustc is unavailable"
}

archive_hash() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "sha256sum or shasum is required to identify the source archive"
  fi
}

# Release target of this machine: the Rust target triple the release
# workflow builds for (Termux on Android reports "Android" as its OS).
# Fails (without dying) on an architecture without release builds.
release_target_or_none() {
  local arch
  arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) return 1 ;;
  esac
  if [ "$(uname -o 2>/dev/null)" = Android ]; then
    printf '%s-linux-android\n' "$arch"
  elif has_glibc; then
    printf '%s-unknown-linux-gnu\n' "$arch"
  else
    return 1
  fi
}

# The *-unknown-linux-gnu releases need glibc and its loader; musl systems
# such as Alpine build from source instead.
has_glibc() {
  getconf GNU_LIBC_VERSION 2>/dev/null | grep -q '^glibc'
}

release_target() {
  release_target_or_none \
    || die "no release build for $(uname -m) $(has_glibc && echo glibc || echo "without glibc (e.g. musl)"); use the source installer (no argument)"
}

# URL of one release file: the mirror layout (<base>/<tag>/<file>, written by
# release.yml `mirror`) by default, the GitHub layout with HARW_RELEASES_URL.
release_file_url() {
  local tag="$1" file="$2"
  if [ -n "${HARW_RELEASES_URL:-}" ]; then
    printf '%s/download/%s/%s\n' "$releases_url" "$tag" "$file"
  else
    printf '%s/%s/%s\n' "$base_url" "$tag" "$file"
  fi
}

# Tag the mirror names as latest: the "tag" of <base>/version.json (the
# release manifest), else <base>/latest (one line `vX.Y.Z`).
mirror_latest_tag() {
  local out tag
  out="$(mktemp)"
  if fetch_quiet "$base_url/version.json" "$out"; then
    tag="$(sed -n 's/.*"tag"[[:space:]]*:[[:space:]]*"\(v[0-9][^"]*\)".*/\1/p' "$out" | head -n 1)"
    if [ -n "$tag" ]; then
      rm -f "$out"
      printf '%s\n' "$tag"
      return 0
    fi
  fi
  if fetch_quiet "$base_url/latest" "$out"; then
    tag="$(head -n 1 "$out" | tr -d '[:space:]')"
    rm -f "$out"
    case "$tag" in v[0-9]*) printf '%s\n' "$tag"; return 0 ;; esac
    return 1
  fi
  rm -f "$out"
  return 1
}

# Tag to install: HARW_RELEASE_TAG, else the latest release of the chosen
# layout (mirror by default, GitHub with HARW_RELEASES_URL).
release_tag() {
  if [ -n "${HARW_RELEASE_TAG:-}" ]; then
    printf '%s\n' "$HARW_RELEASE_TAG"
  elif [ -n "${HARW_RELEASES_URL:-}" ]; then
    latest_release_tag
  else
    mirror_latest_tag || die "no release published at $base_url (missing $base_url/latest)"
  fi
}

# Tag whose source tarball the mirror publishes: `latest` (or
# HARW_RELEASE_TAG) names a tag whose SHA256SUMS lists
# harwness-<version>-source.tar.gz. Fails when there is none; the source path
# then falls back to Harwness-main.zip.
mirror_source_release() {
  local tag sums
  tag="${HARW_RELEASE_TAG:-$(mirror_latest_tag)}" || return 1
  [ -n "$tag" ] || return 1
  sums="$(mktemp)"
  if fetch_quiet "$base_url/$tag/SHA256SUMS" "$sums" \
    && grep -Eq "[[:space:]]\*?(\./)?harwness-${tag#v}-source\.tar\.gz\$" "$sums"; then
    rm -f "$sums"
    printf '%s\n' "$tag"
    return 0
  fi
  rm -f "$sums"
  return 1
}

# Tag of the latest release, read from the redirect of /releases/latest.
latest_release_tag() {
  local url
  command -v curl >/dev/null 2>&1 || die "curl is required to find the latest release (or set HARW_RELEASE_TAG)"
  url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$releases_url/latest")" \
    || die "no release found at $releases_url (or set HARW_RELEASE_TAG)"
  case "$url" in
    */tag/v*) printf '%s\n' "${url##*/tag/}" ;;
    *) die "no published release yet at $releases_url; use the source installer" ;;
  esac
}

# The checksum comes from the same release as the archive and does not make
# its members safe. Before unpacking, every member must be a regular file or
# a directory under "$2/", without "..", "." or empty path segments.
check_release_archive() {
  local archive="$1" root="$2" listing member path types layout_seen=""
  listing="$(tar -tzf "$archive")" || die "$root.tar.gz is not a readable archive; nothing installed"
  [ -n "$listing" ] || die "$root.tar.gz is empty; nothing installed"
  while IFS= read -r member; do
    path="${member%/}"
    case "$path" in
      "$root"|"$root"/*) ;;
      *) die "$root.tar.gz: member '$member' is outside $root/; nothing installed" ;;
    esac
    case "/$path/" in
      */../*|*/./*|*//*) die "$root.tar.gz: unsafe member '$member'; nothing installed" ;;
    esac
    if [[ "$path" == "$root/release-layout" ]]; then
      [[ -z "$layout_seen" ]] || die "$root.tar.gz has duplicate release-layout; nothing installed"
      layout_seen=1
    fi
  done <<LISTING
$listing
LISTING
  types="$(LC_ALL=C tar -tvzf "$archive" | cut -c1 | LC_ALL=C sort -u | tr -d '\n')"
  case "$types" in
    -|d|-d) ;;
    *) die "$root.tar.gz contains links or special files; nothing installed" ;;
  esac
}

# Seeds ~/.harw/version.json (harw_install::VersionInfo) with the installed
# release, so the start notice and `harw update` know it without a network
# check. An existing file is left alone: it may hold a dismissed version.
record_installed_version() {
  local version="${1#v}" file
  file="${HARW_HOME:-$HOME/.harw}/version.json"
  [ -n "$version" ] && [ ! -e "$file" ] || return 0
  mkdir -p "$(dirname "$file")"
  printf '{"latest_version":"%s","last_checked_at":"%s","dismissed_version":null}\n' \
    "$version" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$file" \
    || log "could not write $file; harw checks for updates on its next start"
}

# Makes ~/.local/bin reachable in new shells (both install paths).
setup_path() {
  [ "$install_dir" = "$HOME/.local/bin" ] || return 0
  for rc in "$HOME/.bashrc" "$HOME/.zshrc"; do
    [ -f "$rc" ] || continue
    if ! grep -q 'added by harw installer' "$rc"; then
      printf '\n%s\n' 'export PATH="$HOME/.local/bin:$PATH"  # added by harw installer' >> "$rc"
    fi
  done
}

# Match the binary layout cutover used by harw update.
requires_release_layout() {
  local tag="$1"
  printf '%s\n' "$tag" | awk -F. '
    {
      sub(/[-+].*$/, "")
      if ($0 ~ /^v[0-9]+\.[0-9]+\.[0-9]+$/)
        required = (substr($1, 2) + 0 > 0 || $2 + 0 >= 11)
    }
    END { exit !required }
  '
}

install_binary_release() {
  # work_dir stays global: the EXIT trap runs after this function returned.
  local target tag name unpacked binary runner_dir layout_file layout layout_size platform
  target="$(release_target)"
  tag="$(release_tag)"
  name="harw-$tag-$target"
  work_dir="$(mktemp -d)"
  trap 'rm -rf "$work_dir"' EXIT
  log "Downloading $name.tar.gz"
  fetch "$(release_file_url "$tag" "$name.tar.gz")" "$work_dir/$name.tar.gz" \
    || die "could not download $name.tar.gz for $tag; nothing installed"
  fetch "$(release_file_url "$tag" SHA256SUMS)" "$work_dir/SHA256SUMS" \
    || die "could not download SHA256SUMS for $tag; nothing installed"
  (
    cd "$work_dir"
    grep -E "^[0-9a-fA-F]{64}[[:space:]]+\*?(\./)?$name\.tar\.gz\$" SHA256SUMS > "$name.sha256" \
      || die "SHA256SUMS of $tag has no entry for $name.tar.gz"
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum -c "$name.sha256" >/dev/null
    else
      shasum -a 256 -c "$name.sha256" >/dev/null
    fi
  ) || die "checksum of $name.tar.gz does not match SHA256SUMS; nothing installed"
  check_release_archive "$work_dir/$name.tar.gz" "$name"
  tar -xzf "$work_dir/$name.tar.gz" -C "$work_dir"
  unpacked="$work_dir/$name"
  [ -d "$unpacked" ] || die "$name.tar.gz has no $name/ directory; nothing installed"
  case "$target" in *android*) platform=android ;; *) platform=linux ;; esac
  binaries="harw harw-agent-runner"
  layout_file="$unpacked/release-layout"
  if [[ -e "$layout_file" ]] || requires_release_layout "$tag"; then
    [[ -f "$layout_file" ]] || die "$name.tar.gz has no release-layout; nothing installed"
    layout_size="$(wc -c < "$layout_file")"
    [[ "$layout_size" -le 64 ]] && IFS= read -r layout < "$layout_file" \
      && [[ "$layout_size" -eq "$((${#layout} + 1))" ]] \
      || die "$name.tar.gz has an invalid release-layout; nothing installed"
    [ "$platform" != linux ] || binaries="$binaries killer harw-job-exec harw-cloud-files"
    case "$platform:$layout" in
      android:'1 android'|linux:'1 linux-minimal'|linux:'1 linux-custom') ;;
      linux:'1 linux-product'|linux:'1 linux-custom-terminal-command')
        binaries="$binaries harw-terminal-launcher harw-operator-command-launcher" ;;
      linux:'1 linux-custom-terminal') binaries="$binaries harw-terminal-launcher" ;;
      linux:'1 linux-custom-command') binaries="$binaries harw-operator-command-launcher" ;;
      *) die "$name.tar.gz has an unsupported release-layout; nothing installed" ;;
    esac
  else
    case "$platform" in
      linux)
        binaries="$binaries killer"
        if [ -f "$unpacked/harw-job-exec" ]; then
          binaries="$binaries harw-job-exec"
        else
          log "$name.tar.gz has no harw-job-exec; sandboxed jobs run without the Landlock trampoline (harw doctor reports it)"
        fi
        if [ -f "$unpacked/harw-cloud-files" ]; then
          binaries="$binaries harw-cloud-files"
        else
          log "$name.tar.gz has no harw-cloud-files; local Cloud Files administration helper is unavailable in this archive"
        fi
        ;;
    esac
  fi
  for binary in $binaries; do
    [ -f "$unpacked/$binary" ] || die "$name.tar.gz has no $binary; nothing installed"
  done
  # Run the new harw from the staging directory first: a release that cannot
  # execute here (missing loader, wrong libc) must not replace a working
  # installation.
  chmod 0755 "$unpacked/harw"
  "$unpacked/harw" --version >/dev/null 2>&1 \
    || die "harw from $name.tar.gz does not run on this system; nothing installed (use the source installer: no argument)"
  mkdir -p "$install_dir"
  for binary in $binaries; do
    install -m 0755 "$unpacked/$binary" "$install_dir/$binary"
  done
  runner_dir="${HARW_HOME:-$HOME/.harw}/bin/.runners/$target/${tag#v}"
  mkdir -p "$runner_dir"
  install -m 0755 "$unpacked/harw-agent-runner" "$runner_dir/harw-agent-runner"
  "$install_dir/harw" agent install-record --bindir "$install_dir" \
    || log "could not record the installation; harw update falls back to the running binary's directory"
  setup_path
  record_installed_version "$tag"
  log "Harwness $tag installed into $install_dir"
  "$install_dir/harw" --version
  printf '%s\n' 'Next: harw doctor; then harw to start onboarding.'
}

releases_url="${HARW_RELEASES_URL:-https://github.com/mm9942/Harwness/releases}"
if [ "${1:-}" = --binary ]; then
  install_binary_release
  exit 0
fi

checkout=""
source_tag=""
if [ "${1:-}" = --source ]; then
  [ -f scripts/install.sh ] && [ -f Cargo.toml ] && [ -f Makefile ] \
    || die "--source must be run from the Harwness repository root"
  checkout="$PWD"
  work_dir="$(mktemp -d)"
  trap 'rm -rf "$work_dir"' EXIT
else
  # A script piped to bash has no checkout. Keep the source after installation:
  # `make install` records this path for later agent builds.
  mkdir -p "$sources_dir"
  work_dir="$(mktemp -d "$sources_dir/.download-XXXXXX")"
  trap 'rm -rf "$work_dir"' EXIT
  if source_tag="$(mirror_source_release)"; then
    # The versioned source tarball of the release, checked against its
    # SHA256SUMS like a binary release.
    source_root="harwness-${source_tag#v}"
    source_name="$source_root-source.tar.gz"
    log "Downloading $base_url/$source_tag/$source_name"
    fetch "$base_url/$source_tag/$source_name" "$work_dir/$source_name" \
      || die "could not download $base_url/$source_tag/$source_name; nothing installed"
    fetch "$base_url/$source_tag/SHA256SUMS" "$work_dir/SHA256SUMS" \
      || die "could not download SHA256SUMS for $source_tag; nothing installed"
    (
      cd "$work_dir"
      grep -E "^[0-9a-fA-F]{64}[[:space:]]+\*?(\./)?$source_name\$" SHA256SUMS > "$source_name.sha256" \
        || die "SHA256SUMS of $source_tag has no entry for $source_name"
      if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -c "$source_name.sha256" >/dev/null
      else
        shasum -a 256 -c "$source_name.sha256" >/dev/null
      fi
    ) || die "checksum of $source_name does not match SHA256SUMS; nothing installed"
    check_release_archive "$work_dir/$source_name" "$source_root"
    hash="$(archive_hash "$work_dir/$source_name")"
    checkout="$sources_dir/$hash"
    if [ ! -f "$checkout/Makefile" ]; then
      tar -xzf "$work_dir/$source_name" -C "$work_dir"
      [ -f "$work_dir/$source_root/Cargo.toml" ] && [ -f "$work_dir/$source_root/Makefile" ] \
        || die "$source_name has no Harwness source root"
      [ ! -e "$checkout" ] || die "incomplete source directory exists: $checkout"
      mv "$work_dir/$source_root" "$checkout"
    fi
  else
    log "Downloading $base_url/$archive_name"
    fetch "$base_url/$archive_name" "$work_dir/$archive_name" \
      || die "could not download $base_url/$archive_name (no source archive published there); try: bash -s -- --binary"
    ensure_unzip
    hash="$(archive_hash "$work_dir/$archive_name")"
    checkout="$sources_dir/$hash"
    if [ ! -f "$checkout/Makefile" ]; then
      mkdir -p "$work_dir/unpacked"
      unzip -q "$work_dir/$archive_name" -d "$work_dir/unpacked"
      extracted="$work_dir/unpacked/Harwness-main"
      [ -f "$extracted/Cargo.toml" ] && [ -f "$extracted/Makefile" ] \
        || die "$archive_name has no Harwness source root"
      [ ! -e "$checkout" ] || die "incomplete source directory exists: $checkout"
      mv "$extracted" "$checkout"
    fi
  fi
fi

if is_termux; then
  install_termux_dependencies
else
  ensure_rustup "$work_dir"
  install_linux_dependencies
fi
mkdir -p "$install_dir"
if is_termux; then
  log "Building in $checkout with the Termux Rust toolchain (killer is Linux-only and skipped)"
  (cd "$checkout" && make install CARGO="${PREFIX}/bin/cargo" BINDIR="$install_dir")
else
  log "Building in $checkout with its pinned Rust toolchain"
  (cd "$checkout" && make install BINDIR="$install_dir")
fi

setup_path

record_installed_version "${source_tag:-}"
log "Harwness installed from $checkout"
"$install_dir/harw" --version
printf '%s\n' 'Next: harw doctor; then harw to start onboarding.'
