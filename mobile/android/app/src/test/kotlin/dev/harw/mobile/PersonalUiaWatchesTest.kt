package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileWatchSource as WatchSource

class PersonalUiaWatchesTest {
    @Test
    fun aNamedServerNeedsNoList() {
        assertEquals(
            WatchSource.Session("laptop", "chat"),
            watchSource(WatchKind.SESSION, "chat", "laptop", WatchListing.Loading),
        )
        assertEquals(
            WatchSource.Job("laptop", "job"),
            watchSource(WatchKind.JOB, "job", "laptop", WatchListing.Failed),
        )
    }

    @Test
    fun projectAndGoalAreNotOfferedElsewhere() {
        assertFalse(WatchKind.PROJECT.elsewhere)
        assertFalse(WatchKind.GOAL.elsewhere)
        assertNull(watchSource(WatchKind.PROJECT, "project", "laptop", WatchListing.Loading))
        assertEquals(
            WatchSource.Project(null, "project"),
            watchSource(WatchKind.PROJECT, "project", "laptop", WatchListing.NoList),
        )
    }
}
