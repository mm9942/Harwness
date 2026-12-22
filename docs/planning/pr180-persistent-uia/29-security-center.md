# Security area of the app (PR 180) - final plan

Basis: source at HEAD b34bae7d plus uncommitted edits of other teams. Nothing was built, run or tested. Line numbers move while others edit; the names count.

`K` = `mobile/android/app/src/main/kotlin/dev/harw/mobile`, `R` = `mobile/android/app/src/main/res`.

## Result for the user

- **Clear screens (D1).** Overview starts with one plain sentence. The tabs are one slim row. Technical data is one tap deeper. Red means "act now" and nothing else.
- **Honest warnings (D2).** A warning says what is wrong, since when, what it means and what to do. It can be dismissed. A small status line stays on every tab, and the warning returns only when the state changes or gets worse.
- **Missing sensors (D3).** A sensor the device does not have is grey and listed under Sensors as "Not available on this device" or "Not configured".
- **Origin (D4).** Every report and incident shows what is known about its source, each fact marked "observed", "derived" or "not known, because ...".
- **Older incidents (D5).** The server keeps its own history. The app pages back to the oldest entry.
- **Swiping (D6).** A swipe moves between the security tabs. Back from Overview goes to Cloud. After Inbox nothing follows.

## What is wrong today

| Wish | Cause in the source |
| --- | --- |
| D1 | `DodScreen` puts the node row, two rows of tab buttons, the source card and the red block above every tab (`K/DodScreen.kt:465-505`, `DodSectionSwitcher`, `DodSourceCard`, `DodSourceNotice`). |
| D2 | Only `source_current` and `coverage_gap` reach the app (`harw-protocol/src/dod.rs:512`). The reason and the start exist in `DispatcherFollow` (`harw-runtime/src/dod_watch/progress.rs:19-90`) but have no wire type. If the dispatcher cannot save its own state, the whole security read fails (`dod_watch.rs:2184`, `dod_watch/owner.rs:999`), so the app cannot even say that it stopped. |
| D3 | `DodSensorCard` colours every sensor that is not `bound` red; missing sensors count as "attention". The `NotPresent` state now exists (`harw-protocol/src/dod.rs:110`). |
| D4 | The listener sensor exports only port and inode (`harw-dod-listener/src/procnet.rs:137`). Address and socket user are in the parsed line but dropped. If a service listens on IPv4 and IPv6, `attribute_provenance` (`harw-sentinel/src/findings.rs:1414`) counts two matches for one finding and clears user, cgroup and dispatch origin. That creates "unattributed" rows, and one such row makes the open incident count unavailable (`dod_watch.rs:2264`). |
| D5 | The app builds incidents only from journal rows with an incident number. In notify mode the dispatcher never groups, so 48 stored events give 0 incidents. The journal holds at most 256 rows. |
| D6 | The only swipe handler knows Local, Cloud and DoD (`K/MainActivity.kt:1849-1865`). |

## Principles

1. One meaning per colour. Red: action needed now. Amber: worth a look, or catching up. Green: working. Neutral: information, past events, not available.
2. A plain sentence comes first, technical data one tap deeper.
3. Nothing is guessed. An unknown fact has a reason. A fact that does not apply is left out.
4. Dismissing hides the box, never the state.
5. No new privileges on servers. The terminal and web clients keep working unchanged.

## Wire

One feature, `DOD_HISTORY_V1 = "dod_history_v1"`, covers both new request fields. It is offered only to clients that hold the DoD read right and is refused on overview, assignment and assistant channels.

**Request** (`SnapshotRequest`, which rejects unknown fields): `include_origin: bool` and `history: Option<HistoryRequest { before: Option<HistoryCursor> }>`. Both are left out of the JSON when empty. They are not allowed together with `assignments_only` or `receipt_request_id`. Assistants never set them.

**Origin** (`dod/origin.rs`), as `FindingRow.origin` and `IncidentEntry.origin`:

