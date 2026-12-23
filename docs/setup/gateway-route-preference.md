# Gateway route preference

The Android client's default for a new or unrecognized profile is **Onion only
(no direct gateway connection)**. This applies to session traffic, reconnects,
and the gateway API used for provider-link commands. If the profile has no
valid v3 Onion locator, or Tor cannot connect, Harw reports the failure rather
than resolving or dialing the gateway's direct locator. A profile intended
only for Onion may omit the `endpoint` field, or leave it empty.

Only an explicit route choice for the exact current profile may permit direct
TCP. An Onion-first fallback mode tries Onion first, then the configured
direct endpoint if authorized and if the failure is eligible for fallback.
Direct-only is a separate opt-in. A different node, key, direct endpoint or
Onion locator requires its own choice. Labels do not authorize routing.
Changing the active policy cancels retained dials/reconnects. This controls the
Harw-to-Gateway path, not the Android browser's separate setup traffic or the
network traffic necessary to reach Tor relays.

## Enroll and verify a separate Android Status Hub

Chat connects to the Owner. A status check also authenticates a separate Hub.
The [phone host provisioner](phone-owner-profile.md) configures terminal,
command and DoD access. It cannot grant Hub Observe.

### Prepare one authorized chat

1. Use the original enrolled phone, its existing Keystore identity and a hosted
   session it created. [Check membership](cloud-device-membership.md) for that
   exact device, node, tenant and full key fingerprint on the Gateway profile.
2. Follow the [Linux placement listener setup](../planning/99-cloud-hub-mtls-tor/owner-placement-listener.md)
   with `owner-placement-hub-onion` and separate Hub identity and storage.
   For initial assignment, stop and fence the Owner during maintenance.
   Align NetSec to the next Owner epoch and use
   `harw gateway owner-hub-prepare-session --config /absolute/private/session-selection.toml`.
   Keep the output private. Install its report assignment at the Owner and
   Observe grant at the Hub. Pin the policy revision and SHA-256. Reconcile
   existing assignments separately before changing epochs.
3. On the Owner, enable the Onion listener, set `HARW_DIRECT_OWNER_STATUS_INSTANCE`
   to the assigned instance and `HARW_DIRECT_OWNER_PLACEMENT=1`. Pin the Hub
   in the transport peer file and in `session-host/remote/owner-placement-hub.toml`.
   Keep the Hub out of the device registry. Match the epoch and independent
   process public key on both sides. Supply the Owner's matching systemd
   credential `harw-owner-observe-ml-dsa-65`.
4. For static Chat, set `proof_onion` on the Hub's Owner row to the verified
   Chat locator. Start the configured Owner and run the separate Hub with
   `harw gateway owner-placement-hub --config /absolute/private/owner-hub.toml`.
   Require a fresh report for this assignment.

### Monitor Owner reports

The Owner gateway logs `Owner Hub confirmed all assigned reports` when it first
receives a successful response for every assignment. A delayed or failed report
logs `Owner Hub report confirmation unavailable` once. The next confirmation
requires a successful response for each assignment after that warning. A later
failure for any one of them puts it back on the waiting list. Both messages
omit session identifiers, addresses and content.

The Hub logs `Owner Hub accepted a fresh authenticated owner report` when an
assignment becomes current. Renewals of a current assignment can be silent.
A gateway running an older build may log only the warning. Silence after a
warning leaves recovery unconfirmed on that build. A positive gateway report
describes acknowledgments at that time. Verify current access separately
from the assigned phone.

### Prepare the private profile

Add `owner_status_hub` to the trusted Chat profile. Replace all placeholders
in this Onion-only example with independently verified details.

```json
{
  "version": 1,
  "label": "Owner Chat",
  "server_node_id": "<owner-node>",
  "server_public_key_hex": "<owner-transport-public-key>",
  "onion": "<chat-v3-host>.onion:443",
  "owner_status_hub": {
    "node_id": "<hub-node>",
    "public_key_hex": "<hub-transport-public-key>",
    "onion": "<hub-v3-host>.onion:443"
  }
}
```

Use distinct v3 hosts and the actual virtual ports. Device, Owner and Hub need
distinct node IDs and keys. Use full raw ML-DSA-65 transport public keys
(3,904 hex digits). Omit fingerprints, process keys and secrets.

### Add the Hub to a saved Owner profile

On the operator machine, save the verified profile above as
`private-owner-with-hub.json` in a private directory. Use a regular file
owned by the operator with mode `0600` and no other hard links. The export
accepts the static fields shown above and an optional direct endpoint.
Leave out admin URLs, unrelated settings, enrollment data and private keys.

Use lowercase Onion addresses and keep the input at or below 16 KiB.
Work in that private directory outside the checkout. Set `tool` to the
absolute script path in your checkout and choose unused output names.
Creating the QR code is optional and requires `python3-segno`.

```sh
tool=/absolute/path/to/checkout/mobile/scripts/status-hub-qr
"$tool" --phone-file private-owner-with-hub.json harw-status-hub.json
"$tool" harw-status-hub.json harw-status-hub.svg
```

The first command binds the Hub to the existing Owner node, the SHA-256
of its raw public key and its exact Chat Onion address, including the port.
The file omits the label, direct endpoint and raw Owner key. Both commands
work offline and refuse to overwrite an existing destination. The outputs
contain private routing information. Keep them out of source control, logs
and public update channels.

