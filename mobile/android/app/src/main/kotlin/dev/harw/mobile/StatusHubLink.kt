package dev.harw.mobile

import com.google.gson.JsonObject
import com.google.gson.JsonParser
import com.google.gson.Strictness
import com.google.gson.stream.JsonReader
import com.google.gson.stream.JsonToken
import java.io.StringReader
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.OwnerStatusHubPin
import uniffi.harw_mobile_ffi.RoutePreference
import uniffi.harw_mobile_ffi.ServerProfile

internal class StatusHubIdentityMissing : IllegalStateException()
internal class StatusHubCheckpointPresent : IllegalStateException()
internal class StatusHubLinkChanged : IllegalStateException()

internal fun WorkspaceState.canLinkStatusHub(): Boolean =
    !local && !workerProfile && canSetUp && !forgetting && !stopping && !creating &&
        phase == ConnectionPhase.DISCONNECTED && generation == null && pendingActions.isEmpty() &&
        routePreference == RoutePreference.ONION && profileCatalog.active != null &&
        profile?.onion != null && profile.ownerStatusHub == null

// Importing a server profile does not enroll the phone. A restored phone can
// already have a saved key before the native core publishes its node ID.
internal fun WorkspaceState.checkStatusHubStorage(saved: SessionProfileCatalog, hasIdentity: Boolean) {
    check(profileCatalog == saved)
    if (!hasIdentity) throw StatusHubIdentityMissing()
}

// A file and a QR decode to the same small, closed document. Reject duplicate
// names before creating the tree and accept no embedded profile or route options.
private fun JsonReader.hubFields(nested: Boolean): JsonObject {
    val result = JsonObject()
    val fields = if (nested) setOf("node_id", "public_key_hex", "onion")
        else setOf("version", "owner_node_id", "owner_key_sha256", "owner_onion", "owner_status_hub")
    beginObject()
    while (hasNext()) {
        val name = nextName()
        require(name in fields && !result.has(name))
        when (name) {
            "owner_status_hub" -> result.add(name, hubFields(true))
            "version" -> {
                require(peek() == JsonToken.NUMBER && nextString() == "1")
                result.addProperty(name, 1)
            }
            else -> {
                require(peek() == JsonToken.STRING)
                result.addProperty(name, nextString())
            }
        }
    }
    endObject()
    require(result.size() == fields.size)
    return result
}

internal fun reviewedPublicKeyFingerprint(publicKey: String): String {
    require(publicKey.length == 1952 * 2 && publicKey.all { it in '0'..'9' || it in 'a'..'f' })
    val raw = publicKey.hexToByteArray()
    require(raw.any { it != 0.toByte() })
    return sha256Hex(raw)
}

// Only display in a non-selectable secure dialog. The same Owner and Hub
// node IDs can occur on different saved rows after a key or address change.
internal fun savedStatusHubReview(
    profile: ServerProfile?,
    worker: Boolean,
    label: (Int) -> String,
): List<String>? {
    if (worker) return null
    val chat = profile?.onion ?: return null
    val hub = profile.ownerStatusHub ?: return null
    return listOf(
        label(R.string.harw_route_onion_address), chat,
        label(R.string.harw_link_hub_node), hub.nodeId,
        label(R.string.harw_route_status_hub_address), hub.onion,
        label(R.string.harw_link_hub_fingerprint), reviewedPublicKeyFingerprint(hub.publicKeyHex),
    )
}

/** A review is valid only for the exact disconnected visit which opened the picker. */
internal class StatusHubLink private constructor(
    val source: WorkspaceState,
    val recoveryTicket: Long,
    val next: SessionProfileCatalog,
    val profile: ServerProfile,
    val hubFingerprint: String,
) {
    val hub = requireNotNull(profile.ownerStatusHub)

    fun current(state: WorkspaceState, ticket: Long, busy: Boolean): Boolean =
        state === source && state.canLinkStatusHub() && ticket == recoveryTicket && !busy

    fun distinctFrom(deviceId: String, key: String): Boolean =
        deviceId != hub.nodeId && deviceId != profile.serverNodeId &&
            key != hub.publicKeyHex && key != profile.serverPublicKeyHex

    companion object {
        fun review(
            source: WorkspaceState,
            recoveryTicket: Long,
            document: String,
            parseProfile: (String) -> ServerProfile,
        ): StatusHubLink {
            require(source.canLinkStatusHub() && document.encodeToByteArray().size in 1..(16 * 1024))
            val row = requireNotNull(source.profileCatalog.active)
            val saved = parseProfile(row.document)
            require(saved == source.profile && saved.ownerStatusHub == null)
            val link = JsonReader(StringReader(document)).use {
                it.strictness = Strictness.STRICT
                val fields = it.hubFields(false)
                require(it.peek() == JsonToken.END_DOCUMENT)
                fields
            }
            require(link["owner_node_id"].asString == saved.serverNodeId &&
                link["owner_key_sha256"].asString == reviewedPublicKeyFingerprint(saved.serverPublicKeyHex) &&
                link["owner_onion"].asString == saved.onion)
            val hub = link.getAsJsonObject("owner_status_hub")
            val pin = OwnerStatusHubPin(hub["node_id"].asString, hub["public_key_hex"].asString, hub["onion"].asString)
            val digest = reviewedPublicKeyFingerprint(pin.publicKeyHex)
            // The native profile parser checks both v3 addresses, node IDs and
            // public keys, including independence. Keep every other field exact.
            val merged = JsonParser.parseString(row.document).asJsonObject.apply {
                add("owner_status_hub", hub)
            }.toString()
            val profile = parseProfile(merged)
            require(profile == saved.copy(ownerStatusHub = pin))
            val next = source.profileCatalog.copy(rows = source.profileCatalog.rows.map {
                if (it.id == row.id) row.copy(document = merged) else it
            }).bindRecoveryAfter(source.profileCatalog)
            return StatusHubLink(source, recoveryTicket, next, profile, digest)
        }
    }
}
