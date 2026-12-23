package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PersonalUiaDirectoryTest {
    @Test
    fun fullServerRosterKeepsTheLastSameNamedRowSelectableAndReleasesEveryHandle() = runBlocking {
        val choices = List(64) { LocalPersonalUiaChoice("agent-" + it.toString().padStart(2, '0'), "Alex") }
        val rows = PersonalUiaDirectoryRows<LocalPersonalUiaChoice>()
        val released = mutableListOf<LocalPersonalUiaChoice>()
        val picker = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ choices }) { released += it }
        }
        assertTrue(MaxPersonalUiaSelections >= choices.size)
        assertTrue(rows.contains(choices.last()))
        assertFalse(rows.contains(choices.last().copy()))
        assertEquals(64, personalUiaNameOrdinals(choices.map { it.name }, choices.map { it.id }).last())
        picker.cancelAndJoin()
        assertEquals(choices, released)
    }

    @Test
    fun onlyNamesRepeatedWithinOneSourceReceiveNumbers() {
        assertEquals(
            listOf(1, null, 2, 1, 2),
            personalUiaNameOrdinals(
                listOf("Ari", "Zoe", "Ari", "Unnamed", "Unnamed"),
                listOf("a", "b", "c", "d", "e"),
            ),
        )
        assertEquals(listOf<Int?>(null), personalUiaNameOrdinals(listOf("Ari"), listOf("c")))
    }

    @Test
    fun duplicateNumbersFollowTheSameOptionsAcrossReorderingAndUnicodeSpellings() {
        val names = listOf("Éva", "E\u0301va", " Éva ", "Éva 2")
        val ids = listOf("third", "first", "second", "other")
        val ordinals = personalUiaNameOrdinals(names, ids)
        assertEquals(listOf(3, 1, 2, null), ordinals)
        assertEquals(ordinals.reversed(), personalUiaNameOrdinals(names.reversed(), ids.reversed()))
    }

    @Test
    fun slowServerDoesNotBlockLocalChoicesOrShowRowsAfterLeaving() = runBlocking {
        val delayed = CompletableDeferred<List<LocalPersonalUiaChoice>>()
        val remote = PersonalUiaDirectoryRows<LocalPersonalUiaChoice>()
        val phone = PersonalUiaDirectoryRows<LocalPersonalUiaChoice>()
        val chosen = LocalPersonalUiaChoice("one", "Ari")
        val released = mutableListOf<LocalPersonalUiaChoice>()
        val serverVisit = launch(start = CoroutineStart.UNDISPATCHED) {
            remote.show({ delayed.await() }) { released += it }
        }
        val phoneVisit = launch(start = CoroutineStart.UNDISPATCHED) {
            phone.show({ listOf(chosen) }) { released += it }
        }
        assertTrue(remote.loading)
        assertFalse(phone.loading)
        assertTrue(phone.contains(chosen))
        assertFalse(phone.contains(chosen.copy()))
        phoneVisit.cancelAndJoin()
        serverVisit.cancelAndJoin()
        delayed.complete(listOf(chosen.copy()))
        assertEquals(listOf(chosen), released)
        assertNull(remote.entries)
        assertNull(phone.entries)
        assertFalse(phone.contains(chosen))
    }

    @Test
    fun aSavedSwitchDefersDiscoveryAndAFailedOpenRestoresThePickerImmediately() = runBlocking {
        val rows = PersonalUiaDirectoryRows<Any>()
        assertFalse(rows.shouldShow(opening = true))
        assertTrue(rows.shouldShow(opening = false))

        val choice = Any()
        val released = mutableListOf<Any>()
        val picker = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ listOf(choice) }) { released += it }
        }
        // Opening a discovered row still needs its exact native handle after the await.
        assertTrue(rows.shouldShow(opening = true))
        assertTrue(rows.contains(choice))
        assertTrue(released.isEmpty())
        picker.cancelAndJoin()
        assertEquals(listOf(choice), released)
    }

    @Test
    fun cancelledDiscoveryCannotClearANewerPickerAfterAFailedSwitch() = runBlocking {
        val rows = PersonalUiaDirectoryRows<Any>()
        val delayed = CompletableDeferred<List<Any>>()
        val released = mutableListOf<Any>()
        val first = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ withContext(NonCancellable) { delayed.await() } }) { released += it }
        }
        first.cancel()
        val current = Any()
        val next = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ listOf(current) }) { released += it }
        }
        val stale = Any()
        delayed.complete(listOf(stale))
        first.join()
        assertEquals(listOf(stale), released)
        assertTrue(rows.contains(current))
        next.cancelAndJoin()
        assertEquals(listOf(stale, current), released)
    }

    @Test
    fun emptyAndUnavailableAreDistinctAndRetriedChoicesExpire() = runBlocking {
        val rows = PersonalUiaDirectoryRows<LocalPersonalUiaChoice>()
        val released = mutableListOf<LocalPersonalUiaChoice>()
        val denied = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ emptyList() }) { released += it }
        }
        assertFalse(rows.loading)
        assertTrue(rows.entries!!.isEmpty())
        denied.cancelAndJoin()
        val failed = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ error("unsupported") }) { released += it }
        }
        assertFalse(rows.loading)
        assertNull(rows.entries)
        assertTrue(rows.shouldShow(opening = true))
        failed.cancelAndJoin()
        val first = LocalPersonalUiaChoice("one", "Ari")
        val second = LocalPersonalUiaChoice("two", "Ari")
        val next = launch(start = CoroutineStart.UNDISPATCHED) {
            rows.show({ listOf(first, second) }) { released += it }
        }
        assertTrue(rows.contains(first))
        assertTrue(rows.contains(second))
        next.cancelAndJoin()
        assertFalse(rows.contains(second))
        assertEquals(listOf(first, second), released)
    }
}
