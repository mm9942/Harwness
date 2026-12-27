# Paired app session bindings

Compile this standalone leaf against the session protocol and delivery format at a69006623de3d902acaa222c600957f59b03f66c. It supersedes the earlier commitment-only leaf. Integrate the Rust owner and the generated Kotlin bindings in the same native library. No transport signer, app proof, arbitrary work ID or endpoint crosses the foreign interface.

## Native composition

1. Authenticate the local installation and enrollment first. Supply a pinned ConnectionProfile and enrolled NodeContext to NodeEnrollment::connect with the node-enrollment feature, or reuse the existing mobile owner's authenticated SessionPort through Enrollment. The route is explicit. Do not open a second connection to obtain a substitute port. A RemoteSource proves a connection scope only. The trusted owner must attest that the port belongs to that same connection and that the approved app matches the device, owner, profile and signer.
2. Install one native resolver per process with install_native_owner. The resolver may rotate its live backing session. Register one nonzero opaque reference per immutable approval. On disconnect, uninstall, expiration, context or key changes the owner must invalidate CurrentGrant for every outstanding handle. Never use a permanent true implementation. Registration is not a remote grant creation RPC.
3. Use the exact server-issued WorkId and approval binding from the authenticated owner. The latter commits to the exact grant bytes with the server's harwness.app-adapter.approval.v1 context. A newly serialized document is not equivalent. Supply each JobRights permission independently. Use the delivery worker's recipient pin and installation-specific wrapper for resolve. Keep the encrypted intent key separate. Neither the permit nor the decryption key belongs in Kotlin.
4. Give the client store a dedicated private persistent root and a stable partition per owner, app installation, tenant, profile and issuing server. Preserve quarantine evidence. Never treat a deleted, missing, rolled-back or incompatible store as a new enrollment. Reconcile with the server before reissuing anything. A local receipt cache cannot authorize execution or replace server accounting.

## Android operations

- lookupRegisteredApp initializes custody once after authenticated issuance. restoreRegisteredApp reopens existing state after the owner has revalidated the same operation. Restored write handles cannot resend. A missing handle means no access.
- job().submitOnce consumes durable intent first. On uncertain delivery use status. resultCommitment persists the authenticated commitment. resolveText requires that exact commitment and independent recipient approval. Return plain text to the owning renderer only. Never interpret as markup or commands.
- canControl checks each right. control requires the last observed revision. On an ambiguous outcome refresh status and reconcile. Never replay the same control revision.
- message().submitTextOnce uses a separately approved session, cursor and message key. responses().page(0, 0) starts at the owner-approved upper bound. Use the returned durable and live cursor for the preceding page. Authorize the exact response turn independently. Queue position does not identify the turn. Only explicit final assistant text is returned.
- The native composition must provide a live SessionPort implementation overriding app_adapter_job, including the response guard. A default unsupported port does not confer access. No direct provider call or agent tools are exposed.

This is a source integration. Native build, Kotlin generation, live registration and device acceptance require separate verification.