- `FindingOrigin { facts (max 16), first_seen_unix, occurrences }`
- `OriginFact { kind, value, certainty, reason }`
- kind: `host`, `sensor`, `user`, `process`, `service`, `container`, `port`, `protocol`, `bind_address`, `remote_address`, `path`, `unknown`
- certainty: `observed`, `derived`, `unknown`
- reason: `no_permission`, `process_ended`, `not_reported`, `several_sources`, `withheld`, `unverified_source`, `other`
- `value` is present exactly when certainty is not `unknown`; `reason` exactly when it is.

`FindingAttribution` stays as it is. It already carries the user number and the short process name of some reports (`dod/attribution.rs`).

**Dispatcher state** (`dod/follow.rs`), as top-level `Snapshot.follow`, present on every ordinary operator read, also without an inbox:

- `DispatchFollow { state, reason, since_unix, past_gap, gaps_total, skipped_lines_total }`
- state: `following`, `waiting`, `stopped`, `unknown`; reason: `state_not_durable`, `run_unsettled`, `source_refused`, `other`
- `PastGap { at_unix, closed_unix, reason, skipped_lines, missing_rows }` with reason `missing_rows`, `unreadable_line`, `legacy_coverage`, `unrecorded`, `other`. `closed_unix` empty means the gap is still being caught up.

**History** (`dod/history.rs`), as `Snapshot.history`:

- `HistoryPage { rows (max 32), next_before, cursor_lost, total, oldest_unix, unreadable_lines, complete }`
- `IncidentEntry { id, kind, incident_id, rule, severity, summary, first_unix, last_unix, reports, findings (max 16), outcome, origin }`; kind: `group`, `repeated`, `single`

**Size.** One session message is at most 1 MiB (`harw-session-ws/src/limits.rs:19`), less than the 2 MiB of the owner socket (`dod_watch/owner.rs:54`). Therefore all finding origins together take at most 96 KiB and one history page, including its origins, at most 128 KiB. If the encoded answer still exceeds 768 KiB, the server drops origins of the oldest rows first and then shortens the history page. Reports and warnings are never dropped for this.

## Dispatcher state on the server

- A dispatcher that cannot save its state answers reads with `inbox: None` and `follow.state = stopped`. The owner service sends `Ready` and serves snapshots. It shows no questions, answers or receipts, and refuses `Prepare` with `Unavailable`, checked again under the live lock.
- **New gateway, old owner service:** the old service does not answer an unknown field with an error. It closes the connection (`dod_watch/owner.rs`, `Err(_) => ()`). The gateway therefore retries exactly once, without the new fields, when the peer closes after a valid `Ready` and before any reply byte. It remembers this for that service's `generation` value. Timeouts and other errors are not retried. Reads change nothing, so the retry is safe.

## Origin on the server

1. **Sensor.** The listener sensor adds `endpoint { protocol, address, socket_uid, owner }` to its event in memory. The field is `#[serde(skip)]`, so stored evidence, digests and the probe protocol stay byte-identical and a rollback is safe. The program name is read with the process start time checked before and after. `owner` is `no_permission` if at least one process descriptor directory was refused during the scan, otherwise `not_found`.
2. **Rule.** `listener-new` uses the real protocol and bind class. One finding for IPv4 and IPv6 keeps its user and service, because distinct ports are counted, not events. The stored history stays at format version 1; a higher version would be refused and every known port reported again. Old entries (protocol and bind unknown) keep matching until they have matched once.
3. **Export.** Each line gets an optional top-level `origin`. Schema numbers do not change; readers ignore unknown top-level fields. A line that would exceed 16 KiB drops the origin.
4. **Projection.** Only for operator reads that ask for it.

| Fact | Source | Certainty |
| --- | --- | --- |
| Host, sensor | verified export | observed |
| Port, protocol, bind address | listener endpoint | observed |
| Remote address | destination in the evidence card (outgoing connections only) | observed |
| User | socket or process user number; name from `/etc/passwd`, shown as "name (uid N)" | observed |
| Process | process name with start-time check, or existing attribution | observed |
| Service, container | cgroup path (`*.service`, `libpod-`, `docker-`, `crio-`) | derived |
| File path | evidence card | observed |
| Anything an old line lacks | - | unknown, `not_reported` |

