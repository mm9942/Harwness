# Optional DoD wake relay for Linux

This reference deployment starts one short-lived process per admitted Unix
connection. It is disabled by default and independent of the app update
publisher. No keys, device registrations or live-send tools are provided.
The [gateway](../../docs/planning/dod-onion-terminal/07-dod-watch-deployment.md)
owns enrollment, user consent, grants, revocation, rate limits and the durable
inbox. Direct delivery over the authenticated connection remains available
without this relay.

Wake registration requires a dedicated non-root gateway running its own
local DoD dispatcher. The installed Owner profile uses a root gateway with
`HARW_DOD_OWNER_CONFIG`. It keeps direct notifications for connected phones
and skips FCM registration. Leave the three wake variables unset there.
Keep the socket and gateway UID checks in place.

## Trust and privacy

The gateway must check the current grant and registration at dispatch and
commit exactly one local write. Release its authority lock before waiting for
the provider result. Once handed off, a wake may arrive after revocation.
The phone must check current consent and authenticate to the source again
before showing details. A wake has no authority to open evidence, answer a
question or approve an action.

Enabling this path permits direct Google egress outside Tor. Google and its
network providers can observe connection timing and source addresses. Google
also receives the project, service identity, target registration token and
opaque random hint. Use a fresh, independent 32-byte random hint per wake.
Never derive it from evidence, credentials, device IDs or stable identifiers.
The relay cannot verify randomness or independently attest device consent.
It trusts the one dedicated gateway UID. Do not share that UID with other
workloads or grant interactive access.

## Provisioning after deployment review

1. Use the existing approved Android Firebase project. Create a separate
   service account named `harw-dod-wake` in that project. Grant only
   [`cloudmessaging.messages.create`](https://firebase.google.com/docs/projects/iam/permissions)
   through a project-scoped custom role. This permission allows sending
   within that project. The relay code enforces the single-device payload.
   Never share the account, private key or host identity with the update
   publisher. The update service's credentials and ambient Google credentials
   are ignored.
2. Use a host with Linux `SO_PEERCRED`, systemd with
   [encrypted credentials](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#Credentials),
   an up-to-date system trust store, Python 3.10+ and a maintained system
   installation of [google-auth 2.x](https://google-auth.readthedocs.io/en/latest/reference/google.oauth2.service_account.html)
   with its cryptography backend. The unit runs `/usr/bin/python3 -I -B`.
   Keep the interpreter, dependencies and script root-controlled. Install
   `dod_relay.py` at `/usr/local/libexec/harw-dod-relay/dod_relay.py` and
   both unit files in `/etc/systemd/system/`.
3. Install `harw-dod-relay.conf` in `/etc/sysusers.d/` and provision the
   accounts with systemd-sysusers. Give only the dedicated gateway membership
   in `harw-dod-wake`. Restart the gateway when changing its groups. The
   non-login relay user `harw-dod-relay` needs no supplemental groups,
   Sentinel exports, Harw home, Warden socket, proof keys or shell.
4. Create root-owned `/etc/harw-dod-relay` with mode 0700. Set two values
   in its root-only `relay.env` file, replacing both placeholders.

   ```text
   HARW_DOD_GATEWAY_UID=<dedicated non-root gateway numeric UID>
   HARW_DOD_FCM_PROJECT=<approved existing Firebase project ID>
   ```

   Provision the dedicated service-account JSON as an encrypted systemd
   credential named `dod-fcm` in `/etc/harw-dod-relay/dod-fcm.cred` (root,
   mode 0600). Use a protected input stream to `systemd-creds encrypt`
   with `--name=dod-fcm`. Keep plaintext out of command arguments, logs,
   environment variables, temporary files, backups and the repository. The
   service reads only its systemd-provided private credential file, checks
   the exact project, account email and Google token endpoint, and uses the
   Firebase messaging scope. OAuth and registration tokens live only in
   process memory. Rotate the encrypted file atomically and revoke retired
   keys after draining in-flight instances.
5. Restrict outbound access to the host resolver and direct verified HTTPS
   to `oauth2.googleapis.com` and `fcm.googleapis.com`. Enforce any required
   egress policy at the host or network layer. The software pins both
   destinations and uses no proxy, redirect, application retry or shell.
   The systemd address family filter alone cannot restrict DNS names.
6. Only after explicit opt-in, create the root-owned `enabled` marker in
   that directory, reload systemd and enable/start `harw-dod-relay.socket`.
   Keep the service template socket-activated. The system manager owns
   `/run/harw-dod-relay/` (0755) and `wake.sock` (root:harw-dod-wake,
   0660). Ensure all parent directories are root-controlled. The gateway
   must verify that socket and pin the system manager's peer UID 0. Each
   worker verifies the gateway's exact UID through the accepted descriptor.
   Group membership alone grants no send authority.

To disable, turn off gateway dispatch and device registration, remove the
marker, stop and disable the socket and stop any remaining service instances.
Revoke the dedicated credential if retiring the deployment. A request
already accepted by Google cannot be recalled.

## Local protocol

Write one compact ASCII JSON object followed by LF, at most 4608 bytes
including LF, then half-close writes. No duplicate keys, extra fields,
escapes, extra whitespace or additional frames are accepted.

| Field | Required value |
|---|---|
| `version` | Integer 1 |
| `token` | 32 to 4096 characters from `[A-Za-z0-9._:-]` |
| `hint` | 64 lowercase hexadecimal characters |
| `expires_unix` | Integer Unix seconds greater than now and at most 30 seconds ahead |

The relay checks expiry before authentication, after OAuth and immediately
before the [FCM HTTP v1 send](https://firebase.google.com/docs/reference/fcm/rest/v1/projects.messages/send)
on the connected TLS socket. The sole destination is
`https://fcm.googleapis.com/v1/projects/<approved project>/messages:send`.
The request contains one target token, string data fields `version=1`,
`type=dod_wake` and `hint`, plus [Android settings](https://firebase.google.com/docs/reference/fcm/rest/v1/projects.messages)
for HIGH priority and a TTL rounded down to the remaining whole seconds
(0 means immediate delivery only). This bounds requested provider storage.
Devices can still see delayed, duplicate or missing wakes.

The worker returns one LF-terminated status. `accepted` indicates provider
acceptance only. `invalid` requires an HTTP 404 with matching NOT_FOUND and
the specific [FCM UNREGISTERED detail](https://firebase.google.com/docs/cloud-messaging/error-codes).
The gateway may remove only the exact registration generation sent. Treat
`unavailable`, EOF, malformed replies, overload and a 12-second gateway
timeout as an unknown outcome. Keep the inbox and registration intact.
Do not blindly retry. The process deadline is 8 seconds, backed by a
9-second systemd runtime limit. No relay queue, delivery journal, raw
provider output or token logging is maintained.

## Offline contract tests

From this directory, `python3 -B -m unittest test_dod_relay` uses synthetic
inputs, fake sockets, fake HTTPS responses and a mocked credentials library.
It requires no Google account or installed relay. Passing these tests would
leave real systemd activation, credential provisioning, device delivery,
Doze, rotation, revocation and background behavior for separate acceptance.
