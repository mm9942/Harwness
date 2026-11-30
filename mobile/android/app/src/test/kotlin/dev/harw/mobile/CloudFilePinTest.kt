package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test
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
