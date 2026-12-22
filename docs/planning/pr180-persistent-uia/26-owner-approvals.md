# 26 — Owner approvals: device access requests on the phone, in the TUI and in one short command

Status: PLANNED; read from the source at 178d986b plus uncommitted edits by other teams, so line numbers may shift. Nothing here was built or run.

Owner intent, 22 December 2026: the rights of an owner device last until they are revoked. For every other device the owner sets the duration and approves or renews it from an owner device. A request reaches the owner phone as a notification and appears by itself as a question in the TUI. Adding a device must work without a complex server command.

## OA0 — Causes

- A device role never ends today: the registry line has no date (`harw-node-listener/src/identity.rs`). The 24 hours belong to the separate permission for the personal assistant (`harw-cli/src/personal_uia_grant.rs`, `harw-session-host/src/uia_grants.rs`).
- When that permission ends, the gateway treats it like one that never existed. Nobody is told, and no client can ask for, list, approve or renew access.
- Adding a device makes the running gateway refuse all devices until it restarts, because the peer policy goes stale with its key file (`harw-cli/src/session_serve_remote.rs`).
- The app decoder accepts server profiles only, and neither the app nor a command can show the server profile as a QR code.

## OA1 — Decisions

- One durable, deduplicated request list on the gateway. Phone, TUI, the short command and the existing admin page answer the same list. There is no second mechanism.
- An approval records exactly what was reviewed, once. The gateway applies it. A renewal never grants more than was shown, and ended access stays ended until an owner approves.
- A device cannot approve itself or raise its own role. From a phone the highest role that can be given is maintainer. An owner device is still added on the server.
- Default duration for observer, operator and maintainer devices: 30 days, changeable per role and per approval, including "until revoked".
- The end of a role lives in its own file beside the registry, so that older gateways still read the registry. An older gateway ignores these ends: check them before any rollback.
- Notifications carry no private content. They work without Google push through the background connection, a start after reboot and a periodic check. Android may delay that check.
- The draft remote grant with a fixed 24-hour limit in `harw-protocol/src/uia/devices.rs` loses its granting part before it is connected.
- Settings and provider management in general stay outside this plan and belong to PR 181.

## OA2 — Coding packages

