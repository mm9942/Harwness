#!/bin/sh
set -eu

action=${1:?usage: service.sh enable|enable-warden|disable|restart|status|logs|smoke}
systemctl_bin=${SYSTEMCTL:-systemctl}
config=${CONFIG:-${SYSCONFDIR:-/etc/harw-dod}/config.toml}

require_root() {
    if [ "$(id -u)" -ne 0 ]; then
        printf '%s\n' "service action '$action' requires root (use sudo explicitly)" >&2
        exit 2
    fi
}

case "$action" in
    enable)
        require_root
        "$(dirname "$0")/check-config.sh" --config "$config"
        "$systemctl_bin" daemon-reload
        "$systemctl_bin" enable --now harw-dod.target
        printf '%s\n' 'Observation target enabled and started. Independent Warden activation unchanged.'
        ;;
    enable-warden)
        require_root
        . "$(dirname "$0")/withdrawal.sh"
        guard_warden_activation
        directory=${SYSCONFDIR:-/etc/harw-dod}
        marker=$directory/warden.enable
        test ! -L "$directory"
        test -d "$directory" || install -d -m 0750 "$directory"
        test ! -L "$marker"
        if [ -e "$marker" ]; then
            test -f "$marker"
        else
            # Exclusive creation preserves any concurrent operator marker.
            (umask 022; set -C; : > "$marker")
        fi
        "$systemctl_bin" daemon-reload
        "$systemctl_bin" start harw-warden.socket
        "$systemctl_bin" is-active --quiet harw-warden.socket
        printf '%s\n' 'Warden opt-in present and static socket active. Policy effect requires independent readback.'
        ;;
    disable)
        require_root
        . "$(dirname "$0")/withdrawal.sh"
        require_withdrawal "${SYSCONFDIR:-/etc/harw-dod}"
        "$systemctl_bin" disable --now harw-dod.target harw-sentinel.service harw-probe-bpf.service harw-probe-fs.service
        if [ "$warden_locked" -eq 1 ]; then
            "$systemctl_bin" stop harw-escalator.socket harw-escalator.service
            "$systemctl_bin" stop harw-warden.socket harw-warden.service
            printf '%s\n' 'Independent services and sockets stopped. Warden opt-in unchanged.'
        fi
        ;;
    restart)
        require_root
        "$(dirname "$0")/check-config.sh" --config "$config"
        "$systemctl_bin" daemon-reload
        "$systemctl_bin" restart harw-dod.target
        ;;
    status)
        "$(dirname "$0")/check-config.sh" --config "$config" || true
        "$systemctl_bin" --no-pager status harw-dod.target harw-sentinel.service harw-probe-bpf.service || true
        "$systemctl_bin" --no-pager status harw-warden.socket harw-warden.service harw-escalator.socket harw-escalator.service || true
        printf '%s\n' 'Activation alone cannot verify policy effect or outstanding holds.'
        ;;
    logs)
        exec journalctl --no-pager -u harw-sentinel.service -u harw-probe-bpf.service -u harw-probe-fs.service -u harw-probe-netlink.service -u harw-warden.service -u harw-escalator.service
        ;;
    smoke)
        if [ "${SMOKE_CONFIRM:-0}" != 1 ]; then
            printf '%s\n' 'smoke is an explicit live action; rerun with SMOKE_CONFIRM=1 make -C harw-dod smoke' >&2
            exit 2
        fi
        require_root
        "$systemctl_bin" is-active --quiet harw-dod.target
        printf '%s\n' 'Target is active. Run the documented temporary-cgroup/IPv4+IPv6 scenario separately; no firewall or Warden action is performed by this helper.'
        ;;
    *)
        printf '%s\n' "unknown action: $action" >&2
        exit 2
        ;;
esac
