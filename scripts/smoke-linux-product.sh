#!/usr/bin/env bash
# Probe installed Linux product entry points without provisioning host policy.
set -euo pipefail
bindir="${1:?BINDIR required}"
for binary in harw killer harw-job-exec harw-cloud-files harw-agent-runner \
  harw-terminal-launcher harw-operator-command-launcher; do
  [[ -x "$bindir/$binary" ]]
done
features="$("$bindir/harw" features)"
for feature in linux-product eop-client onion onion-files-client onion-dod-client \
  onion-fleet onion-fleet-process onion-terminal onion-terminal-client \
  onion-operator-command onion-operator-command-client owner-placement-hub-onion; do
  grep -Fxq "$feature" <<< "$features"
done
"$bindir/harw" cloud fleet --help >/dev/null
"$bindir/harw" gateway owner-placement-hub --help >/dev/null
"$bindir/harw" attach --help >/dev/null
"$bindir/harw" terminal --help >/dev/null
"$bindir/harw" command --help >/dev/null
"$bindir/harw-cloud-files" --help >/dev/null
for launcher in harw-terminal-launcher harw-operator-command-launcher; do
  # With no arguments the launcher exits on its usage path before policy checks.
  if usage="$("$bindir/$launcher" 2>&1)"; then
    printf 'Expected %s to require a config file\n' "$launcher" >&2
    exit 1
  fi
  grep -Fq "usage: $launcher --config <path>" <<< "$usage"
done
