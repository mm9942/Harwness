#!/usr/bin/env bash
# Run against a built binary. All identities, paths and data live in this
# network-isolated test namespace, including /etc/passwd and the account Home.
set -euo pipefail
binary=$(realpath "${1:?pass the path to a built harw-cloud-files binary}")
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
if [[ "$(id -u)" = 0 ]]; then
  if "$binary" --state-dir "$fixture/elevated-policy" --source fixture-source init >/dev/null 2>&1; then
    exit 1
  fi
  test ! -e "$fixture/elevated-policy"
fi
mkdir -m 700 "$fixture/home" "$fixture/mount" "$fixture/home/mounted"
printf '%s\n' 'reader:x:1001:1001:Test account:/home/reader:/bin/sh' >"$fixture/passwd"

bwrap --unshare-all --die-with-parent --new-session --uid 1001 --gid 1001 --cap-drop ALL \
  --clearenv --setenv PATH /usr/bin --setenv HOME /home/reader \
  --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --symlink usr/bin /bin --proc /proc --dev /dev --tmpfs /tmp \
  --dir /etc --ro-bind "$fixture/passwd" /etc/passwd --dir /home \
  --bind "$fixture/home" /home/reader --bind "$fixture/mount" /home/reader/mounted \
  --ro-bind "$binary" /harw-cloud-files \
  --chdir /home/reader -- /bin/sh -eu <<'SMOKE'
test "$(id -u)" = 1001
test "$(stat -c %u .)" = 1001
mkdir Documents
printf '%s\n' 'synthetic fixture' >Documents/guide.txt
admin() { /harw-cloud-files --state-dir /home/reader/.fixture --source fixture-source "$@"; }
admin init >/dev/null
test -z "$(admin list)"
key=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
folder() { admin share-folder --path /home/reader/Documents --label Guides --tenant demo --recipient "phone=$key" "$@"; }
folder | grep -q 'Preview only'
test -z "$(admin list)"
folder --confirm >/dev/null
admin share-device --tenant demo --recipient "phone=$key" --confirm >/dev/null
test "$(admin list | grep -c 'demo  phone')" = 2
id=$(admin list | grep Guides | cut -d' ' -f1)
writing() { command=$1; shift; admin "$command" --export "$id" --tenant demo "$@"; }
guides() { admin list | grep Guides; }
preview=$(writing allow-write --recipient "phone=$key")
printf '%s\n' "$preview" | grep -q 'as strong as running commands'
printf '%s\n' "$preview" | grep -q 'Preview only'
test -z "$(admin list | grep write || true)"
wrong=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210
if writing allow-write --recipient "phone=$wrong" --confirm >/dev/null 2>&1; then exit 1; fi
test -z "$(admin list | grep write || true)"
writing allow-write --recipient "phone=$key" --confirm >/dev/null
guides | grep -q 'demo  phone  read, write$'
writing revoke-write --recipient "phone=$key" >/dev/null
guides | grep -q 'demo  phone  read, write$'
writing revoke-write --recipient "phone=$key" --confirm >/dev/null
guides | grep -q 'demo  phone  read, writing blocked$'
writing allow-write --recipient "phone=$key" --confirm >/dev/null
admin disable-home
test "$(admin list | grep -c 'demo  phone')" = 1
# Withdrawing another export leaves the writing right in place.
guides | grep -q 'demo  phone  read, write$'
if admin share-folder --path /home/reader/.fixture --label Store --tenant demo --recipient "phone=$key" --confirm >/dev/null 2>&1; then exit 1; fi
# Contents are on the same filesystem but across an unapproved bind mount.
if admin share-folder --path /home/reader/mounted --label Mounted --tenant demo --recipient "phone=$key" --confirm >/dev/null 2>&1; then exit 1; fi
admin revoke-device --tenant demo --device phone
test -z "$(admin list | grep 'demo  phone' || true)"
# Sharing again after a withdrawal gives reading only.
folder --confirm >/dev/null
guides | grep -q 'demo  phone  read$'
admin audit | grep -q publish
audit=$(admin audit)
printf '%s\n' "$audit" | grep -q allow-write
printf '%s\n' "$audit" | grep -q revoke-write
printf '%s\n' 'Cloud Files unprivileged admin smoke passed.'
SMOKE
