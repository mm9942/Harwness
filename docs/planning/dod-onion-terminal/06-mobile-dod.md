# Mobile DoD Security Center — M1–M8

Status: DRAFT design and historical baseline; see 05-verification.md for committed implementation slices and pending verification.
Pinned review: 3bc6815dff7f3a94d4dd7eec04e6a121c5c1420e (PR #177).
Owner request: DoD notifications on Android, a dedicated DoD tab in the main
navigation beside Local / Cloud, inspect all sensors, observe decisions,
respond to questions. This extends U1 and PL-100; it is not permission to
activate enforcement or weaken the independent approver.

## 1. CURRENT evidence

- Android MainActivity.kt:1108–1180 renders the existing Local/Cloud
  BackendSwitch with viewLocal: Boolean; SessionHomeScreen consumes workspace
  state. HomeNavigation.kt:3–46 defines the existing floating shortcuts.
  Neither is a third security destination yet.
- HarwConnectionService.kt:38–73 and 316–390 tracks session approval/turn-end
  transitions per backend/profile/generation, uses private notifications and
  immutable explicit PendingIntents. Initial snapshot is not a durable event
  inbox. HarwApplication owns long-lived connection objects.
- HarwPush.kt:1–33 subscribes to an update topic and only handles type=update;
  app/build.gradle.kts:9–10,126–127 includes optional Firebase config and
  messaging. AndroidManifest already declares POST_NOTIFICATIONS. There is
  no per-device DoD notification producer or registration contract evidenced
  here; do not put security alerts on the shared update topic.
- harw-dod-client/src/status.rs and health.rs:45–213 provide status,
  installation, units, Warden state, health, timestamp, sensor readings,
  error counts, IPC counters and Landlock outcome. Read paths can be
  unverified/unreadable; no zero-filled healthy inference. Health reader
  does not expose every producer field; compare exporter/reader schemas.
- harw-tui/src/dod_view.rs consumes status, sensors and findings via existing
  read operations. Reuse typed client data/verification rather than parsing
  TUI output. PL-100 §2.4 currently limits remote channels to these reads.
- harw-dod-dispatch/src/dispatcher.rs:342–480,1370–1440 already defines
  Notify, AskUser, AskWithdrawn, EnqueuedTriage, Grouped, Merged, Dropped,
  Starved and AskAnswer::{Allow,TreatAsLow,TreatNormally}. resolve_ask is
  one-shot, uses retained original finding, prunes expired asks. It does
  not persist signed allowlists and does not authorize Warden actions.
- harw-core-bridge/src/security_verdict.rs:1–90 accepts digest-bound,
  sanitized model verdicts; harw-session-store/src/dod_verdict.rs owns
  private chained verdict segments and retention. Model output never
  becomes an operator decision. DodWatch production consumer remains
  PL-100 WP2.2–2.5 work.
- PL-100 WP3.2/3.3 independently owns Escalator, polkit approval, proof
  construction, replay protection, Warden verification. Mobile view cannot
  be a substitute for that authority.

## 2. UI target

Replace top-level boolean navigation with HomeDestination { Local, Cloud,
Dod } and preserve last selected work backend separately. DoD is not a
third agent backend. Choosing it never disconnects the other sources,
changes the selected session owner, starts a local Sentinel, or grants
host observation. Keep back stack and per-window state; background
notifications open a scoped DoD destination even if a chat is active.

Navigation: [ Local | Cloud | DoD (pending count) ]. DoD has node selector
(All authorized nodes / selected enrolled node), overview, Sensors,
Findings, Incidents, Decisions, Inbox. Audit and settings as drill-downs.
Overview: connection freshness, health coverage, severity counts, open
incidents, waiting answers, containment status. Scope per host and show
aggregation coverage. A disconnected node remains in the list as stale,
not secure. No status count for unauthorized nodes. Sensor detail: observed
value only where explicitly exported, unit, last poll and last success,
read/errors/drops, capability, configured state, data provenance,
degradation reason, bounded history. Do not claim real-time sampling where
only health snapshots exist. Group sensor families CPU/memory/thermal/GPU/
block I/O, process/cgroup, network/listeners/egress, integrity/files,
container, advisory, IPC/probes and sandbox health. Disabled/unsupported/
not installed/unknown/retrying/degraded/stale are distinct. Missing sensors
come from a trusted inventory of expected/configured capability; do not
invent measurements for unregistered sensors. Detail links to findings.

Finding card: observed fact, severity, hardness, source, timestamp, node,
record digest verification and correlation (only server-verified linkage
to session/work/terminal/cgroup). Incident timeline shows original events,
rules, triage queue/role, model classification and bounded rationale
(explicitly model-authored), human answer, independent proposal and
enforcement outcome/readback. Model disagreement and failed triage stay
visible. Keep original severity and observation even after human label.
Decisions view separates queued/running/failed/accepted verdict, operator
answer, approval pending/denied/expired, execution/verification failure,
verified containment and verified release. Do not infer success from
proposal, signed proof, accepted request or transport acknowledgement.
Security detail text rendered inert/plain, escaped, no automatic links,
shell commands or model context. No raw secrets in Compose previews.

## 3. M1 — host event source and durable inbox

Implement one DodWatch owner per host (PL-100 host lock) and use existing
Dispatcher; no per-phone/per-session triage. In notify-only mode emit
deterministic notices even without model. Reuse the existing verdict
acceptance and store. Durable read model + delivery journal for normalized
event references, not duplicate raw evidence or independent dispatcher.
Persist event, pending question state and cursor transition atomically or
with explicit intent/reconcile; dedup by stable source generation/event ID.
Recover after crash without replaying human decision. Persist pending
AskUser metadata before publishing, withdraw from every client when
AskWithdrawn or resolved. Use a host-owned monotonic feed epoch+sequence,
server-side filter and bounded pages; retention gap => explicit reset and
fresh snapshot; do not advance durable cursor past uncommitted state.
Preserve existing verdict retention; proposed separate bounded notification
journal 7 days/size cap, pending questions retained to terminal resolution
and audit policy. Snapshot + high-water cursor must be coherent. Slow
consumer cannot block Sentinel/triage or other sessions; coalesce only
replaceable health state, not resolution/enforcement events. Publish
health loss/budget starvation as security notices.

## 4. M2 — scoped typed DoD read port

Proposed optional DoDPort (separate from SessionPort/ToolPort), versioned
negotiation dod_read_v1, dod_feed_v1, dod_answer_v1, dod_push_v1 independently.
Do not increment wire minor or advertise until real server adapter exists.
Proposed operations: dod.snapshot, dod.sensors, dod.findings.page,
dod.finding.get, dod.incidents.page, dod.incident.get, dod.verdicts.page,
dod.inbox.page, dod.feed.attach(cursor), dod.ask.answer, dod.push.register/
unregister. Separate methods and capabilities; default unsupported.
Protocol crate owns transport-neutral DTOs, not harw-dod-client or privileged
dependencies. Host-side mapper projects existing client/report and verdict
types, preserves source provenance and unknown values; harw-mobile-core and
mobile/rust provide typed UniFFI views. Inspect ownership/dependency rules
before adding any crate edge. Reuse authenticated node transport and existing
separate-stream pattern of Cloud Files. No generic command.run to answer or
read arbitrary files; dedicated stream must not block chat/files/terminal.

A grant binds exact node, enrolled device, tenant and trusted key fingerprint,
policy revision and allowed categories/scope. Host-wide security read is
a separate explicit node-admin grant; ordinary tenant operators see only
positively attributed owned records or scope-specific redacted health when
granted. Unknown/mixed attribution denied rather than exposed. Device tier
alone and Cloud Files owner-root do not imply grant. Server validates every
page/read, attachment and mutation against current registry/grant. Revocation,
demotion, key rotation or tenant switch closes active feed, invalidates
cursors/handles, cancels alerts and purges scoped local cache. Hub may relay
only individually authorized source results; no trust transit through
unverified relay, no raw export paths. v1 supports one directly pinned node;
multi-node client aggregation only over separately authenticated sources,
bounded connection count; hub fan-in is later. Reuse profile generation
fences; pin rotation requires explicit reenrollment, not TOFU.

## 5. M3 — operator question inbox

Question is a typed durable object: host-issued ask_id/generation (not just
finding ID because a finding can be asked again), original finding_id,
record_digest, kind, requested options, created/expires time, revision,
scope, state. Resolve using server-retained exact evidence, not client
provided severity/target. Reply includes ask selector+revision+request_id
and enum answer; current authenticated device/actor is transport-derived.
Under the single owner transaction verify current grant, revision/digest,
pending state and expiry; first valid reply wins; same request ID and same
payload gets original receipt, changed payload refused, other client sees
already resolved. If outcome unknown after timeout query receipt/inbox, no
blind replay. Offline read-only; no queued security answer after expiry.
Push a resolved/withdrawn event so TUI and all mobile windows update.

For the existing O9 loopback question expose the existing exact semantics:
Allow = skip triage for this known key; TreatAsLow = skip triage in current
dispatcher; TreatNormally = normal triage. Explain scope and expiry; neither
first two opens a firewall, changes a raw finding or confirms legitimacy.
No permanent allowlist, no signed label, no auto approval; persistent
suppression and label proposals use separate independent PL-100 approver.
Do not translate unrelated future questions into these options; new typed
kinds require schema/version and server validation. Optional bounded user
comment is inert audit context only, separate from model instructions.
No free-form shell input or generic approval. Confirm by app unlock for
answer; show exact node, evidence, options, freshness and effect. TUI uses
same source and action, not an independent state machine.

Defense requests: read-only proposal/audit in this release, deep-link to
independent operator process. Do not let a normal DoD answer, phone PIN,
existing chat approval, or Owner device mint a Warden proof. Future remote
approval needs separately reviewed Escalator-authenticated challenge,
canonical signed proposal display, proof of possession/step-up, explicit
irreversible acknowledgment and independent trust path; until then
polkit/local approved path is required. Warden independently verifies and
executes, never called from FCM or model.

## 6. M4 — notification delivery

Two paths, one durable inbox:
A. connected: existing application-owned HarwConnectionService observes
dedicated DoD feed alongside session alerts. Durable event/cursor tracker
per enrolled profile and generation, dedup notification by event/ask ID,
reconcile snapshot at reconnect; cancel cleared requests. No initial
historical notification storm, but pending questions show on first attach.
B. disconnected/background: optional per-device FCM wakeup; HarwPushService
handles new type separately from updates. Never subscribe DoD to a topic.
Register token through authenticated pinned channel after explicit consent;
server binds token to enrollment and grant, no tokens in chat/logs/export.
Rotate on onNewToken, unregister on forget/disable/revoke, expire and remove
invalid tokens; recheck current audience at dispatch. A small isolated
notification relay holds FCM credentials, never Warden keys, no shell or
raw evidence. Evaluate relay ownership/service account before implementing;
use current Firebase project/config only if explicitly available. Token
registration and Google egress are opt-in, distinguish Tor-only payload
transport from FCM metadata exposure. No mandatory clearnet fallback.
FCM payload only version/type/opaque random wake hint (no hostname, node
ID, finding ID, severity, token, process/IP/path, model text or verdict).
Generic lockscreen message; resolve hint through authenticated source;
never treat FCM as a trusted event or authorization. Delivery may be
delayed, duplicated or lost; no reliable security SLA. User-visible urgent
push posts generic notification promptly; schedule bounded WorkManager
sync only where needed, do not block FCM handler on Tor bootstrap. If push
arrives without a valid local enrollment/consent, ignore. Authenticate and
refresh before rendering detail or answering. If multiple profiles, route
hint to authenticated source via locally bound registration or show generic
DoD inbox and reconcile all eligible profiles. FCM expiry/collapse are
transport hints, not event deletion. Handle no Play Services, denied
permission, manual disconnect, force-stop and OS background limits;
in-app inbox and next reconnect replay always work. Direct live-only mode
available; no hidden reconnection after explicit manual disconnect.

Notification channels: DoD Critical/High (deterministic alerts independent
of model), DoD Questions (action required), DoD Health (coverage degraded),
DoD Decisions/Containment (verified or failed enforcement, optional triage
completion), optional grouped digest for lower severity. Defaults proposed:
High/Critical and unanswered questions on; health loss and action failure
on; Low/Info only feed, Medium configurable/grouped. Rate limit/coalesce
repetitions per incident, never silently delete durable events or suppress
High observed because a model downgrades. Surface notification storm/
delivery degradation; distinguish sent-to-provider from device receipt,
display/read/answer. App permission/channel settings can prevent delivery.
No action buttons that execute or approve; immutable explicit notification
opens exact scoped detail after unlock. Lock screen generic, not host name;
show detail only inside app. Audit message delivery metadata with bounds,
not content or bearer tokens. Settings per authorized node and channel,
test notification and delivery/registration health, muted state visible.
No repeated reminders unless configured and ask remains pending.

Android reference: official FCM priority/processing lifecycle guidance
https://firebase.google.com/docs/cloud-messaging/android-message-priority
Urgent messages are best-effort; onMessageReceived has short processing
window; use managed background work rather than long-running raw thread.

## 7. M5–M8 implementation order and acceptance

M1 Host read model/feed: source cursor, health projection, real dispatcher
consumer, durable pending asks + withdrawal. Tests crash before/after
event and answer commit, dedup, expiry, queue saturation, lost cursor,
no model, malformed/unbound verdict.
M2 Protocol/host read: typed DoDPort, negotiation, scoped projection,
authorization, feed adapter; fake port compatibility and authenticated
Onion integration, tenant leakage, wrong pin, revocation during page/
stream, unsupported feature, missing/stale/unknown health. Add source
version check for all health fields; unsupported layout watch health
projection remains a separate integration requirement.
M3 Answer authority: typed answer admission/transaction, UI-independent
ledger, first-writer wins with TUI vs mobile race, expired/reopened asks,
request collision, rollback/restart and deny agent-as-human.
M4 Android read/answer: HomeDestination routing (not viewLocal Boolean),
DoD repository in HarwApplication, scope fenced UniFFI, DoDScreen/
DodSensorsScreen/DodFindingsScreen/DodInboxScreen/DodDecisionScreen
(proposed names), no cloud shortcuts over DoD screen, existing theme and
localization, accessible noncolor states, bounded lazy lists, search
and filter, responsive multiwindow, back navigation, offline cache
encrypted under existing app vault policy or memory-only until reviewed.
M5 Live notification: extend existing service + private notification
renderer, scoped deep links, reconcile first snapshot, duplicates,
withdrawn, stale window/route/profile, lockscreen and denied permission.
M6 FCM: register/revoke, isolated relay, opaque hint, managed sync,
Doze/rotation/force-stop/no Play Services/network switch, no payload leak,
direct-only toggle. Physical device tests and backend credentials needed.
M7 Multi-node overview: independently scoped profiles, per-node freshness,
aggregate only admitted snapshots, bounded source connections, explicit
selection; offline node not hidden. No cross-host decision execution.
M8 Defense visibility: independent Escalator/Warden outcome/audit read
projection once available, no phone proof signing. Remote approval only
separate security review and later explicit acceptance.

Parallelizable: M1 + navigation projection/fixtures + M2 DTO design;
M3 requires M1+M2; M5 requires durable feed and scoped routing; M6 requires
M5 + deployment/credential review; M7 requires per-source isolation; M8
requires PL-100 independent Escalator and verification. First release:
M1–M5, with M6 gated on deployment. No APK/release or actual push testing
claimed by this plan. Keep PR draft; test Rust, UniFFI, Kotlin JVM, real
Android and disposable Linux node; preserve existing TUI, chat, Cloud Files,
terminal and Warden behavior.

## 8. Proposed tests and files

Existing reuse: harw-dod-client/{status,health,findings,evidence,cursor,
chain,correlate}.rs; harw-dod-dispatch/{dispatcher,group,budget,breaker}.rs;
harw-core-bridge/security_verdict.rs; harw-session-store/dod_verdict.rs;
harw-tui/dod_view.rs; harw-node-listener/{identity,revoke}.rs; mobile/rust
and harw-mobile-core typed adapter; HarwConnectionService.kt, HarwPush.kt,
HarwApplication.kt, MainActivity.kt, HomeNavigation.kt, ServerProfileScope.kt.
Candidate new modules: harw-protocol/src/dod.rs, harw-runtime/src/dod_watch.rs
(PL-100), harw-session-host/src/dod_view.rs (review layering), mobile/rust/src/dod.rs,
Android DodNavigation.kt, DodRepository.kt, DodScreens.kt split by screen,
DodNotificationTracker.kt, DodPushRegistration.kt. No new crate by default;
actual ownership/architecture gate review precedes implementation. TUI
uses same source/authority projection when migrated. Add unit and fixture
tests per module, integration tests per actual server/client seam, no
synthetic healthy values or claims of completed deployment.
