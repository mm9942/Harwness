package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileListFailure

class OnionListNoticeTest {
    private val transport = MobileException.Transport("detail")

    private fun notice(failure: MobileListFailure): Int? =
        onionListNotice(ConnectionRoute.ONION, transport) { detail ->
            assertEquals("detail", detail)
            failure
        }

    @Test
    fun eachKnownReasonHasItsOwnText() {
        assertEquals(R.string.session_query_server_older, notice(MobileListFailure.SERVER_OLDER))
        assertEquals(R.string.session_query_unreachable, notice(MobileListFailure.UNREACHABLE))
        assertEquals(R.string.session_query_unclear, notice(MobileListFailure.UNKNOWN))
    }

    @Test
    fun aLostConnectionIsNeverCalledAnOldServer() {
        assertEquals(
            R.string.session_query_unreachable,
            onionListNotice(ConnectionRoute.ONION, MobileException.Disconnected()) { MobileListFailure.SERVER_OLDER },
        )
    }

    @Test
    fun otherFailuresAndRoutesSayNothingAboutTheServer() {
        val older: (String) -> MobileListFailure = { MobileListFailure.SERVER_OLDER }
        for (error in listOf(
            MobileException.Revoked(),
            MobileException.Denied("x"),
            MobileException.Busy("x"),
            IllegalStateException("x"),
        )) {
            assertNull(onionListNotice(ConnectionRoute.ONION, error, older))
        }
        assertNull(onionListNotice(ConnectionRoute.DIRECT, transport, older))
        assertNull(onionListNotice(null, transport, older))
    }
}