The user of a port is the owner of the socket. That is not proof of which program opened it, and the app says so in the details.

## History on the server

- A private file `history.v1` in the owner's state directory, written atomically, at most 512 entries and 4 MiB. The oldest entry leaves first.
- **Its own follower.** It keeps its own position in the export and reads from the same verified captures. A crash between two saves loses nothing and counts nothing twice. It also continues while the dispatcher is stopped.
- An entry is a dispatcher group, else the same activity (deduplication key plus boot), else a single report. The app says "single report" or "repeated". "Incident" is used only for real groups.
- On first start the worker fills it once from the retained export, including rotated files, without delaying the service start. Journal rows whose report is gone become entries marked "details no longer stored".
- Damaged lines are skipped and counted. A failed write never stops the dispatcher; the page says it is incomplete. A damaged history file is renamed to one fixed aside name, never silently overwritten.
- The private incident store of the assistants (`dod_watch/incident.rs`) is not used for the app.

## App

### State and warnings

`dodSourceStates(snapshot, now)` returns all current problems, worst first. One notice slot shows the worst as its headline and the others below it.

| State | Colour | Text |
| --- | --- | --- |
| Working | green | "Reports are being evaluated." |
| Starting, or waiting under 5 minutes | neutral | "Waiting for the next check." |
| Waiting over 5 minutes | amber | since when; what it means |
| Waiting over 1 hour | red | since when; what to check on the server |
| Stopped | red | since when, why, "sensors may still record", what to do |
| Sensor report outdated | amber, red after 1 hour | since when, what to check |
| Older reports being caught up (gap open) | amber | "Older reports are still being evaluated." |
| Closed gap | neutral, history only | "Between X and Y, N lines could not be read. New reports are fine." |
| Not installed | neutral | how to set it up |
| Old server without reasons | amber | "The server does not say why or since when." |

- **Dismiss** stores kind, reason, start time and rank, encrypted, per profile and server. The status line stays on every tab and reopens the notice.
- It **returns** with another kind, reason or start time, or a higher rank. The same kind and reason with a new start time stays dismissed for one hour, so a service that restarts in a loop does not nag. The entry is deleted once the state is working again.
- A phone notification for a red state follows the same rule.
- An unreadable store means nothing is dismissed.

### Screens

- **Overview:** one sentence ("Everything is working", "Worth a look", "Act now", "Not known"), then rows that lead to the tabs, the newest reports, other servers, notification settings and protection actions.
- **Sensors:** groups in this order: needs attention, working, not configured, not available.
- **Findings:** cards with a plain title and meaning. Search also matches the origin.
- **Origin block** "Where does this come from?": program or service, container, user, addresses and port, path, computer, sensor, rule. Unknown facts are grouped by reason.
- **Incidents:** newest first, "Show older" down to the oldest stored entry, details with origin and timeline.
- **Decisions and Inbox:** open questions first, in plain words, with the effect of each answer and the expiry. Answer checks, confirmation and device unlock do not change.

### Swiping

| On | Swipe back | Swipe forward |
| --- | --- | --- |
| Overview | Cloud | Sensors |
| Sensors, Findings, Incidents, Decisions | previous tab | next tab |
| Inbox | Decisions | nothing |
| Cloud | Local, as today | Security, Overview |

In the alert dialog and the wake screen, back from Overview does nothing. Horizontally scrolling content takes the gesture first, also at its end. One gesture moves one tab. TalkBack uses the tab row. The system back action does not change.

## Special cases

| Case | Behaviour |
| --- | --- |
| Old server, new app | No new fields are sent. Pages use journal, loaded reports and existing attribution. The app says what the server does not report. |
| New server, old app or terminal | Extra answer fields are ignored. |
| Export rotated while paging | `cursor_lost`; the app goes to the newest page and says so. |
| Unverified or unstable export | History does not advance. Origin says `unverified_source`. |
| Clock set back | Order follows recording. No negative ages. |
| Two servers or profiles | Status, dismissals and history never mix. |
| Sentinel rolled back | The old version does not know the new keys and reports known ports once. |
| Very long or hostile text | Bounded, escaped, shown as plain text. |