On the original phone, disconnect and select the enrolled static Owner
profile. Choose **Onion only** and **Add Status Hub from file** or
**Scan Status Hub QR code**. Use only the companion document or its QR.
Compare the Hub address, node ID and SHA-256 fingerprint with independent
operator records. Save only if all three match and the Chat address stays
unchanged. An outstanding receipt or saved personal selection can block a
change. Resolve the receipt first and keep the original device identity.
This import cannot enroll the phone, activate the Hub or grant Observe.

### Import a complete profile

1. While disconnected, import the trusted UTF-8 JSON file (up to 128 KiB)
   with **Profil importieren** or **Profil ersetzen**. Ordinary pairing QR codes and
   online enrollment carry no second pin. The separate Status Hub QR is for
   an existing Owner profile.
2. In connection settings, visually compare **Saved chat Onion address** and
   **Saved Status Hub Onion address** with the trusted records. Both appear
   as non-selectable text without a copy action. Avoid screenshots. Expect
   **Configured · not independently verified**. Without a Hub pin, Chat
   remains available and the status action is absent.
3. If using a managed successor, complete the opt-in below before connecting.
   Select **Onion only**. Adding the Hub alone can preserve a previous direct
   route preference. Connect and confirm **Live · Onion**.

### Verify on the original phone

Open the assigned chat and select **Chat settings → Verify owner status**.
Keep the sheet open until the result arrives. If the action is missing,
check the profile, live Onion attachment and any VPN binding to that route.
Even with both pins saved, the action is hidden on Direct IP and whenever
the native route check fails. Reopen the sheet after establishing an eligible
Onion attachment. The action should return.

A verified status can be `idle`, `active`, `interrupted` or `failed`.
**Owner status could not be verified** means the check itself failed.
After success, connection settings show
**Last check on this connection succeeded**. Settings start no check.
Repeat after reconnecting or changing profiles.

In an isolated acceptance setup, withdraw only the Hub. A fresh check must
fail and clear the success indicator while Chat stays usable. Restore the same
Hub, wait for a fresh Owner report and repeat. Record build, route and outcomes
without identifiers. A CLI check cannot establish the phone result.

### Opt in separately for a managed Client successor

On the disconnected non-Worker profile choose **Import Onion rollover role**.
Use the separately issued version 1 JSON role (up to 16 KiB) with
`genesis_locator`, `scope` and `authority_public_key_hex`.
Compare the Client scope, original recipient, revisions, genesis locator and
authority fingerprint against independent enrollment records before confirming.
The role requires Onion. Keep the saved Chat address at genesis and the
independently pinned Hub unchanged.

Follow [Managed Owner Status commissioning](../design/managed-owner-status.md).
Require a confirmed signed Client Commit above generation one, Owner
`managed_status = true` and the Hub's `[owners.managed_observer]` with the
verified Client history, independent signed checkpoint and retained floor.
Omit static proof endpoints on this row. Repeat the phone check on the
committed successor. If proof is unavailable, preserve the floor and pins
and investigate the failed check without reverting to a predecessor or TCP.

Before the first Client Commit, a separate generation-one lane can carry the
status check. The Owner enables it with `genesis_status = true`, the Hub with
`genesis_proof_file`. It ends at the first signed Commit and never replaces the
managed check above. The lane is written in the source, but nothing of it has
been built or tested yet, so do not rely on it. See
[Status before the first Commit](../design/managed-owner-status.md#status-before-the-first-commit).

## CLI host aliases

`harw attach --host <alias>` and `harw gateway control --host <alias>` accept the
following existing alias record shape, with the route conveyed by the locator:

- `node:<v3-onion-address>:<port>`: embedded Tor only. Requires a CLI compiled
  with the `onion` feature. A bad locator, absent Tor support or a failed Tor
  dial never invokes direct TCP or the system DNS for that hostname.
- `node-direct:<host-or-IP>:<port>`: deliberate direct TCP opt-in for this
  alias. A hostname uses the regular resolver. Do not put an Onion locator
  in this form.
- `unix:<absolute-socket-path>`: unchanged local transport.

Both Node forms require the existing `expected_node` field and its valid
public-key pin in the selected profile's trust store. A legacy `node:` record
with a non-Onion hostname or IP is still readable as local inventory but is
not dialed. The operator must replace it with an approved Onion address or
decide explicitly to opt that alias in with the `node-direct:` prefix. The CLI
does not silently upgrade aliases or fall back between transports.

## Direct owner status (optional, read only)

A SessionHost operator can explicitly enable exact-session status on its
existing authenticated Node listener by defining
`HARW_DIRECT_OWNER_STATUS_INSTANCE` at service startup. The value is an
operator-chosen instance label, not a credential or proof of a Root-Hub
process key. Omission leaves the operation off. The server refuses the
opt-in without current verified peer pins, an active enrolled device and a
mounted membership authority.

A device already enrolled at that owner can request the single status it is
authorized to observe using the owner's explicitly configured Node alias:

```sh
harw gateway control --host OWNER_ALIAS direct-owner-status SESSION_ID
```

The command honors the alias's Onion-only or explicitly approved direct
route; it never uses a local socket or an alternate route. It returns one of
`idle`, `active`, `interrupted`, or `failed`, not a transcript or a control
handle. This is a direct device-to-owner request, not a Root-Hub relay or a
claim that an owner's process generation was verified across two links.
