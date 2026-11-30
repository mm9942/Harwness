# Onion terminal service

The Linux terminal requires explicit composition. A gateway built with the `onion-terminal` feature selects a root-owned terminal broker configuration through `HARW_ONION_TERMINAL_CONFIG` and an enabled embedded Onion listener. The broker binds to the node ID proved by that listener. It accepts a session only through an authenticated Onion connection with a current separate terminal grant.

## Trusted startup configuration

The broker configuration is a JSON object with `node`, `state_dir`, `grant_file` and `profiles`. Each entry in `profiles` supplies `id`, `account` (the displayed OS account), `launcher_uid` and `socket`. Use a distinct non-root UID per profile, separate from the gateway's UID. The gateway state directory must already exist, be canonical, be owned by the gateway UID, and grant no group or other access.

The separate grant file is a JSON object with increasing `revision` and `grants`. Each grant has `profile`, `expires_unix_secs` and `identity`. The identity contains `tenant`, `device`, `peer_node`, `key_fingerprint` (a JSON array of 32 decoded BLAKE3 key fingerprint bytes) and `node` (the target). Amend the grant file atomically and increment its revision to fence existing terminal sessions. Device enrollment, the device key pin, and grant membership are all required.

Run `harw-terminal-launcher --config <path>` as the selected profile UID. Its JSON configuration has `uid`, `gateway_uid`, `account`, `program`, `args`, `workspace`, `cgroup_root`, `state_dir`, `socket` and `trampoline`. The program and trampoline must be canonical, root-owned immutable paths. `harw-job-exec` supplies the trampoline. Both JSON startup files and the grant file require root-owned, non-writable parent directories and regular, non-writable files. The launcher workspace and state directory each require a canonical directory owned by the launcher UID with private permissions. Place the socket in a dedicated directory accessible to the gateway. The socket is mode `0660` and both processes check the configured peer UID with `SO_PEERCRED`.

The launcher requires a delegated cgroup v2 subtree with CPU, memory and process controllers. Place the launcher in a management leaf so it can enable these controllers on the execution subtree. The launcher checks actual child placement, native `cgroup.kill`, pidfd, PTY setup, narrow Landlock ABI V6 enforcement and seccomp before serving. It manages a per-job leaf with 512 MiB memory, one CPU and 64 task limits. Each shell has access to its workspace, system executables and its own terminal. It runs with a fixed environment and a restricted syscall set that excludes network sockets and host process control. Linux x86-64 is the kernel-tested target. A launch that cannot prove the required controls fails closed.

## Terminal links and recovery

Use a separate Terminal-purpose Arti circuit and the fixed `/v1/terminal-ws` path with subprotocol `harw.terminal.v1` over the authenticated node transport. Session and Files routes retain their own circuits and grant decisions. PTY bytes are bounded and kept in the gateway's in-memory ring for live delivery. Recovery journals contain metadata only.

A broker restart closes lease sockets. The launcher kills and reaps their exact owned cgroups, or recovers a matching owned cgroup from its private journal after its own restart. The broker reports a prior live session lost only after receiving cleanup proof from the same launcher custody or detecting a different system boot. Existing PTYs cannot be reattached after a broker restart.

Applications carrying terminal WebSocket bytes select `harw-session-ws/terminal-wire` in every build profile. This compiles payload and close-frame debug logging out of the locked WebSocket dependency by capping the `log` facade at INFO. Project `tracing` remains available for terminal lifecycle metadata.
