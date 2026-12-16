package dev.harw.mobile

import com.google.gson.JsonParser
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test
import uniffi.harw_mobile_ffi.OwnerStatusHubPin
import uniffi.harw_mobile_ffi.ServerProfile

class CloudFilePinTest {
    private val pinned = ServerProfile(
        version = 1U,
        label = "Workstation",
        endpoint = "127.0.0.1:7410",
        serverNodeId = "source-one",
        serverPublicKeyHex = "01".repeat(1952),
        onion = "first.onion:443",
    )

    @Test
    fun manualImportPersistsOnlyTheRevalidatedPublicProfile() {
        for (endpoint in listOf(pinned.endpoint, "")) {
            val original = pinned.copy(
                label = "Workstation \"East\"",
                endpoint = endpoint,
                adminUrl = "https://admin.example",
                ownerStatusHub = OwnerStatusHubPin("hub", "03".repeat(1952), "private.onion:443"),
            )
            val parsed = mutableListOf<String>()
            val (cached, stored) = publicFilePin("selected document") { text ->
                parsed += text
                if (parsed.size == 1) original else {
                    val fields = JsonParser.parseString(text).asJsonObject
                    val names = setOf("version", "label", "server_node_id", "server_public_key_hex", "onion")
                    assertEquals(if (endpoint.isEmpty()) names else names + "endpoint", fields.keySet())
                    ServerProfile(
                        version = fields["version"].asLong.toUInt(),
                        label = fields["label"].asString,
                        endpoint = fields["endpoint"]?.asString.orEmpty(),
                        serverNodeId = fields["server_node_id"].asString,
                        serverPublicKeyHex = fields["server_public_key_hex"].asString,
                        onion = fields["onion"].asString,
                    )
                }
            }
            assertEquals(listOf("selected document", stored), parsed)
            assertEquals(original.copy(adminUrl = null, ownerStatusHub = null), cached)
        }
    }

    @Test
    fun aChangedPinOrUnparseableProjectionCannotBeStored() {
        for (changed in listOf(
            pinned.copy(serverNodeId = "other"),
            pinned.copy(serverPublicKeyHex = "02".repeat(1952)),
            pinned.copy(onion = "other.onion:443"),
            pinned.copy(endpoint = "127.0.0.1:8080"),
            pinned.copy(ownerStatusHub = OwnerStatusHubPin("hub", "03".repeat(1952), "private.onion:443")),
        )) {
            val failure = assertThrows(CloudFileException::class.java) {
                publicFilePin("input") { if (it == "input") pinned else changed }
            }
            assertEquals(CloudFileIssue.IdentityChanged, failure.issue)
        }
        val invalid = assertThrows(CloudFileException::class.java) {
            publicFilePin("input") { if (it == "input") pinned else error("invalid projection") }
        }
        assertEquals(CloudFileIssue.InvalidProfile, invalid.issue)
    }

    @Test
    fun sameLabelCanReferToTwoIndependentlyPinnedDevices() {
        checkFilePin(pinned.copy(label = "Renamed"), listOf(pinned))
        checkFilePin(pinned.copy(serverNodeId = "source-two", serverPublicKeyHex = "02".repeat(1952),
            onion = "second.onion:443"), listOf(pinned))
    }

    @Test
    fun knownIdentityCannotBeReboundToAnotherKeyOrLocator() {
        val conflicts = listOf(
            pinned.copy(serverNodeId = "source-two"),
            pinned.copy(serverPublicKeyHex = "02".repeat(1952)),
            pinned.copy(onion = "second.onion:443"),
        )
        for (candidate in conflicts) {
            val error = assertThrows(CloudFileException::class.java) { checkFilePin(candidate, listOf(pinned)) }
            assertEquals(CloudFileIssue.IdentityChanged, error.issue)
        }
    }

    @Test
    fun directOnlySourceIsRejectedBeforeOpeningAnyConnection() {
        val error = assertThrows(CloudFileException::class.java) { checkFilePin(pinned.copy(onion = null), emptyList()) }
        assertEquals(CloudFileIssue.OnionRequired, error.issue)
    }
}
