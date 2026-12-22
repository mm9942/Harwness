#!/bin/sh
set -eu

# Manifest-driven installer.  This script is intentionally independent of
# Cargo: packaging must never compile as root and DESTDIR staging must be
# safe to run in a package build sandbox.
action=${1:-install}

prefix=${PREFIX:-/usr/local}
destdir=${DESTDIR:-}
libexecdir=${LIBEXECDIR:-$prefix/libexec/harw-dod}
libdir=${LIBDIR:-$prefix/lib/harw-dod}
bpfdir=${BPFDIR:-$libdir/bpf}
sysconfdir=${SYSCONFDIR:-/etc/harw-dod}
statedir=${STATEDIR:-${LOCALSTATEDIR:-/var}/lib/harw-dod}
logdir=${LOGDIR:-${LOCALSTATEDIR:-/var}/log/harw-dod}
unitdir=${SYSTEMD_UNITDIR:-$prefix/lib/systemd/system}
sysusersdir=${SYSUSERSDIR:-$prefix/lib/sysusers.d}
tmpfilesdir=${TMPFILESDIR:-$prefix/lib/tmpfiles.d}
polkitdir=${POLKIT_ACTIONSDIR:-/usr/share/polkit-1/actions}
binary_dir=${BINARY_DIR:-$(CDPATH= cd -- "$(dirname "$0")/../target/release" && pwd)}
bpf_artifact_dir=${BPF_ARTIFACT_DIR:-$(CDPATH= cd -- "$(dirname "$0")/../bpf" && pwd)}
manifest=$(CDPATH= cd -- "$(dirname "$0")/../packaging" && pwd)/manifest
packaging_dir=$(CDPATH= cd -- "$(dirname "$0")/../packaging" && pwd)
# The one canonical source of every unit, sysusers and tmpfiles snippet
# (Crypto Masterplan v2 §22, H10): deploy/ at the repository root. The same
# files are embedded byte-identically into harw-install
# (`harw install --print-systemd`); there is no second copy under harw-dod/.
deploy_dir=${DEPLOY_DIR:-$(CDPATH= cd -- "$(dirname "$0")/../../deploy" && pwd)}

# DoD units installed from $deploy_dir/systemd (and stopped/disabled on a host
# uninstall). The infrastructure units (harw-infra.target, harw-auth-hub.*,
# ...) in the same directory are not part of the DoD package.
# harw-probe-netlink.service is installed but never enabled or started here and
# is not pulled in by harw-dod.target (opt-in, PL-100 WP1.8).
dod_units='harw-dod.target harw-sentinel.service harw-probe-bpf.service harw-probe-fs.service harw-probe-netlink.service harw-warden.service harw-warden.socket harw-escalator.service harw-escalator.socket'
# Files of the pre-H10 layout (the old harw-dod/packaging unit, sysusers and tmpfiles trees). Removed on
# install and uninstall so an upgraded host never keeps two unit sets.
legacy_files='systemd/harw-dod-sentinel.service systemd/harw-dod-bpf.service systemd/harw-dod-warden.service systemd/harw-dod-warden.socket sysusers/harw-dod.conf tmpfiles/harw-dod.conf'

root_path() {
	path=$1
	if [ -n "$destdir" ]; then
		printf '%s%s\n' "${destdir%/}" "$path"
	else
		printf '%s\n' "$path"
	fi
}

fail() { printf 'DoD install: %s\n' "$*" >&2; exit 2; }

require_root_for_host_install() {
	[ -n "$destdir" ] && return 0
	[ "$(id -u)" -eq 0 ] || fail 'host installation requires root; use DESTDIR for unprivileged staging'
}

ensure_dir() {
	mode=$1
	path=$2
	install -d -m "$mode" "$(root_path "$path")"
}

check_artifacts() {
	for binary in harw-sentinel harw-probe-bpf harw-probe-fs harw-probe-netlink harw-warden harw-escalator harw-dod-approve; do
		[ -f "$binary_dir/$binary" ] || fail "missing $binary_dir/$binary; build release binaries before install (do not build as root)"
		test -x "$binary_dir/$binary" || fail "binary is not executable: $binary_dir/$binary"
	done
	for object in exec.bpf.o exit.bpf.o tcp_v4_connect.bpf.o tcp_v6_connect.bpf.o manifest.json; do
		[ -f "$bpf_artifact_dir/$object" ] || fail "missing $bpf_artifact_dir/$object; build pinned BPF artifacts before install"
	done
}

render_unit() {
	source=$1
	destination=$2
	tmp=${destination}.tmp.$$
	sed \
		-e "s|@LIBEXECDIR@|$libexecdir|g" \
		-e "s|@BPFDIR@|$bpfdir|g" \
		-e "s|@SYSCONFDIR@|$sysconfdir|g" \
		-e "s|@STATEDIR@|$statedir|g" \
		-e "s|@LOGDIR@|$logdir|g" \
		"$source" > "$tmp"
	# Masterplan §40: no unresolved @PLACEHOLDER@ may reach the host.
	if grep -n '@[A-Z][A-Z_]*@' "$tmp" >&2; then
		rm -f "$tmp"
		fail "unresolved placeholder in rendered $source"
	fi
	install -m 0644 "$tmp" "$destination"
	rm -f "$tmp"
}

