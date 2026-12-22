# Explicit owner-placement listener (source-only Linux integration)

`harw gateway owner-placement-hub --config /absolute/private/owner-hub.toml`
is a separate foreground command in a Linux build with the
`owner-placement-hub` feature. It is off by default. It does not start or
change the ordinary gateway, session host, system service, or Pingora proxy.
Exactly one route mode is required: the original explicit loopback mode, or
(for builds with `owner-placement-hub-onion`) an Onion-only mode. The latter
binds no TCP listener and uses no owner TCP path if bootstrap, rendezvous, the
locator pin, authentication or the proof deadline fails. Tor carries bytes;
pinned node authentication and the live exporter stay mandatory.

The named Harwness profile under the explicitly selected home supplies the
device enrollment and active user membership authority. Its existing
`session-host/remote/node-peers.conf` supplies the Hub transport peers unless
the operator sets `transport_peers_file`. The selected transport peer file and the Hub
configuration must be regular files owned by the service UID with no
group/other access under private directories. The operator must also control
their ancestry, the selected Owner Directory and policy paths, AuthHub and
NetSec socket paths, and the optional AuthHub credential file. No request can
choose any of these paths or entries.

Configuration keys:

| Key | Authority and format |
| --- | --- |
| `version` | Integer `1`. Unknown fields are errors. |
| `listen` | Literal IPv4/IPv6 loopback socket for this dedicated listener. Omit in Onion mode. |
| `[onion]` | Omit in loopback mode. Use `locator` (the independently pinned existing inbound v3 Onion service with virtual port) and four absolute, existing, private directories: `service_state`, `service_cache`, `outbound_state`, `outbound_cache`. They may not overlap or alias. The fixed Arti service nickname is `harw-owner-placement-hub`. |
| `profile` | Existing Harwness profile name (not the active profile selector). |
| `transport_peers_file` | Optional absolute path to a private Hub transport peer file in `node-peers.conf` format. Include the enrolled clients and Owner nodes that the Hub must authenticate. A co-located Owner's own profile can keep its separate Hub pin because the Hub transport file excludes the Hub's own key. The selected profile still supplies live enrollment and membership checks. |
| `node_id`, `hub_key_blake3` | Existing AuthHub node ID and independent pin of the full raw ML-DSA-65 public key; 64 hexadecimal digits with no prefix. |
| `auth_socket`, `auth_peer_uid` | Absolute AuthHub Unix socket and explicit kernel peer UID. The UID is checked before HTTP or bearer data is sent. |
| `auth_token_file` | Optional absolute path of the existing AuthHub bearer credential, if required by the daemon. |
| `netsec_socket`, `netsec_peer_uid` | Absolute NetSec Unix socket and trusted writer's kernel UID. That writer must allow the Hub service UID to read current activation epochs. |
| `owner_directory` | Absolute path of an already provisioned durable Owner Directory. This command does not initialize or assign owners. |
| `observe_policy_directory`, `observe_policy_revision`, `observe_policy_sha256` | Existing absolute directory containing `owner-observe-grants-v1.json`, its exact nonzero revision, and the SHA-256 of the entire file (64 hexadecimal digits). |
| `[[owners]]` | One to 64 operator-provisioned rows. Each needs `node_id`, `instance`, nonzero `epoch`, either literal loopback `proof_addr` in loopback mode or a pinned v3 `proof_onion` locator in Onion mode, and the exact raw independent process key in `process_public_key_hex`. The owner node key instead comes from the selected profile's peer pins. |

The Hub composes fixed one-use placement and signing-preflight endpoints
with the bounded proof exchange. Unknown routes, ordinary attachments,
Control, and upgrades are unavailable. The status grant must agree with an
active enrolled device and session, the current durable owner, and the
live independently read NetSec epoch. Server/request data cannot replace
an independently pinned role. Any change to dedicated configuration or
trust pins requires deliberate restart; the session policy reader separately
retires its snapshot if it detects replacement or corruption.

