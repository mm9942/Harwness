package dev.harw.mobile

import androidx.lifecycle.SavedStateHandle
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.OwnerStatusHubPin
import uniffi.harw_mobile_ffi.RoutePreference
import uniffi.harw_mobile_ffi.ServerProfile

class StatusHubLinkTest {
    private val ownerKey = ByteArray(1952) { 1 }
    private val otherKey = ByteArray(1952) { 2 }
    private val owner = ServerProfile(
        version = 1u, label = "saved", endpoint = "existing", serverNodeId = "owner",
        serverPublicKeyHex = ownerKey.toHexString(), onion = "chat-locator", adminUrl = "preserved",
    )
    private val pin = OwnerStatusHubPin("hub", otherKey.toHexString(), "hub-locator")
    private val row = SavedSessionProfile("selected", """{"label":"saved","endpoint":"existing","admin_url":"preserved"}""")
    private val catalog = SessionProfileCatalog(
        List(15) { SavedSessionProfile("other-$it", "{}") } + row, row.id,
    )
    private val source = WorkspaceState(
        profile = owner, profileCatalog = catalog, setupPending = false, deviceNodeId = "device", sessionResetEpoch = 8,
    )
    private fun document() = JsonObject().apply {
        addProperty("version", 1)
        addProperty("owner_node_id", owner.serverNodeId)
        addProperty("owner_key_sha256", sha256Hex(ownerKey))
        addProperty("owner_onion", owner.onion)
        add("owner_status_hub", JsonObject().apply {
            addProperty("node_id", pin.nodeId)
            addProperty("public_key_hex", pin.publicKeyHex)
            addProperty("onion", pin.onion)
        })
    }

    // Only the native v3 address and key validation is substituted on the JVM.
    private fun parse(json: String): ServerProfile {
        val fields = JsonParser.parseString(json).asJsonObject
        val hub = fields.remove("owner_status_hub")
        check(fields == JsonParser.parseString(row.document))
        if (hub == null) return owner
        check(hub == document()["owner_status_hub"])
        return owner.copy(ownerStatusHub = pin)
    }

    private fun review(text: String = document().toString()) = StatusHubLink.review(source, 5L, text, ::parse)

    @Test
    fun onlyTheReviewedRowChangesEvenWhenTheCatalogIsFull() {
        val link = review()
        val restored = SessionProfileCatalog.decode(link.next.encode())
        assertEquals(catalog.activeId, restored.activeId)
        assertEquals(16, restored.rows.size)
        assertTrue(catalog.rows.dropLast(1) == restored.rows.dropLast(1))
        assertTrue(parse(checkNotNull(restored.active).document) == owner.copy(ownerStatusHub = pin))
        assertEquals(sha256Hex(otherKey), link.hubFingerprint)
        assertFalse(link.distinctFrom(pin.nodeId, "different"))
        assertFalse(link.distinctFrom("device", pin.publicKeyHex))
        assertFalse(link.distinctFrom("device", owner.serverPublicKeyHex))
        val linked = source.copy(profile = link.profile, profileCatalog = link.next)
        assertFalse(linked.canLinkStatusHub())
        assertEquals(source.profileVisit(), linked.profileVisit())
        assertEquals(source.sessionSourceKey(), linked.sessionSourceKey())
        assertNull(linked.ownerStatusHubVerification)
        val window = HarwWindowModel(SavedStateHandle())
        window.edit(ChatFileSlot(ChatFileOwner.of(source), "session"), "unsent")
        fun draft(state: WorkspaceState) = window.draft(ChatFileSlot(ChatFileOwner.of(state), "session")).text
        assertEquals("unsent", draft(linked))
        assertEquals("", draft(linked.copy(sessionResetEpoch = 9)))
        assertEquals("", draft(linked.copy(profile = link.profile.copy(onion = "changed"))))
    }

    @Test
    fun rejectWrongOwnerUnknownFieldsDuplicatePinsAndFullProfileDocuments() {
        val text = document().toString()
        for (invalid in listOf(
            row.document, text + "{}", " ".repeat(16384) + text,
            text.replace("\"version\":1", "\"version\":1,\"version\":1"),
            text.replace("\"node_id\":", "\"node_id\":\"duplicate\",\"node_id\":"),
            document().apply { addProperty("version", "1") }.toString(),
            document().apply { addProperty("endpoint", "replacement") }.toString(),
            document().apply { addProperty("owner_onion", "other") }.toString(),
            document().apply { addProperty("owner_node_id", "other") }.toString(),
            document().apply { addProperty("owner_key_sha256", sha256Hex(otherKey)) }.toString(),
            document().apply { getAsJsonObject("owner_status_hub").addProperty("extra", "ignored") }.toString(),
            document().apply { getAsJsonObject("owner_status_hub").remove("onion") }.toString(),
        )) {
            assertTrue(runCatching { review(invalid) }.isFailure)
        }
        assertTrue(runCatching { StatusHubLink.review(source, 5L, text) { owner } }.isFailure)
    }

    @Test
    fun fileReturnAfterUnlockRequiresTheOriginalVisitAndANewConfirmation() {
        val window = StatusHubFilePick<String>()
        assertTrue(window.begin(source))
        assertFalse(window.begin(source))
        window.finish(source.copy(), "stale")
        assertNull(window.item)
        assertTrue(window.begin(source))
        window.finish(source, "chosen")
        window.finish(source, "duplicate")
        assertEquals("chosen", window.item)
        window.clear()
        window.finish(source, "late")
        assertNull(window.item)
        assertFalse(window.begin(source.copy(generation = 1L)))
    }

    @Test
    fun aReviewDoesNotSurviveAReconnectResetOrNewReceipt() {
        val link = review()
        assertTrue(link.current(source, 5L, false))
        assertFalse(link.current(source.copy(), 5L, false))
        assertFalse(link.current(source, 6L, false))
        assertFalse(link.current(source, 5L, true))
        for (changed in listOf(
            source.copy(phase = ConnectionPhase.CONNECTED),
            source.copy(phase = ConnectionPhase.CONNECTING),
            source.copy(phase = ConnectionPhase.RECONNECTING),
            source.copy(phase = ConnectionPhase.REVOKED),
            source.copy(generation = 1L), source.copy(stopping = true),
            source.copy(routePreference = RoutePreference.AUTO), source.copy(routePreference = RoutePreference.DIRECT),
            source.copy(setupPending = true), source.copy(local = true), source.copy(profile = owner.copy(onion = null)),
        )) assertFalse(changed.canLinkStatusHub())
    }
}
