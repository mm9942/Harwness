package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodNotificationsTest {
    private val ticket = MobileDodTicket("epoch", "finding", "digest", 2uL)
    private val page = DodQuestionFrame("epoch", true, 2u, setOf(1uL, 2uL))

    @Test
    fun openingBeyondTheVisiblePageCannotSelectAnOlderQuestion() {
        val partial = page.copy(pending = 3u)
        assertEquals(DodPendingPage(partial), dodQuestionDestination(partial, ticket, true, true))
        assertEquals(DodPendingPage(partial), dodQuestionDestination(partial, ticket, false, true))
        assertNull(dodQuestionDestination(partial, ticket, false, false))
    }

    @Test
    fun completePageLinksOnlyCurrentTicketsAndIgnoresDelayedJournalRows() {
        assertEquals(DodAlertDestination.Question(ticket), dodQuestionDestination(page, ticket, true, false))
        assertNull(dodQuestionDestination(page, ticket, false, true))
        assertNull(dodQuestionDestination(page.copy(current = false), ticket, true, true))
        assertNull(dodQuestionDestination(page, ticket.copy(ownerEpoch = "old"), true, true))
        assertNull(dodQuestionDestination(page, ticket.copy(revision = 3uL), true, true))
    }

    private val now = 100_000L
    private val stopped = DodSourceState(DodSourceKind.Stopped, "run_unsettled", now - 50L, DodRankAction)
    private val stale = DodSourceState(DodSourceKind.HealthStale, null, now - 4_000L, DodRankAction)
    private val delayed = DodSourceState(DodSourceKind.Waiting, null, now - 400L, DodRankAttention)

    @Test
    fun aRedSourceStateAlertsOnceAlsoAfterARestart() {
        val scope = DodCheckpointScope("profile", DodSourceScope("pinned", "phone"))
        val states = listOf(stopped, stale)
        assertEquals(states, DodDismissals().unannounced(states, now))
        assertEquals(2, states.map { it.key }.toSet().size)
        assertEquals(2, states.map { it.notification }.toSet().size)
        val told = DodDismissals().announce(states, now).prune(states, now)
        val restored = DodDismissalStore.decode(DodDismissalStore().replace(scope, told).encode()).get(scope)
        for (seen in listOf(told, restored)) {
            assertTrue(seen.unannounced(states, now + 86_400L).isEmpty())
            // Being told is not the same as dismissing.
            assertTrue(!seen.hidesAll(states, now))
            assertEquals(listOf(stopped.copy(reason = "source_refused")),
                seen.unannounced(listOf(stopped.copy(reason = "source_refused"), stale), now))
        }
        // One accepted alert never marks the refused one as told.
        assertEquals(listOf(stale), DodDismissals().announce(listOf(stopped), now).unannounced(states, now))
    }

    @Test
    fun onlyAnUndismissedRedStateAlerts() {
        assertTrue(DodDismissals().unannounced(listOf(delayed), now).isEmpty())
        val seen = DodDismissals().dismiss(listOf(stopped, delayed), now)
        assertTrue(seen.unannounced(listOf(stopped, delayed), now).isEmpty())
        val worse = delayed.copy(rank = DodRankAction)
        assertEquals(listOf(worse), seen.unannounced(listOf(stopped, worse), now + 3_300L))
    }

    @Test
    fun theSourceAlertOpensTheOverviewWhateverTheSourceSays() {
        val audit = DodDefenseAuditView(MobileDodDefenseAuditState.MISSING)
        val snapshot = MobileDodSnapshot(
            12L, "unverified", true, "unknown", "missing", null, null, null,
            emptyList(), false, null, null, "missing", false, emptyList(), null,
            MobileDodDefenseAuditState.MISSING, null, null, null, null, false, null,
        )
        assertEquals(DodSection.Overview, DodSourceAlert.section)
        assertTrue(DodSourceAlert.availableAt(snapshot, audit, 0L))
        assertTrue(DodSourceAlert.availableAt(snapshot.copy(source = "system"), audit, 30_000L))
        // Still only on the answer to its own visit.
        assertTrue(!DodSourceAlert.availableAt(snapshot, audit, 30_001L))
    }
}