The serving command expects a preassigned Owner Directory and an independently
provisioned proof process key. An opened but empty directory provides no status.

### Prepare one existing session during maintenance

Stop and fence the existing Owner before preparing its next incarnation. Keep
it stopped until the assignment, exact grant policy, and Owner startup config
are ready. Select an existing hosted session and the original enrolled device
with an active membership. NetSec must report an activation epoch exactly one
above the stopped Owner's durable epoch. On an authorized `Activate` or
`Undrain`, NetSec accepts `activation_epoch` to align the two authorities
without resetting either counter.

As the Owner profile's operator, run `harw gateway owner-hub-prepare-session
--config /absolute/private/session-selection.toml`. The private TOML keys are
`version` (1), `profile`, `device`, `session`, `owner_node`, `owner_instance`,
`owner_directory`, `netsec_socket`, and `netsec_peer_uid`. The command checks
the exact stored creator, live enrollment and membership, and the pinned
NetSec epoch. It holds the local host epoch lock while creating the initial
assignment or checking an identical retry. Existing assignments to other
incarnations require a separately reconciled refresh.

The command prints the selected `owner_epoch`, `report_assignment` and
`observe_grant` as private operator output. Put the report assignment in the
Owner's `[[report_assignments]]`. Only include the proposed grant in
`owner-observe-grants-v1.json` after separate Observe approval. Pin that exact
file's SHA-256 in the Hub config. Start the existing Owner with its dedicated
Observe key and exact Hub pin, then start the Hub. After the Owner reports to
the Hub, verify the exact chat from its original device before distributing
the updated ServerProfile.

### Refresh a running assignment during the next maintenance window

Stop and fence the previous Owner. Keep the same device, session, node, instance
label and Owner Directory. Independently confirm the previous placement and
its Observe authorization. Change the selection's top-level `version` to `2`
and append the exact **previous** values from the authorized assignment.

```toml
[refresh]
owner_instance = "owner-a"
owner_epoch = 41
generation = 3
```

With the stopped host still at epoch 41 and NetSec already active at 42, run
the same `harw gateway owner-hub-prepare-session --config /absolute/private/session-selection.toml`.
The directory compares the complete predecessor and advances to generation 4.
An identical retry before startup returns that assignment. Missing rows,
changed instances, stale epochs and mismatched generations fail closed.
Version 1 remains initial-only. A refresh emits only `owner_epoch` and
`report_assignment`. It leaves topology and Observe grants unchanged.

### Check a planned static Gateway restart

Before version 2 preparation, match the selected profile to the profile the
Gateway will actually open. Compare every predecessor with the authorized
directory row and the prior Owner pin. Version 2 uses the named profile and
the explicit predecessor. Only version 3 also checks the active profile and
the digest of the old Owner pin.

For four sessions retain four independently approved selections. Use the
same stopped epoch and target epoch for all four. Each session has its own
generation. A partial update leaves a mixture of old and new rows. With the
Owner still fenced, reconcile each row and repeat only its original version 2
selection after lost output. Stop on any unexpected row. Never derive new
authorization from the observed directory contents.

An already Active NetSec node cannot accept another Activate. Undrain only
applies to a Draining or Drained node. If the required live epoch is missing,
leave status unavailable pending independently authorized reconciliation.
A gateway restart cannot allocate an activation or change topology.

Before allowing one startup, check these bindings together.

| Surface | Required value |
| --- | --- |
| Gateway | Keep `HARW_DIRECT_OWNER_PLACEMENT=1` and the authorized `HARW_DIRECT_OWNER_STATUS_INSTANCE`. |
| Owner `session-host/remote/owner-placement-hub.toml` | Set `owner_epoch` to the common next epoch and each `[[report_assignments]]` generation to that session's returned value. Preserve the Hub identity and locator. |
| Hub `[[owners]]` | For the same node and instance, set `epoch` to the common next epoch. Keep the separately verified Owner transport pin and `proof_onion`. |
| Process proof | Both files need the same fresh `process_public_key_hex`. Only the Owner receives the matching private, read-only 32-byte systemd credential `harw-owner-observe-ml-dsa-65`. |
| NetSec and Observe | Independently confirm the exact live activation and existing grants. Preparation neither activates a node nor restores withdrawals. |

Allow one Owner start for the prepared epoch and load the matching Hub
configuration on restart. Check a fresh report and a fenced status read
from the original device for each authorized session. Keep withdrawn grants
withdrawn. Successful Chat alone cannot confirm the handover.

### Restart a static Onion Owner or its Status Hub

A Hub-only restart loses its in-memory observations and prepared connections.
If the Owner and NetSec activation are unchanged, keep the same authorized
placement and pins. Chat stays connected. Each session needs a new accepted
report and a fresh fenced read from its original device.

Each opening of the remote SessionHost advances its durable epoch once for
all sessions. Count committed epoch increments, including starts that fail
later. A future pin beyond the next epoch or a mismatched process credential
blocks startup before this increment. A manual restart and a supervisor retry
both leave an unchanged, previously current Owner pin stale. If the remaining
checks pass, Chat can reconnect. The Owner skips proof, reports and both status
routes for that entire start. A Hub restart cannot repair this mismatch.

A host reboot can also restart NetSec. The writer retains its global high-water
mark and clears live activation confirmations. A saved Active state alone gives
no live epoch. Preparation needs an independently confirmed activation for the
exact next Owner epoch. Any new explicit allocation must exceed the writer's
high-water mark. If the target cannot be confirmed, pause reconciliation.
Do not reset counters or use extra starts to move them forward.

### Recover one or two unplanned Owner starts

Fence the stopped Owner against all starts, including supervisor retries.
Verify the durable stopped epoch and each current, nonterminal session against
its original enrolled creator and active membership. Compare the stopped
epoch with the independently authorized previous Owner epoch.

| Intervening epoch increments | Selection for each existing assignment |
| --- | --- |
| 0 | Use the planned version 2 refresh above. |
| 1 or 2 | Use version 3 for the static Onion path below. |
| More than 2, unknown or inconsistent | Keep status unavailable pending independent reconciliation. |

Version 3 requires `owner-placement-hub-onion`, the active Owner profile and
the original static Onion configuration. Keep the full version 2 selection
including its exact `[refresh]` predecessor. Change the top-level `version` to
`3` and add a `[recovery]` table with both fields.

- Set `stopped_epoch` to the verified durable epoch of the stopped host.
- Set `owner_pin_blake3` to the 64 hexadecimal digits of the BLAKE3 digest of
  the complete, independently retained previous Owner-side
  `session-host/remote/owner-placement-hub.toml`, including whitespace.
  Keep the original file in place until all selections have succeeded.

Use the same preparation command once per exact assignment. For four sessions
use four selections with one stopped epoch, one previous file digest and one
target epoch equal to the stopped epoch plus one. Each successful selection
advances only that row's generation by one, even across two intervening starts.
The four writes are separate. A committed version 3 selection cannot be
replayed. If any result is uncertain, keep the Owner fenced and reconcile
each durable row against the authorized predecessor and expected successor.

Once all rows agree, use the returned report generations and the common next
epoch. Provision fresh independent process trust on both sides and its matching
Owner credential as for version 2. Preserve the separate transport pins and
all Observe withdrawals. Preparation grants no access. Allow one Owner start
for this epoch, load the matching Hub configuration and verify each authorized
session separately.

### Hub Onion publication and identity

In Onion mode, requests are disabled until Arti reports the separately
configured service locator exactly. A different service identity never opens a
Hub route. The Hub supervises its own publisher. If the accept loop or service
status stream ends, it closes streams from that publication and attempts a new
publication at the same pinned locator. A terminal publisher failure exits the
Hub process so its service manager can report it. The Chat publisher runs
independently throughout this recovery.

Before starting the Hub, create two distinct private directories and run
`harw gateway owner-hub-onion-identity --service-state /absolute/state
--service-cache /absolute/cache` as the Hub service UID. Use the resulting
locator in `[onion]`, with the same directories. Use `--port` for a virtual
port other than 443. The command provisions the identity offline or reports
the existing locator. It never replaces a key or starts a listener.
The process does not publish or log an unredacted locator itself. The Owner
must run its exact proof route and use the matching Onion mode for pre-sign.
This narrow route only serves exact placement observation, not transparent
gateway forwarding. The Hub keeps the five-second proof deadline. Once a
reserved Onion proof is verified, the two one-use placement reads have at
least three seconds to complete. The Owner still enforces the original
ten-second reservation deadline and rechecks authorization during both
reads. The Owner can retain up to two authenticated HTTP connections
from successful requests to the pinned Hub. Each expires for reuse twenty
seconds after its original dial started. When both are free, a report
takes the older one and a one-use request takes the newer one. A single
connection may still be busy. The Owner never dials to fill a spare slot
or replays a one-use request. After accepting an authenticated Owner report, the Hub can
prepare one short-lived connection to that exact configured Owner. A status
request still needs a fresh reservation and signed proof. Cold Tor bootstrap
or slow rendezvous can still fail the operation without a TCP retry.

### Update the Hub after a managed Chat locator cutover

The managed Client publisher accepts Owner proofs at its committed locator.
When it stops admitting new work, the old publisher also stops issuing new
proofs. The Hub independently pins one proof locator for each Owner. A Client
rollover offer, device recovery bundle, or Owner report does not update that
pin.

After the managed Client controller has durably committed the successor,
verify the signed decision against the enrolled locator authority and confirm
reachability at the committed generation. From that verified record, update
the exact Owner's `[[owners]].proof_onion` in the Hub's private configuration.
Keep that row's Owner node, instance, process key and epoch when the same
Owner process hosts the session. Restart only the Hub process to load the
updated pin. After the Owner reports again, run a fresh fenced status read as
the original enrolled device.

A Hub with the predecessor pin can temporarily lose status access while
ordinary Chat follows the committed locator. Keep the Hub's separately
pinned ingress identity and verify that the Chat session remains reachable
throughout the Hub restart.

### Status Hub observer enrollment

The Hub operator independently provisions the exact managed Client scope,
both locator authority keys, the Owner transport and process pins, and the
Hub transport pin and Onion service. The observer locator authority uses a
distinct signing key. Enrollment starts at a Client route whose placement,
signed record and publication the operator has already verified. Routine Client
rotation leaves the Hub's ingress locator and its existing Observe grants intact.

The operator stores the initial observer checkpoint and its commitment in
independently protected durable state. Refresh must verify the exact active
Client chain against its own enrolled authority, then verify the observer
checkpoint signature and the compare-and-swap predecessor commitment against
the retained floor. A recovered checkpoint can skip physical predecessors only
when the supplied Client history proves each intermediate decision. A restored
or missing journal cannot reset the independently retained floor. The active
generation and its floor advance together before new proof work can use them.

Before committing a new proof route, the Hub needs a fresh authenticated
connection to the exact successor with the Owner transport pin. The Owner
must attest the requested observer scope, checkpoint and locator generation
against its active managed publication, with the original challenged channel
and nonce. This attestation needs its own read-only purpose. The Client
candidate staging and commit acknowledgements act on the caller's Client
scope and cannot provide it.

The runtime composition must preserve exact staged Owner process verification,
grant lookup, reservation, and read deadlines. A held or retired publication
cannot emit or finish a usable proof. After switching, prepared connections
belong to the selected checkpoint only. An unavailable successor never causes
a request to try the predecessor, a different Owner, or TCP. The independent
Hub process and exact proof endpoint remain separate from normal Chat.

### Managed Status Hub Owner proof route

With `owner-placement-hub-onion`, an individual `[[owners]]` row can opt into `[owners.managed_observer]`. That row leaves the static `proof_onion` and `proof_addr` fields absent. Loopback and static Onion rows keep their existing behavior.

The managed section takes `scope` (the `HubObserverScope` table), `client_scope` (the original Client `RouteScope` table), `client_genesis_onion`, `client_authority_public_key_hex`, `client_recipient_public_key_hex`, and `observer_public_key_hex`. These are public enrollment inputs from the independent provisioning authority. The Client recipient is the original Client device and remains distinct from the Status Hub.

Specify `signed_checkpoint_file`, the absolute path to the owner-private JSON file containing `checkpoint` and the observer authority's `signature`. Specify `client_history_file`, the owner-private JSON export containing the entire signed Client chain from genesis. The current fresh Owner proof requires an exact completed signed Client Commit at a generation greater than one. The separate generation-one lane is described in [Managed Owner Status](../../design/managed-owner-status.md). It needs `genesis_proof_file` here and `genesis_status = true` on the Owner. Commission from that verified generation with its full history. Keep these files outside `retention_directory`. Specify existing private `runtime_directory` and `retention_directory`. Protect retention independently from the Hub's runtime and backups.

Set `provision_once = true` only in the commissioning invocation for one Owner. It verifies the selected signed checkpoint with `prior = null`, confirms the pinned Owner process at the completed current publication, installs the independent floor, and exits before mounting the Hub. This commissioning checkpoint still requires the completed Client Commit. Remove the flag for ordinary startup. Ordinary startup opens only a previously provisioned floor and refuses an absent, conflicting, or unverified file.

For a signed Client cutover, atomically replace the complete signed history and signed successor checkpoint files. Their contents must agree on the latest committed Client route. The next Hub incarnation verifies both histories, challenges the exact successor Owner, and advances the independent checkpoint from its exact predecessor before creating any prepared connections. The Hub monitors the identity of the signed files and shuts down cleanly with a failing exit on replacement so its service supervisor can restart it. Prepared handles belong to the previous incarnation. The persistent Hub Onion identity and separate Chat service are unaffected.

### Liveness and exact client selection

The fixed Hub listener accepts a bounded owner observation from the exact
configured owner node transport. It rechecks the live connection's verified
key, the current NetSec activation, and the exact existing durable fence
before refreshing the in-memory observation. An observation does not create
or update an ownership assignment or bypass separate process proof.

For the opt-in Onion status client, use
`harw gateway control --host OWNER_ALIAS fenced-owner-status --hub HUB_ALIAS SESSION_ID`.
Both aliases must identify distinct v3 Onion services and distinct nodes
with preexisting exact profile pins. The client authenticates both paths
using the same enrolled profile key, then reserves the exact session.
It outputs coarse status only. It does not retry over the standalone V1
status route, a direct address, or a local socket.

Android optionally accepts `owner_status_hub` in a consciously imported
private profile file. The record contains `node_id`, `public_key_hex`,
and `onion` for a separately provisioned Hub. The owner and Hub must
have distinct node IDs, verification keys and Onion services. Ordinary QR
pairing and online enrollment cannot supply this second trust anchor.
For a saved static Owner profile, use the separate
[Hub document or matching offline QR](../../setup/gateway-route-preference.md#add-the-hub-to-a-saved-owner-profile).
In an already open Onion chat, **Verify owner status** in chat settings
runs the one read, not a background check, and does not change that
chat's normal connection route. Old profiles need no change and do
not show the action. Beta 70 displays both saved Onion addresses in the
Android connection settings. Static profiles can make the explicit read while
the VPN owns the exact Chat route. Each peer is dialed in its own Owner
Status circuit over the current protected Tor client. The read closes on
VPN or network retirement and protected failures are returned to the caller.
Managed Android Chat still requires a verified Owner proof alias for this read.
The live device acceptance is still pending.

The owner may set up to four distinct `[[report_assignments]]` rows in its
private `owner-placement-hub.toml`: `tenant`, exact `session`, and nonzero
`generation` from a trusted, already-established Hub assignment. With no
rows it does not publish. Each row must also match the running owner's
instance and epoch and its current durable hosted session. The publisher
uses bounded periodic checks on the same pinned route and cannot create or
replace an assignment. If a restart advances the native host epoch past the
configured epoch and all other configuration checks pass, the Owner logs
both epochs and starts its ordinary chat ingress.
The proof, reporter and both status routes stay unavailable for that start.
The Hub identity remains excluded from the ordinary session mapper. A future
epoch or another invalid configuration still prevents this startup. An
existing assignment requires deliberate reconciliation before status can
resume on a new incarnation.

### Local writer isolation foundation

On supported Linux builds, the explicit `HARW_PRIVATE_REMOTE_WRITER=1`
mode reserves a new, dedicated private hosted-session namespace. It does
not adopt, migrate, or read the legacy hosted-session database. The same
private namespace cannot be opened by a second cooperating Harw writer,
and its kernel lock remains held until process exit, not just until the
listener stops. It covers the hosted transcript, record and approval
store; it is not an account-wide filesystem or media lock.

The mode rejects profile sharing, owner-status/proof/report activation,
cloud Library/Assistant custody and provider linking. This is a local
prerequisite for future ownership management, not proof that an older
process or another machine has lost write access. No Hub assignments or
replacement of previous owners take place. Opting in does not migrate
existing sessions or confer new network permissions.

### Historical creation evidence (explicit Linux source path)

On the isolated writer only, opt in at startup with
`HARW_PRIVATE_WRITER_CREATE_RECEIPTS=1`. In the exact active profile's private
remote state directory, provide `writer-creation-pin-v1.json` with `node`,
`instance` and `receipt_public_key_hex` (raw ML-DSA-65 public key, lowercase).
The unit must supply the corresponding independently provisioned 32-byte seed
as the read-only systemd credential `harw-private-writer-create-seed`. Never
reuse the transport key or the read-only Observe process key. Trust pins are
operator managed; neither startup nor a request generates or enrolls a key.
This opt-in does not broaden the isolated writer's ingress or mount Observe.

The creation lane covers a fresh authenticated human session on the guarded
writer only. Failed/prepared writes, forks, archive import, existing loaded
records, and later recovery do not produce a fresh receipt. Keep this evidence
private. To export one exact existing receipt from the active profile, use
`harw gateway owner-creation-receipt --tenant TENANT SESSION`. It only reads
the guarded store; it does not start a gateway or mutate owner state. Transfer
the output separately to the operator's private evidence store. A Hub operator
can check it offline with `harw gateway verify-owner-creation-receipt --pin FILE
--tenant TENANT SESSION < RECEIPT`. The independent pin is not derived from
receipt claims.

This evidence establishes historical creation by the pinned writer, not current
liveness or retirement. Verification never creates an assignment, invokes an
owner route, enables a hosted tool, or proves that a previous process stopped.
Do not feed it into refresh or failover as a substitute for those independent
checks. Existing read-only route and publication behavior remains unchanged.

The offline pin JSON has `version: 1`, `node`, `instance`, `epoch`,
`namespace_id_hex`, `receipt_public_key_hex`, `node_public_key_hex`, and the
explicit policy `observe: {"status":"disabled"}` for this isolated mode.
For an independently provisioned Observe deployment the separate comparison key
can instead be declared as `observe: {"status":"pinned","public_key_hex":"…"}`.
The receipt/transport/Observe public key bytes must not be reused.
Take the namespace ID independently from the BLAKE3 hash of the trusted
`private-writer-v1/writer.lock` marker, and the incarnation epoch from the
guarded `private-writer-v1/host/hosted-sessions/epoch` under operator control,
not from the receipt being checked. Epoch and instance pinning intentionally
do not follow any later restart. The pin JSON must be privately stored on the
verifying machine.

### Explicit co-located readiness lane, no assignment

Linux `direct-owner-placement` builds can additionally opt in at startup with
`HARW_PRIVATE_WRITER_READINESS=1`, requiring both isolated writer and historical
receipt options. The fixed listener is the owner-only `readiness-v2.sock` under
the held `private-writer-v1` namespace. It accepts the same local UID and one
separately pinned Hub node identity over the existing authenticated TLS
transport. It offers only one bounded non-upgrading readiness request per
connection, never ordinary sessions, routes, assignment writes, TCP, Onion or
fallback. The Hub identity is explicitly excluded from the ordinary session
mapper. Stop or loss of the ordinary producer listener closes this lane and
its in-flight proofs. No old socket is automatically replaced or adopted.

Startup expects an independent owner-private `writer-readiness-pin-v1.json`:
`version: 1`, `mode: "colocated_netsec_v2"`, `owner_node`, `hub_node`,
`instance`, `namespace_id_hex`, `hub_public_key_hex`,
`receipt_public_key_hex`, `readiness_public_key_hex`, `netsec_socket`,
`netsec_peer_uid`. It also requires the separately provisioned read-only
systemd credential `harw-private-writer-readiness-seed`. The readiness key
is not the creation, transport, or Observe key. NetSec needs root-controlled
socket ancestry and an independently authorized reader UID. Start with no
proof target; after a fresh session commits, the local operator may select
that exact record while the original writer is still alive using a private
`writer-readiness-scope-v1.json` containing `version: 1`, `tenant`,
`session`. Its exact file snapshot must remain current during the proof.
Neither tenant nor session is selectable through the proof request.

Both ends independently read the protected NetSec V2 activation view. Its
ephemeral daemon-instance marker binds the response to the same authoritative
NetSec process, not just an equal numeric epoch. The marker enters the
signature input independently, not the proof request or response fields.
Mismatched or restarted NetSec, expired or wrong sealed connection, guard
loss, or missing/current-record mismatch all fail closed. The gateway client
must select the same co-located Unix lane and independently verify the scope;
an ordinary TCP/Onion Hub listener does not enable this query. This is a
point-in-time verification only; it cannot attest old writer retirement, grant
session access, authorize placement, or automate failover.

In a new private namespace, establish the guard once without readiness, then
stop that bootstrap writer and configure the namespace and process pins. The
creation receipt selected for a readiness proof must come from a new eligible
session under the still-running configuration, not from the previous startup.
If a forced exit leaves the Unix socket pathname behind, startup refuses to
replace it. The operator must verify the old writer has stopped and clean up
only that exact stale socket in the protected namespace before restarting.
A root-owned socket activation service can report a kernel peer UID different
from the socket file's UID. NetSec identity relies on the configured kernel
peer pin and the live V2 marker; protected pathname checks remain separate.

The explicit, local Hub caller is
`harw gateway verify-owner-creation-readiness --pin FILE --tenant TENANT SESSION
< CREATION-RECEIPT.json`. Its strict private JSON includes the fields of the
historical verification pin with `observe: {"status":"disabled"}`, plus
`readiness_public_key_hex`, `hub_node`, `hub_key_blake3`, the exact guarded
`writer_socket`, `auth_socket`, `auth_socket_owner_uid`, `auth_peer_uid`,
optional `auth_token_file`, `netsec_socket`, `netsec_socket_owner_uid` and
`netsec_peer_uid`. The on-disk owner pins are independent of kernel peer
UIDs. The command verifies the historical receipt before dialing, uses only
the existing AuthHub NodeHandshake purpose to authenticate the pinned Hub
key, then consumes one current proof on the same local authenticated
channel. It prints a fixed success message, not identity details, key data
or NetSec state. It does not run a daemon, grant access, or write an owner row.
