package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.assertFalse
import uniffi.harw_mobile_ffi.Domain
import uniffi.harw_mobile_ffi.MobileEndpoint
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileEndpointEvent
import uniffi.harw_mobile_ffi.MobileEndpointReply
import uniffi.harw_mobile_ffi.MobileEndpointStage
import uniffi.harw_mobile_ffi.MobileEndpointStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaCapability
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Settings

class EndpointAccessTest {
    @Test
    fun lostReceiptOnlyFollowsTheSameViewerRuntimeAndRoute() {
        val receipts = EndpointCaptureReceipts()
        val endpoint = MobileEndpoint("phone", 1uL, 2uL, 3uL, true, Domain.CHAT, true, 600u, "tenant", 4uL)
        assertTrue(receipts.reserve(endpoint, 5uL, 100L))
        assertEquals(5uL, receipts.id(endpoint.copy(remainingSecs = 550u), 5_000L))
        assertFalse(receipts.reserve(endpoint, 6uL, 5_000L))
        for (different in listOf(
            endpoint.copy(runtimeEpoch = 0uL), endpoint.copy(tenant = "other"),
            endpoint.copy(grantRevision = 0uL), endpoint.copy(routeEpoch = 4uL),
            endpoint.copy(viewerRevision = 3uL), endpoint.copy(domain = Domain.ONION),
        )) assertNull(receipts.id(different, 5_000L))
        receipts.resolved(endpoint, 6uL)
        assertEquals(5uL, receipts.id(endpoint, 8_000L))
        receipts.resolved(endpoint, 5uL)
        assertNull(receipts.id(endpoint, 8_000L))
        assertTrue(receipts.reserve(endpoint, 7uL, 10_000L))
        assertNull(receipts.id(endpoint, 610_001L))
    }

    @Test
    fun remainingCaptureTimeIncludesTransitAndReviewTime() {
        assertEquals(300u.toUShort(), endpointDuration(600u, 50L, 5_000L))
        assertEquals(30u.toUShort(), endpointDuration(60u, 50L, 27_050L))
        assertEquals(0u.toUShort(), endpointDuration(60u, 50L, 57_050L))
        assertEquals(0u.toUShort(), endpointDuration(600u, 50L, 25L))
    }

    @Test
    fun onlyACompleteDecimalInvitationIsAccepted() {
        for (invalid in listOf(
            "", "123", "0000000000000000", "0123456789012345", "10000000000000000",
            "100000000000000\u200F", "100000000000000\n", "100000000000000١", "-100000000000000",
        )) assertNull(endpointInvitation(invalid))
        assertEquals(1_000_000_000_000_000uL, endpointInvitation("1000000000000000"))
        assertEquals(9_999_999_999_999_999uL, endpointInvitation("9999999999999999"))
    }

    @Test
    fun resettingAStreamDiscardsTheOldDisplayAndLiveUpdatesStayBounded() {
        fun events(start: Int) = List(24) {
            MobileEndpointEvent((start + it).toULong(), it.toULong(), MobileEndpointStage.ATTACHED)
        }
        fun page(start: Int, gap: Boolean) = MobileEndpointReply(
            MobileEndpointStatus.READY, null, null, null, (start + 23).toULong(), 0uL,
            gap, null, events(start), null,
        )
        val both = endpointPage(events(1), page(25, false))
        assertEquals(48, both.size)
        val capped = endpointPage(both, page(49, false))
        assertEquals(25uL, capped.first().sequence)
        assertEquals(72uL, capped.last().sequence)
        assertEquals(events(98), endpointPage(capped, page(98, true)))
        assertTrue(endpointPage(capped, page(98, true).copy(events = emptyList())).isEmpty())
    }

    @Test
    fun lifecycleResultsAndCapabilityLabelsCannotSuggestAQueuedAction() {
        assertEquals(R.string.uia_paused_confirmed, managementNotice(Settings.APPLIED, true))
        assertEquals(R.string.uia_resumed_confirmed, managementNotice(Settings.APPLIED, false))
        assertEquals(R.string.uia_management_unconfirmed, managementNotice(Settings.APPLIED, null))
        assertEquals(R.string.uia_management_unconfirmed, managementNotice(Settings.UNCONFIRMED, true))
        assertEquals(R.string.uia_management_denied, managementNotice(Settings.DENIED, false))
        assertEquals(R.string.uia_work_paused_confirmed, managementNotice(Settings.APPLIED, true, work = true))
        assertEquals(R.string.uia_work_resumed_confirmed, managementNotice(Settings.APPLIED, false, work = true))
        assertEquals(R.string.uia_management_unconfirmed, managementNotice(Settings.APPLIED, null, work = true))
        assertEquals(R.string.uia_management_unconfirmed, managementNotice(Settings.UNCONFIRMED, true, work = true))
        assertEquals(R.string.uia_management_denied, managementNotice(Settings.DENIED, false, work = true))
        val capabilities = MobilePersonalUiaCapability.entries
        assertEquals(capabilities.size, capabilities.map(::permissionLabel).toSet().size)
    }
}
