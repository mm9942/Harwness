# Provision Client and Internal locator authorities

Use this procedure once for a **new deployment**. It creates two independent
ML-DSA-87 keys for signing address changes. The Client controller uses one
key and the Internal controller uses the other. The command runs offline.
It leaves Tor identities, transport keys, controller journals, recipient
enrollment and publication unchanged.

## Create the pair

Use the Linux gateway account and a build with the `onion` feature. Running
the Internal controller also requires `onion-internal-probe`. Choose a
private parent owned by that account. Keep it separate from publications,
journals, backups of the fixed Onion identity, recovery exports, exchanges
and operator control directories. Use an absolute path without symlinks or
`..` components. The final destination must be absent.

For example, with an existing private `/srv/harw` directory, run

```sh
umask 077
mkdir -m 700 /srv/harw/locator-keys
pair=/srv/harw/locator-keys/deployment-01
harw admin onion-locator-authorities --directory "$pair" provision
```

The command creates each role directory with mode `0700`. Each holds
`locator-authority.pk8` and `locator-authority-pair-v1.json` with mode
`0600`. **The PKCS#8 files contain unencrypted private keys.** Restrict
access to the service account and protect the storage and any backups.
Keep the two files for each role together. Only the public pin report
goes to standard output.

## Record the independent pins

Retain the public report separately from the service files. Verify the
full public key fingerprints and the intended deployment and recipients
through the trusted enrollment channel. To read the same public report
again, run

```sh
harw admin onion-locator-authorities --directory "$pair" inspect
```

Select one report member for each controller. Replace `$pair` with its
actual absolute path in JSON.

| Report member | Controller configuration | `authority_directory` |
|---|---|---|
| `client` | `HARW_ONION_ROLLOVER_CONFIG` | `$pair/harw-locator-v1-client` |
| `internal` | `HARW_AGENT_INTERNAL_ROLLOVER_CONFIG` | `$pair/harw-locator-v1-internal` |

Copy `authority_public_key_hex` to the controller's top level and
`authority_id` and `authority_version` into its `scope`. The ID identifies
the role and both ordered public fingerprints. Keep the exact directory
names and IDs. Use `authority_fingerprint_hex` for the independent review.
The controller rejects extra fields, so omit this fingerprint field from
the configuration. Give each recipient only its approved public role with
the matching pin. Keep the authority directories local.

Continue with the [controller setup](../planning/onion-dual-plane/09-rotation-integration.md),
[Internal recipient enrollment](../setup/onion-internal-recipient.md)
and [supervised address changes](supervised-onion-rollover.md).
The controller's `provision` setting initializes its journal separately.
Retain each checkpoint independently. Each
[additional required Client recipient](managed-client-recipients.md)
needs a dedicated signer of its own.

## Handle an interruption

Both roles become visible together at the chosen destination. An existing
destination blocks `provision`, even when empty. If output was lost after
the installation, use `inspect` and compare the result with independently
retained enrollment data. A successful inspection verifies the current
files only. Resolve any storage or sync errors before enrollment.

If only a private `.harw-locator-pending-…` directory remains, preserve it
for review as sensitive key material. The command refuses to resume that
partial write. For a fresh deployment with no pins issued, resolve the
storage problem and choose a new destination. For an enrolled deployment,
recover the original keys, role records and independent pins or arrange
trusted re-enrollment. Creating another pair cannot restore a signed
history or replace a missing checkpoint.