install_file() {
	mode=$1
	source=$2
	destination=$3
	[ -f "$source" ] || fail "packaging source missing: $source"
	install -m "$mode" "$source" "$(root_path "$destination")"
}

legacy_destination() {
	case "$1" in
		systemd/*) printf '%s\n' "$unitdir/${1#systemd/}" ;;
		sysusers/*) printf '%s\n' "$sysusersdir/${1#sysusers/}" ;;
		tmpfiles/*) printf '%s\n' "$tmpfilesdir/${1#tmpfiles/}" ;;
		*) fail "unknown legacy entry: $1" ;;
	esac
}

remove_legacy_files() {
	for entry in $legacy_files; do
		destination=$(root_path "$(legacy_destination "$entry")")
		if [ -e "$destination" ]; then
			rm -f "$destination"
			printf '%s\n' "Removed pre-H10 file: $destination"
		fi
	done
}

stop_legacy_filesystem_probe() {
	unit=harw-probe-fs.service
	command -v systemctl >/dev/null 2>&1 || fail 'systemctl is required for host installation'
	probe_state=$(systemctl show --property=ActiveState --value "$unit") ||
		fail "could not determine whether $unit is inactive"
	[ "$probe_state" != inactive ] || return 0
	systemctl stop "$unit" || fail "could not stop $unit before replacement"
	probe_state=$(systemctl show --property=ActiveState --value "$unit") ||
		fail "could not confirm $unit stopped before replacement"
	[ "$probe_state" = inactive ] || fail "$unit is still $probe_state after stop"
}

check_legacy_warden_upgrade() {
	existing_warden=$libexecdir/harw-warden
	[ -x "$existing_warden" ] || return 0
	# Pre-lock versions cannot cooperate with the maintenance lock. Require
	# inactivity even when both binaries use the current network format.
	# Never stop either service as an implicit side effect of an upgrade.
	for warden_unit in harw-escalator.socket harw-escalator.service harw-warden.socket harw-warden.service; do
		warden_state=$(systemctl show --property=ActiveState --value "$warden_unit") ||
			fail "could not confirm $warden_unit is quiescent for the Warden upgrade"
		case "$warden_state" in
			inactive|failed) ;;
			*) fail "withdraw approval access, verify independent recovery and stop both endpoints before upgrading" ;;
		esac
	done
	. "$(dirname "$0")/withdrawal.sh"
	require_withdrawal "$sysconfdir"
	format=$("$existing_warden" native-network-format 2>/dev/null) || format=
	[ "$format" != harw-nft-native-v1 ] || return 0
	"$binary_dir/harw-warden" check-legacy-network-upgrade ||
		fail "legacy Warden network state cannot be migrated safely; use the installed Warden to release active isolation before upgrading"
}

install_package() {
	require_root_for_host_install
	check_artifacts
	if [ -z "$destdir" ]; then
		check_legacy_warden_upgrade
		stop_legacy_filesystem_probe
	fi

	# Create only package-owned directories.  The persistent config itself is
	# deliberately not part of this list and is never overwritten.
	ensure_dir 0755 "$libexecdir"
	ensure_dir 0755 "$bpfdir"
	ensure_dir 0755 "$unitdir"
	ensure_dir 0755 "$sysusersdir"
	ensure_dir 0755 "$tmpfilesdir"
	ensure_dir 0755 "$polkitdir"
	ensure_dir 0750 "$sysconfdir"
	ensure_dir 0750 "$statedir"
	ensure_dir 0750 "$logdir"

	for binary in harw-sentinel harw-probe-bpf harw-probe-fs harw-probe-netlink harw-warden harw-escalator harw-dod-approve; do
		install_file 0755 "$binary_dir/$binary" "$libexecdir/$binary"
	done
	for object in exec.bpf.o exit.bpf.o tcp_v4_connect.bpf.o tcp_v6_connect.bpf.o manifest.json; do
		install_file 0644 "$bpf_artifact_dir/$object" "$bpfdir/$object"
	done

	remove_legacy_files
	for unit in $dod_units; do
		[ -f "$deploy_dir/systemd/$unit" ] || fail "deployment source missing: $deploy_dir/systemd/$unit"
		destination=$(root_path "$unitdir/$unit")
		render_unit "$deploy_dir/systemd/$unit" "$destination"
	done
	install_file 0644 "$deploy_dir/sysusers.d/harw.conf" "$sysusersdir/harw.conf"
	[ -f "$deploy_dir/tmpfiles.d/harw.conf" ] || fail "deployment source missing: $deploy_dir/tmpfiles.d/harw.conf"
	render_unit "$deploy_dir/tmpfiles.d/harw.conf" "$(root_path "$tmpfilesdir/harw.conf")"
	install_file 0640 "$packaging_dir/config.example.toml" "$sysconfdir/config.toml.example"
	install_file 0640 "$packaging_dir/escalator.example.toml" "$sysconfdir/escalator.toml.example"
	install_file 0640 "$packaging_dir/warden-isolation.example.conf" "$sysconfdir/warden-isolation.conf.example"
	install_file 0644 "$deploy_dir/polkit/org.harw.dod.policy" "$polkitdir/org.harw.dod.policy"

	if [ -z "$destdir" ]; then
		command -v systemd-sysusers >/dev/null 2>&1 || fail 'systemd-sysusers is required for host installation'
		command -v systemd-tmpfiles >/dev/null 2>&1 || fail 'systemd-tmpfiles is required for host installation'
		systemd-sysusers "$(root_path "$sysusersdir/harw.conf")"
		# The sentinel needs read access, while root retains ownership and
		# write control.  Existing config contents are never replaced.
		chown root:harw-dod-config "$(root_path "$sysconfdir")"
		chown root:harw-dod-config "$(root_path "$sysconfdir/config.toml.example")"
		if [ -f "$(root_path "$sysconfdir/config.toml")" ]; then
			chown root:harw-dod-config "$(root_path "$sysconfdir/config.toml")"
		fi
		systemd-tmpfiles --create "$(root_path "$tmpfilesdir/harw.conf")"
		systemctl daemon-reload
	fi

	if [ -f "$(root_path "$sysconfdir/config.toml")" ]; then
		printf '%s\n' "Preserved existing config: $(root_path "$sysconfdir/config.toml")"
	else
		printf '%s\n' "Installed example only; copy it to $(root_path "$sysconfdir/config.toml") and choose active_profile before enable."
	fi
	printf '%s\n' "DoD package installed${destdir:+ below $destdir}; services were not started or enabled."
}

uninstall_package() {
	require_root_for_host_install
	[ -f "$manifest" ] || fail "manifest missing: $manifest"

	# Stop and disable every shipped DoD unit before its unit file goes away:
	# the operator may have enabled harw-dod.target, the opt-in probes
	# (harw-probe-fs, harw-probe-netlink) or the Warden, and a removed unit
	# file would otherwise leave a dangling .wants symlink and a service
	# running from a deleted binary. Only an explicitly absent, inactive unit
	# can be skipped, for example when uninstalling an older package.
	if [ -z "$destdir" ]; then
		command -v systemctl >/dev/null 2>&1 || fail 'systemctl is required for host uninstallation'
		. "$(dirname "$0")/withdrawal.sh"
		require_withdrawal "$sysconfdir"
		for unit in $dod_units; do
			case "$unit" in
				harw-warden.*|harw-escalator.*)
					# A package with no installed state or active endpoints
					# has no guarded independent units to stop.
					[ "$warden_locked" -eq 1 ] || continue ;;
			esac
			if ! systemctl disable --now "$unit"; then
				if [ ! -e "$unitdir/$unit" ] && [ ! -L "$unitdir/$unit" ] &&
					unit_state=$(systemctl show -p LoadState -p ActiveState "$unit"); then
					case "$unit_state" in
						'LoadState=not-found
ActiveState=inactive'|'ActiveState=inactive
LoadState=not-found') continue ;;
						*) fail "could not stop and disable $unit; package files were retained" ;;
					esac
				fi
				fail "could not stop and disable $unit; package files were retained"
			fi
		done
		printf '%s\n' 'Stopped and disabled the installed DoD units; after a reinstall, enable observation, the Warden and opt-in probes again.'
	fi

	while IFS= read -r entry || [ -n "$entry" ]; do
		case "$entry" in
			''|'#'*) continue ;;
		esac
		case "$entry" in
			libexec/*) destination=$libexecdir/${entry#libexec/} ;;
			bpf/*) destination=$bpfdir/${entry#bpf/} ;;
			systemd/*) destination=$unitdir/${entry#systemd/} ;;
			sysusers/*) destination=$sysusersdir/${entry#sysusers/} ;;
			tmpfiles/*) destination=$tmpfilesdir/${entry#tmpfiles/} ;;
			polkit/*) destination=$polkitdir/${entry#polkit/} ;;
			config/config.toml.example|config/escalator.toml.example|config/warden-isolation.conf.example) destination=$sysconfdir/${entry#config/} ;;
			*) fail "unknown manifest entry: $entry" ;;
		esac
		rm -f "$(root_path "$destination")"
	done < "$manifest"
	remove_legacy_files

	if [ -z "$destdir" ]; then
		command -v systemctl >/dev/null 2>&1 && systemctl daemon-reload || true
	fi
	printf '%s\n' 'Removed manifest-owned DoD files; configuration, state, logs, runtime data, and accounts were preserved.'
}

case "$action" in
	install) install_package ;;
	uninstall) uninstall_package ;;
	*) fail "usage: install.sh [install|uninstall]" ;;
esac