## Privacy

Names, addresses and paths travel only over the authenticated security read channel, to devices with that right. They never enter the text log, notifications, the multi-server overview or assistant views.

## Honest limits

- The sentinel runs without root (`deploy/systemd/harw-sentinel.service`). It can usually read user, address and port of another user's socket, but not its program. The app says why. This must be checked on the test server.
- No sensor reports remote addresses of incoming connections. That would be a new sensor.
- Existing reports get no address or protocol afterwards. Reports older than the export and the journal are gone.
- The origin in the export is protected by ownership of the export file. The record digest does not cover it.
- Once the protocol is known, new TCP ports in the random port range count as high (low today) unless only the server itself can reach them. UDP ports in that range are grouped.

## Packages and order

| Package | After | Waits for other teams |
| --- | --- | --- |
| sec-wire | - | dod-absent-sensors, dispatcher-recovers, live-reply-host |
| sec-negotiation | sec-wire | live-reply-host |
| sec-listener-facts | - | dod-absent-sensors |
| sec-listener-rules | sec-listener-facts | - |
| sec-origin-export | sec-listener-rules | dispatcher-recovers |
| sec-origin-projection | sec-wire, sec-origin-export | dispatcher-recovers, dod-absent-sensors |
| sec-history-reader | sec-origin-export | - |
| sec-incident-history | sec-origin-projection, sec-history-reader | - |
| sec-bridge | sec-wire, sec-negotiation | dod-absent-sensors |
| sec-app-look | - | - |
| sec-app-split | sec-bridge, sec-app-look | dod-assignment-clients |
| sec-app-notice | sec-app-split | follow-up queue |
| sec-app-sensors | sec-app-split | dod-absent-sensors |
| sec-app-overview | sec-app-notice, sec-app-sensors | - |
| sec-app-findings | sec-app-split | - |
| sec-app-incidents | sec-app-notice, sec-app-findings | - |
| sec-app-decisions-inbox | sec-app-findings | dod-assignment-clients |
| sec-app-swipe | sec-app-notice, sec-app-incidents | follow-up queue |
| sec-close | sec-incident-history, sec-app-overview, sec-app-incidents, sec-app-decisions-inbox, sec-app-swipe | the holder of `docs/setup/dod.md` |

Files that several packages change are always in one dependency chain, so no two packages edit the same file at the same time.

dispatcher-recovers is still being written: `dod_watch.rs:1458` uses `unsealed` and `damaged` from `harw-dod-client/src/findings.rs`, which does not have them yet. The export and history packages reuse those fields and start afterwards.

## Decisions for the owner

1. No additional right for the security service to see programs of other users. Default: no.
2. A new port that only the server itself can reach counts as low. Default: yes. Ports reachable from outside, or with an unknown address, stay high.
3. Service and container names, addresses, user names, file paths and the program name of a port are sent to the phone over the secured connection. Default: yes. Paths are deliberately withheld today.

## Done when

1. Each tab shows its own content on the first screen, in four languages and with large font.
2. A stopped dispatcher says since when, why and what to do, also when it cannot save its own state. After dismissing, the status line stays; the warning returns on a change.
3. On a virtual machine without a thermal sensor nothing is red because of it, and Sensors lists it as not available.
4. A new open port shows user, address, port and program, or the reason why the program is not known.
5. On a server that only notifies, every stored event is reachable, down to the oldest.
6. Swiping follows the table, also in the header, with TalkBack and over horizontal lists.
7. An old server with a new app, and the reverse, show useful pages.
8. No name, address or path appears in the text log or in a notification.

## Corrected during the control

- A stopped dispatcher would never have been shown, because the whole read failed.
- The fallback for an old owner service waited for a refusal that never comes.
- Answers could have exceeded the 1 MiB session message limit.
- A crash between two saves could have left holes in the history.
- A gap still being caught up was treated as past.
- Two problems at once would have shown only one.
- The IPv4 and IPv6 double count was confirmed as a cause of missing origins.
- Three string file names were wrong, and several files with affected test data were missing from the work orders.
