package dev.harw.mobile

import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.IOException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class DodDismissalsTest {
    private val now = 100_000L
    private val stopped = DodSourceState(DodSourceKind.Stopped, "run_unsettled", now - 50L, DodRankAction)
    private val stale = DodSourceState(DodSourceKind.HealthStale, null, now - 400L, DodRankAttention)
    private val working = DodSourceState(DodSourceKind.Working, null, null, DodRankNeutral)
    private val scope = DodCheckpointScope("profile", DodSourceScope("pinned", "phone"))

    @Test
    fun dismissingHidesEveryCurrentProblem() {
        val states = listOf(stopped, stale)
        val seen = DodDismissals().dismiss(states + working, now)
        assertTrue(seen.hidesAll(states, now))
        assertEquals(2, seen.dismissed.size)
        assertFalse(DodDismissals().hidesAll(states, now))
        // Without a problem there is nothing to hide.
        assertFalse(seen.hidesAll(listOf(working), now))
        assertFalse(seen.hidesAll(emptyList(), now))
    }

    @Test
    fun anotherCauseOrAWorseStateComesBack() {
        val seen = DodDismissals().dismiss(listOf(stopped, stale), now)
        assertFalse(seen.hides(stopped.copy(kind = DodSourceKind.Waiting), now))
        assertFalse(seen.hides(stopped.copy(reason = "source_refused"), now))
        assertFalse(seen.hides(stopped.copy(reason = null), now))
        assertFalse(seen.hides(stale.copy(rank = DodRankAction), now))
        assertTrue(seen.hides(stopped.copy(rank = DodRankAttention), now))
        assertFalse(seen.hidesAll(listOf(stopped, stale.copy(rank = DodRankAction)), now))
    }

    @Test
    fun aNewStartCountsAsARepetitionForOneHour() {
        val seen = DodDismissals().dismiss(listOf(stopped), now)
        val again = stopped.copy(sinceUnix = now + 20L)
        assertTrue(seen.hides(again, now + 3599L))
        assertFalse(seen.hides(again, now + 3600L))
        // A host clock that was set back hides nothing new.
        assertFalse(seen.hides(again, now - 1L))
        assertTrue(seen.hides(stopped, now + 5L * 86_400L))
    }

    @Test
    fun aNewFailureAfterARecoveryIsVisibleAgain() {
        val unknownStart = stopped.copy(sinceUnix = null)
        val seen = DodDismissals().dismiss(listOf(unknownStart), now)
        // Within the hour the entry stays, otherwise a restart loop would warn every time.
        assertEquals(seen, seen.prune(listOf(working), now + 3599L))
        assertTrue(seen.prune(listOf(working), now + 3599L).hides(unknownStart, now + 3599L))
        assertEquals(DodDismissals(), seen.prune(listOf(working), now + 3600L))
        assertEquals(DodDismissals(), seen.prune(emptyList(), now - 1L))
        assertEquals(seen, seen.prune(listOf(unknownStart), now + 86_400L))
    }

    @Test
    fun aRestartLoopStaysQuietForAnHour() {
        var seen = DodDismissals().dismiss(listOf(stopped), now)
        for (round in 1L..11L) {
            val time = now + round * 300L
            seen = seen.prune(listOf(working), time - 100L).prune(listOf(stopped.copy(sinceUnix = time)), time)
            assertTrue("$round", seen.hides(stopped.copy(sinceUnix = time), time))
        }
        assertFalse(seen.hides(stopped.copy(sinceUnix = now + 3600L), now + 3600L))
    }

    @Test
    fun dismissingAgainReplacesTheEntry() {
        val first = DodDismissals().dismiss(listOf(stale), now)
        val second = first.dismiss(listOf(stale.copy(rank = DodRankAction)), now + 10L)
        assertEquals(DodRankAction, second.dismissed.single().rank)
        assertEquals(now + 10L, second.dismissed.single().atUnix)
        assertEquals(0L, DodDismissals().dismiss(listOf(stale), -5L).dismissed.single().atUnix)
        val many = DodDismissals().dismiss((1..20).map { stopped.copy(reason = "reason-$it") }, now)
        assertEquals((5..20).map { "reason-$it" }, many.dismissed.map { it.reason })
    }

    @Test
    fun serversAndProfilesStaySeparate() {
        val seen = DodDismissals().dismiss(listOf(stopped), now)
        val server = scope.copy(source = scope.source.copy(profile = "second-server"))
        val other = scope.copy(profileId = "other")
        val store = DodDismissalStore().replace(scope, seen)
        assertEquals(seen, store.get(scope))
        for (foreign in listOf(server, other)) assertEquals(DodDismissals(), store.get(foreign))

        val all = store.replace(server, seen).replace(other, seen)
        val kept = all.retaining(setOf("profile"))
        assertEquals(seen, kept.get(scope))
        assertEquals(seen, kept.get(server))
        assertEquals(DodDismissals(), kept.get(other))
        assertEquals(all, all.retaining(setOf("profile", "other")))
        assertEquals(DodDismissalStore(), store.replace(scope, DodDismissals()))
    }

    @Test
    fun theStoreSurvivesARoundTrip() {
        val value = DodDismissals().dismiss(listOf(stopped, stale), now).announce(listOf(stopped.copy(sinceUnix = null)), now)
        val store = DodDismissalStore().replace(scope, value).replace(scope.copy(profileId = "other"), value)
        val restored = DodDismissalStore.decode(store.encode())
        assertEquals(store, restored)
        assertEquals(value, restored.get(scope))
        assertEquals(DodDismissalStore(), DodDismissalStore.decode(DodDismissalStore().encode()))
    }

    @Test
    fun onlyTheNewestSixteenScopesAreKept() {
        val seen = DodDismissals().dismiss(listOf(stopped), now)
        val scopes = (0..16).map { scope.copy(profileId = "profile-$it") }
        val store = scopes.fold(DodDismissalStore()) { rows, next -> rows.replace(next, seen) }
        assertEquals(DodDismissals(), store.get(scopes.first()))
        for (next in scopes.drop(1)) assertEquals(seen, store.get(next))
        assertEquals(store, DodDismissalStore.decode(store.encode()))
    }

    @Test
    fun aFullStoreFitsTheFile() {
        val reasons = (10..25).map { stopped.copy(reason = "r".repeat(62) + it) }
        val full = DodDismissals().dismiss(reasons, now).announce(reasons, now)
        val store = (10..25).fold(DodDismissalStore()) { rows, next ->
            rows.replace(scope.copy(profileId = "p".repeat(62) + next), full)
        }
        assertTrue(store.encode().size <= MaxDodDismissalBytes)
        assertEquals(store, DodDismissalStore.decode(store.encode()))
    }

    private fun refused(bytes: ByteArray) {
        val failure = runCatching { DodDismissalStore.decode(bytes) }.exceptionOrNull()
        assertTrue("$failure", failure is IllegalArgumentException || failure is IOException)
    }

    /** One row with one dismissed entry; each argument can be damaged on its own. */
    private fun raw(
        version: Int = 1, key: String = scope.key(), profile: String = "profile", kind: Int = 1,
        reason: String = "run_unsettled", rank: Int = 2, at: Long = now, copies: Int = 1, rows: Int = 1,
    ): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(version)
            output.writeInt(rows)
            repeat(rows) {
                output.writeUTF(key)
                output.writeUTF(profile)
                output.writeInt(copies)
                repeat(copies) {
                    output.writeInt(kind)
                    output.writeBoolean(true)
                    output.writeUTF(reason)
                    output.writeBoolean(false)
                    output.writeInt(rank)
                    output.writeLong(at)
                }
                output.writeInt(0)
            }
        }
        return bytes.toByteArray()
    }

    @Test
    fun damagedDataIsRefused() {
        val good = raw()
        assertEquals("run_unsettled", DodDismissalStore.decode(good).get(scope).dismissed.single().reason)
        for (size in good.indices) refused(good.copyOf(size))
        refused(good + 0.toByte())
        refused(ByteArray(MaxDodDismissalBytes + 1))
        for (bad in listOf(
            raw(version = 0), raw(version = 2), raw(key = "short"), raw(profile = ""), raw(profile = "a b"),
            raw(profile = "p".repeat(65)), raw(kind = 0), raw(kind = 11), raw(reason = ""), raw(reason = "Reason text"),
            raw(reason = "r".repeat(65)), raw(rank = 0), raw(rank = 3), raw(at = -1L), raw(copies = 0),
            raw(copies = 2), raw(copies = 17), raw(rows = 2), raw(rows = 17), raw(rows = -1),
        )) refused(bad)
    }

    @Test
    fun whatCannotBeReadBackIsNotWritten() {
        val bad = DodDismissals().dismiss(listOf(stopped.copy(reason = "Not a code")), now)
        assertThrows(IllegalArgumentException::class.java) { DodDismissalStore().replace(scope, bad).encode() }
    }
}