| Package | Result | After | Files |
| --- | --- | --- | --- |
| OA-1 | Wire method and host entry for device access requests | none | `harw-protocol/src/device_access.rs`<br>`harw-protocol/src/lib.rs`<br>`harw-protocol/src/session_port.rs`<br>`harw-session-ws/src/dispatch.rs`<br>`harw-session-remote/src/port.rs`<br>`harw-session-host/src/host/device_access.rs`<br>`harw-session-host/src/lib.rs`<br>`harw-session-host/src/host.rs` |
| OA-2 | Host-enforced end of a device role | none | `harw-node-listener/src/identity.rs`<br>`harw-node-listener/src/identity/role_terms.rs` |
| OA-3 | Durable request list, owner-set durations and assistant renewal | OA-1, OA-2 | `harw-cli/src/device_access.rs`<br>`harw-cli/src/device_access/ledger.rs`<br>`harw-cli/src/device_access/terms.rs`<br>`harw-cli/src/device_access/assistant.rs`<br>`harw-cli/src/device_access/tests.rs`<br>`harw-cli/src/lib.rs`<br>`harw-cli/src/personal_uia_grant.rs`<br>`harw-cli/src/admin/membership.rs`<br>`harw-cli/src/cli/uia.rs`<br>`harw-cli/src/session_serve_remote/personal_uia.rs`<br>`harw-session-host/src/uia_grants.rs`<br>`docs/guides/personal-device-access.md` |
| OA-4 | Add devices without a gateway restart and mount the request list | OA-1, OA-2, OA-3 | `harw-cli/src/session_listener.rs`<br>`harw-cli/src/session_serve_remote.rs`<br>`harw-cli/src/session_serve_remote/device_join.rs`<br>`harw-cli/src/session_serve_remote/plan_status.rs`<br>`harw-cli/src/session_serve_remote/uia_model_owner.rs`<br>`harw-cli/src/session_serve_remote/owner_placement.rs`<br>`harw-cli/src/session_serve_remote/agent_tools.rs`<br>`harw-cli/src/session_serve_remote/dod_wake/policy.rs`<br>`harw-cli/src/admin/enroll.rs` |
| OA-5 | Admin page uses the same request list | OA-1, OA-2, OA-3, OA-4 | `harw-cli/src/admin/web.rs` |
| OA-6 | Question in the TUI | OA-1, OA-3, OA-4 | `harw-tui/src/app/access_prompt.rs`<br>`harw-tui/src/app/mod.rs`<br>`harw-tui/src/app/hosted.rs`<br>`harw-tui/src/hosted/mod.rs`<br>`harw-tui/src/hosted/driver.rs`<br>`harw-tui/src/choice_dialog.rs`<br>`harw-tui/src/runtime_root.rs`<br>`harw-tui/src/lib.rs`<br>`harw-tui/src/i18n.rs`<br>`harw-tui/src/locales/device_access.json`<br>`harw-cli/src/chat.rs`<br>`harw-cli/src/chat/access_source.rs`<br>`harw-cli/src/attach_cmd/hosted/in_process.rs`<br>`harw-cli/src/personal_uia_capabilities.rs` |
| OA-7 | One short command for requests and new devices | OA-1, OA-2, OA-3, OA-4, OA-6 | `harw-cli/src/cli/node.rs`<br>`harw-cli/src/device_cmd.rs`<br>`harw-cli/src/device_cmd/requests.rs`<br>`docs/cli.md`<br>`docs/setup/personal-uia-inspection.md`<br>`docs/setup/personal-uia-chat.md` |
| OA-8 | Phone core: requests and codes | OA-1 | `mobile/rust/src/core.rs`<br>`mobile/rust/src/core/device_access.rs`<br>`mobile/rust/src/lib.rs`<br>`mobile/rust/src/qr/mod.rs`<br>`mobile/rust/src/qr/enrollment.rs`<br>`mobile/rust/src/qr/profile.rs`<br>`mobile/rust/src/qr/tests.rs` |
| OA-9 | Phone: add a device by QR code | OA-1, OA-5, OA-8 | `mobile/android/app/src/main/kotlin/dev/harw/mobile/EnrollmentScanner.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/DeviceJoinGuide.kt`<br>`mobile/android/app/src/main/res/values/device_join_strings.xml`<br>`mobile/android/app/src/main/res/values-de/device_join_strings.xml`<br>`mobile/android/app/src/main/res/values-es/device_join_strings.xml`<br>`mobile/android/app/src/main/res/values-fr/device_join_strings.xml`<br>`mobile/android/app/src/test/kotlin/dev/harw/mobile/DeviceJoinTest.kt` |
| OA-10 | Phone: requests screen, notification and check while the app is closed | OA-1, OA-3, OA-4, OA-8, OA-9 | `mobile/android/app/src/main/AndroidManifest.xml`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/AccessRequestsActivity.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/AccessRequestsScreen.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/AccessRequestAlerts.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/AccessRequestCheckJob.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/ConnectionBootReceiver.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/ConnectionScreen.kt`<br>`mobile/android/app/src/main/kotlin/dev/harw/mobile/HarwConnectionService.kt`<br>`mobile/android/app/src/main/res/values/device_access_strings.xml`<br>`mobile/android/app/src/main/res/values-de/device_access_strings.xml`<br>`mobile/android/app/src/main/res/values-es/device_access_strings.xml`<br>`mobile/android/app/src/main/res/values-fr/device_access_strings.xml`<br>`mobile/android/app/src/test/kotlin/dev/harw/mobile/AccessRequestsTest.kt` |

## OA3 — Only a real run can show this

- The background connection survives on the phone overnight and in battery saving mode, and the service may start after a reboot.
- The periodic check completes an onion connection within its time limit.
- The large QR code of a new phone, which holds a 1952-byte key, scans reliably from screen to screen.
- Other connections and a running answer stay alive while a device is added.
- A message under way at the moment of a renewal can be refused once, because the permission gets a new revision.

## OA4 — Open owner questions

- Is a default of 30 days right for devices that are not owner devices?
- Shared memory facts, persona learning, contact rules and security-centre permissions on such devices are separate consents and still end after 24 hours. Should they follow the same duration setting?
