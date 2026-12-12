# harw-netsec

NetSec local network-control daemon (crypto masterplan v2 §6.2, §18, §34 H7).

NetSec owns **topology**: which nodes exist, where they can be reached,
which zone/route leads there, and whether a node is being drained. It is
**not** an identity authority — the Auth/Crypto Hub answers "is this
cryptographically node X?", NetSec answers "where is node X and should it be
drained?". A node record carries only a *reference* to its identity key; no
address is ever treated as evidence of identity.

`network.sock` is the local control API of the daemon, not the inter-node
transport (§19 / H11 are out of scope here).

## Transport and authorization

- `AF_UNIX` / `SOCK_STREAM`, Hyper HTTP/1, default path
  `/run/harw/infra/network.sock` (crypto drift report D1).
- The caller is identified solely by `SO_PEERCRED`. Peers whose uid is not in
  `allowed_uids` receive `403 peer_not_allowed` on ordinary API requests.
  The optional versioned owner-epoch reads have one separate explicit UID
  allowlist; granting those reads does not grant ordinary API operations.
- Request bodies are JSON with `deny_unknown_fields`, bounded by
  `max_body_bytes` (default 64 KiB, hard cap 1 MiB), with header/body read
  timeouts and a concurrent connection limit.

## API (protocol 1)

| Method | Path | Result |
|---|---|---|
| GET | `/v1/health` | `{"status":"ok"}` |
| GET | `/v1/version` | `{"service","version","protocol"}` |
| GET | `/v1/capabilities` | `{"service","protocol","operations":[…]}` (descriptive, not authority) |
| GET | `/v1/nodes` | `{"nodes":[NodeRecord…]}` |
| POST | `/v1/nodes` | `201` + new `pending` `NodeRecord` |
| GET | `/v1/nodes/{id}` | `NodeRecord` |
| POST | `/v1/nodes/{id}:activate` | `pending → active` |
| POST | `/v1/nodes/{id}:drain` | `active → draining` |
| POST | `/v1/nodes/{id}:complete-drain` | `draining → drained` |
| POST | `/v1/nodes/{id}:undrain` | `draining/drained → active` |
| POST | `/v1/nodes/{id}:revoke` | any non-revoked → `revoked` (terminal; prunes routes) |
| GET | `/v1/zones` | `{"zones":[Zone…]}` |
| GET | `/v1/routes` | `{"routes":[Route…]}` |
| GET | `/v1/owner-epochs/{id}` | `{"state":"active","node":"…","epoch":…}` or `{"state":"unavailable","node":"…"}`; separate UID allowlist |

The additive `GET /v2/owner-epochs/{id}` uses the same UID gate, one-node
selector, lookup budget and negative response, but an active response also
carries `authority_instance`, an array of 32 bytes derived once from OS
entropy for the running daemon. It is never persisted, is not a key, and is
not available through v1, general API routes, or a negative v2 response.
Failure to obtain a nonzero marker disables only v2. The endpoint accepts
only an origin-form, no-query, bodyless request and does not permit upgrades.
No control API version or capability listing changes.

The owner-epoch read accepts no query or body, does not enumerate nodes,
and samples only the live writer's view. Inactive, absent and unconfirmed
nodes have the same negative response. The allowlist defaults to empty
(including for ordinary control UIDs). An opted-in Hub UID needs socket
access at the OS layer separately; it should not be added to
`allowed_uids`. The Hub must connect via an operator-owned directory whose
socket cannot be replaced by the Hub or other untrusted users, and must pin
the kernel peer UID. Prefer a dedicated daemon UID and a self-bound socket;
under platform socket activation the listener's kernel peer UID may identify
the creator of the activated socket instead of the serving daemon. This
endpoint is internal and not listed as ordinary control capability.

Action bodies are optional: `{}` or `{"reason":"…"}`. The reason and the
peer uid are recorded in `last_transition`. On `activate` or `undrain`, a
caller on the ordinary topology allowlist may request an exact nonzero
`activation_epoch`, such as `{"activation_epoch":42}`. The epoch must
exceed the global durable high-water mark. A stale or reused value returns
`409 activation_epoch_conflict` without applying the transition. Explicit
`u64::MAX` and epochs supplied to other actions return `400 invalid_request`.
With the epoch omitted, NetSec allocates the next epoch as usual.

Errors: `{"error":{"code":"…","message":"…"}}` with codes `not_found`,
`method_not_allowed`, `peer_not_allowed`, `invalid_json`, `invalid_request`,
`body_too_large`, `unsupported_media_type`, `body_timeout`, `node_exists`,
`node_not_found`, `invalid_transition` (409), `activation_epoch_conflict` (409), `unknown_zone`,
`capacity_exhausted`, `durability_unconfirmed` (500), `internal`.

