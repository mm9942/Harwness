#!/bin/sh
set -eu

packaging=$(CDPATH= cd -- "$(dirname "$0")/../packaging" && pwd)
manifest=$packaging/manifest
# Canonical unit source (Crypto Masterplan v2 §22, H10).
units=$(CDPATH= cd -- "$(dirname "$0")/../../deploy/systemd" && pwd)

grep -q '^systemd/harw-dod.target$' "$manifest"
grep -q '^systemd/harw-sentinel.service$' "$manifest"
grep -q '^systemd/harw-probe-bpf.service$' "$manifest"
grep -q '^systemd/harw-probe-fs.service$' "$manifest"
grep -q '^systemd/harw-probe-netlink.service$' "$manifest"
for binary in harw-sentinel harw-probe-bpf harw-probe-fs harw-probe-netlink harw-warden harw-escalator harw-dod-approve; do
	grep -Fxq "libexec/$binary" "$manifest"
	if [ "$#" -gt 0 ] && ! { [ -f "$1/$binary" ] && [ -x "$1/$binary" ]; }; then
		printf 'Missing executable %s/%s\n' "$1" "$binary" >&2
		exit 1
	fi
done
grep -q '^systemd/harw-warden.service$' "$manifest"
grep -q '^systemd/harw-warden.socket$' "$manifest"
grep -Fxq 'systemd/harw-escalator.service' "$manifest"
grep -Fxq 'systemd/harw-escalator.socket' "$manifest"
grep -Fxq 'config/escalator.toml.example' "$manifest"
grep -Fxq 'config/warden-isolation.conf.example' "$manifest"
grep -Fxq 'polkit/org.harw.dod.policy' "$manifest"
grep -q '^sysusers/harw.conf$' "$manifest"
grep -q '^tmpfiles/harw.conf$' "$manifest"
grep -q '^bpf/manifest.json$' "$manifest"

for unit in harw-warden.service harw-warden.socket harw-escalator.service harw-escalator.socket; do
	test -r "$units/$unit"
	if grep -Eq '^(WantedBy|RequiredBy|UpheldBy|Also)=' "$units/$unit"; then
		printf '%s must not contain an [Install] activation edge\n' "$unit" >&2
		exit 1
	fi
done
# PL-100 WP1.8 (O11): the audit-netlink probe is opt-in and must never be
# pulled in by the observation target.
if grep -Eq '^(Wants|Requires|BindsTo|Upholds)=.*harw-probe-netlink' "$units/harw-dod.target"; then
	printf '%s\n' 'Observation target must not pull in the opt-in netlink probe' >&2
	exit 1
fi
if grep -Eq '^(Wants|Requires|BindsTo|Upholds|After|Before|ExecStart)=.*(warden|escalator)' "$units/harw-dod.target"; then
	printf '%s\n' 'Observation target must not pull in Warden or Escalator' >&2
	exit 1
fi
printf '%s\n' 'Static DoD package contract checks passed.'
