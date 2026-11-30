# U1 / deployment

## Android
Add Terminal beside Cloud Files in main navigation; reuse ServerProfile/source management and authenticated connection selection, but own grant state. UI states: unavailable, grant required, connecting, attached, detached, revoked, exited, lost. Node/account label stays visible. Multiple windows keyed by node + identity + terminal ID + generation. Route switch invalidates old callbacks; no auto-resubmit. Service owns connection/attachment independently of Activity. Foreground notification and Android lifecycle review; explicit disconnect vs detach. Separate command composer target from session owner, stream result, cancel, optional share result to chat. UniFFI immutable typed snapshots plus bounded I/O callbacks; never duplicate auth logic in Kotlin.

## CLI/TUI/SDK
New CLI command family proposed: harw terminal list/open/attach/close with explicit host alias; harw command run --host for operator execution; no syntax committed until CLI review. Reuse known node alias pin and explicit profile. TUI remote terminal overlay separate from agent chat/approvals; local raw mode restored on error/panic/drop. SDK exposes typed ports and capability state, not privileged execution. Existing harw-mobile-term remains compatible.

## DoD Security Center
Use harw-dod-client and existing TUI dod_view; expose scoped read-only status, findings, sensors, incident timeline and process/job linkage via typed service. Add negotiated security read capability, not generic manage/observe. Correlate NodeId, tenant, device, session/terminal/work ID, boot and cgroup kernel ID via trusted server-owned mapping; unknown association stays unknown. Application event metadata does not substitute for kernel evidence. No cross-tenant raw host findings by default. Defense proposal view separately trusted; no mobile signing in first slice.

## Deployment
Default disabled, Linux first. Separate non-root process/account and cgroup delegation for terminal service; no CAP_SYS_ADMIN just to open PTY. Root-owned config and private state; exact allowed OS account mapping and no default root login. Independent systemd units/sandbox review, doctor shows installed/configured/running/ready/admitted individually. Explicit operator enable and revoke, clean uninstall/rollback. Existing Onion chat/files unaffected. No changes to Warden service authority from terminal features. Do not publish APK or deploy to live servers before V1.