Register example:

```sh
curl --unix-socket /run/harw/infra/network.sock -X POST \
  -H 'content-type: application/json' \
  -d '{"id":"node-7","display_name":"Rack 3 / 7","addresses":["10.0.0.7:7443"],
       "zone":"lan","identity_key_ref":"authhub:node/node-7"}' \
  http://localhost/v1/nodes
curl --unix-socket /run/harw/infra/network.sock -X POST http://localhost/v1/nodes/node-7:activate
curl --unix-socket /run/harw/infra/network.sock -X POST http://localhost/v1/nodes/node-7:drain
```

Node, zone and route ids are tokens: 1–128 bytes of `[A-Za-z0-9._-]`, not
starting with `.`.

## Node state machine

```text
Pending --activate--> Active --drain--> Draining --complete_drain--> Drained
                        ^                  |                            |
                        +----- undrain ----+----------- undrain --------+
Pending | Active | Draining | Drained --revoke--> Revoked (terminal)
```

The table lives in `src/state_machine.rs` (`TRANSITIONS`); every state change
goes through `next_state`. Repeated events (draining a draining node) are
conflicts, not no-ops.

## State store

`<state_dir>/state.json` (default `/var/lib/harw-netsec`), mode `0600`, plus
`state.lock` (single-writer lock). Every mutation is applied to a copy,
written to a temp file, `fsync`ed, and renamed over `state.json`; that
rename is the commit point. The in-memory state is updated right after the
rename succeeds, before the containing directory is `fsync`ed. A failed
directory `fsync` is still reported as an error — the API answers
`500 durability_unconfirmed` — but the write already happened on disk and is
not rolled back from memory. Check the resource before retrying: a retry of
the same mutation is a conflict (`node_exists` / `invalid_transition`), not a
no-op. A corrupt, oversized, symlinked, unknown-field or inconsistent state
file stops the daemon at start-up — topology is never silently reset.

State v2 adds a global activation high-water mark and the latest
activation epoch per node. Strict v1 state is still readable; it acquires
the v2 format on the next committed mutation, not on open. Only a successful
Activate or Undrain allocates an epoch, in the same topology transaction and
under the same writer lock. A legacy Active node is still Active for all
ordinary NetSec queries and routes, but has no new relay authority.

For future Root-Hub composition, the in-process
`NetsecStore::active_owner_epoch` reports an epoch only for an Active node
whose activation was explicitly committed and directory-synced during
this writer's lifetime. A directory fsync failure withdraws this view.
Restart retains the durable counter but withdraws old relay observations:
an operator must explicitly transition an existing Active node through
Drain and Undrain to establish new relay evidence. Until a more complete
durability-reconciliation protocol exists, that conservative rule also
applies to clean restarts. Do not restore an older state snapshot as live
authority while a Hub retains observations. The explicitly allowlisted local
read exposes this same view; it does not open traffic or enable a relay.

## Configuration

`/etc/harw-netsec/config.toml` (no fallback to `$HOME` or the working
directory):

```toml
# socket = "/run/harw/infra/network.sock"
# state_dir = "/var/lib/harw-netsec"
allowed_uids = [0]          # required, non-empty
# owner_epoch_reader_uids = []  # opt-in, read-only, empty by default
# max_body_bytes = 65536
# max_nodes = 4096
# max_connections = 64

[[zones]]
id = "local"
display_name = "Local host"
```

## Running

```text
harw-netsec [--config PATH] [--systemd-socket]
```

SIGTERM/SIGINT stop accepting, let in-flight requests finish (5 s grace) and
remove a socket the daemon bound itself. With `--systemd-socket` the
listener comes from systemd (`LISTEN_PID` must match, `LISTEN_FDS=1`), the
same contract as `harw-warden`:

```ini
# harw-netsec.socket
[Socket]
ListenStream=/run/harw/infra/network.sock
SocketMode=0660
SocketUser=harw-netsec
SocketGroup=harw-network
DirectoryMode=0750
RemoveOnStop=yes

[Install]
WantedBy=sockets.target

# harw-netsec.service
[Service]
Type=simple
User=harw-netsec
ExecStart=/usr/libexec/harw-netsec --systemd-socket
StateDirectory=harw-netsec
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
RestrictAddressFamilies=AF_UNIX
```

## Not yet here

Route/zone write endpoints, heartbeats (`last_seen`), AuthHub-driven
activation (H3), remote node transport (H11), Tower middleware.
