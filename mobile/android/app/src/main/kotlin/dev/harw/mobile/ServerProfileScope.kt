package dev.harw.mobile

import java.security.MessageDigest
import java.util.Base64
import uniffi.harw_mobile_ffi.ServerProfile

private val legacyTorProfileLabel = Regex("Harw Tor [0-9]+\\.[0-9]+\\.[0-9]+")

/** Old exported profiles included the exporting app's release in their server name. */
internal fun serverProfileLabel(label: String): String =
    if (legacyTorProfileLabel.matches(label)) "Harw Tor" else label

/** Use the same normalized transport identity as Rust's profile and submission cache. */
internal fun ServerProfile.windowKey(): String {
    val identity = "$endpoint\n$serverNodeId\n$serverPublicKeyHex"
    val digest = MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray())
    return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
}

/** Fleet visits retain the independently pinned session route and the reviewed control identity. */
internal fun WorkspaceState.sessionSourceKey(): String? {
    val selected = profile ?: return null
    val worker = profileCatalog.active?.worker ?: return selected.windowKey()
    val identity = listOf(
        "harw:fleet-session-source:v1", selected.routePreferenceKey(), worker.fleet,
        worker.originNode, worker.originPin, worker.originOnion, worker.originGeneration.toString(),
        worker.node, worker.pin, worker.controlOnion,
    ).joinToString("\n")
    val digest = MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray())
    return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
}

internal fun ServerProfile.dodSourceKey(): String {
    val identity = "harw:dod-source:v1\n${windowKey()}\n${onion.orEmpty()}"
    val digest = MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray())
    return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
}

/** ChatGPT installation identity follows the pinned gateway, not its selected route or endpoint. */
internal fun ServerProfile.chatgptGatewayScope(): String =
    chatgptGatewayScope(serverNodeId, serverPublicKeyHex)

internal fun chatgptGatewayScope(serverNodeId: String, serverPublicKeyHex: String): String {
    require(serverNodeId.isNotBlank() && serverNodeId.none(Char::isISOControl))
    require(serverPublicKeyHex.isNotEmpty() && serverPublicKeyHex.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' })
    val identity = "harw:siwc-gateway:v1\u0000$serverNodeId\n${serverPublicKeyHex.lowercase(java.util.Locale.ROOT)}"
    return Base64.getUrlEncoder().withoutPadding().encodeToString(
        MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray()),
    )
}

/** Intent and Compose restoration bind a chat to one backend, enrollment
 * and exact profile. A session ID by itself carries no route information. */
internal fun WorkspaceState.windowOwnerKey(): String? {
    val scope = sessionHomeScope(this) ?: return null
    if (scope.backend == SessionHomeBackend.Local) return "local:${scope.profileId}"
    val route = profile?.routePreferenceKey() ?: return null
    return "cloud:${scope.profileId}:$route"
}

internal fun windowCanRestore(expected: String?, source: WorkspaceState): Boolean =
    expected != null && source.canSetUp && !source.forgetting &&
        source.phase != uniffi.harw_mobile_ffi.ConnectionPhase.REVOKED && expected == source.windowOwnerKey()
