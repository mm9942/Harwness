package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileException

class PersonalUiaPersonaTest {
    @Test
    fun onlyAConfirmedZeroMeansTheInstalledOriginal() = runBlocking {
        val check = PersonalUiaPersonaCheck()
        assertNull(check.revision)
        assertNull(check.failure)
        check.read({ true }) { 0uL }
        assertEquals(0uL, check.revision)
        check.read({ true }) { ULong.MAX_VALUE }
        assertEquals(ULong.MAX_VALUE, check.revision)
        check.read({ true }) { throw MobileException.Denied("Internal reason") }
        assertNull(check.revision)
        assertEquals(R.string.personal_uia_persona_denied, check.failure)
        check.read({ true }) { error("Disconnected") }
        assertNull(check.revision)
        assertEquals(R.string.personal_uia_persona_unavailable, check.failure)
        check.clear()
        assertNull(check.failure)
        assertNull(check.revision)
    }

    @Test
    fun replacingOnlyReceiptOrJobStateKeepsTheReadOnTheExactSelection() = runBlocking {
        data class Reference(val name: String)
        val slot = Any()
        val reference = Reference("Assistant")
        val initial = PersonalUiaPersonaSelection(slot, reference)
        var active = initial
        val check = PersonalUiaPersonaCheck()
        check.read({ active == initial }) {
            active = PersonalUiaPersonaSelection(slot, reference)
            7uL
        }
        assertEquals(7uL, check.revision)
        assertEquals(initial, active)
        check.read({ active == initial }) {
            active = PersonalUiaPersonaSelection(slot, reference.copy())
            8uL
        }
        assertNull(check.revision)
        assertFalse(initial == PersonalUiaPersonaSelection(Any(), reference))
    }

    @Test
    fun changedChoiceOrLockRejectsBothTheRequestAndLateReplies() = runBlocking {
        val check = PersonalUiaPersonaCheck()
        var live = false
        check.read({ live }) { throw AssertionError("Locked") }
        live = true
        check.read({ live }) {
            live = false
            12uL
        }
        assertNull(check.revision)
        assertNull(check.failure)
        live = true
        check.read({ live }) {
            live = false
            error("Old visit")
        }
        assertNull(check.failure)
        check.read({ true }) { null }
        assertEquals(R.string.personal_uia_persona_unavailable, check.failure)
        assertNull(check.revision)
    }

    @Test
    fun pauseCancelsOneExplicitReadAndNeverRestoresAnEarlierResult() = runBlocking {
        val check = PersonalUiaPersonaCheck()
        check.read({ true }) { 5uL }
        val response = CompletableDeferred<ULong>()
        val pending = launch(start = CoroutineStart.UNDISPATCHED) {
            check.read({ true }) { response.await() }
        }
        assertTrue(check.busy)
        assertNull(check.revision)
        check.read({ true }) { throw AssertionError("Duplicate read") }
        check.clear()
        response.complete(8uL)
        pending.join()
        assertTrue(pending.isCancelled)
        assertFalse(check.busy)
        assertNull(check.failure)
        assertNull(check.revision)
        check.read({ true }) { 9uL }
        assertEquals(9uL, check.revision)
        check.clear()
        assertNull(check.revision)
    }
}
