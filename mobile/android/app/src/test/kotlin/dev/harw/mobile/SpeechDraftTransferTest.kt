package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class SpeechDraftTransferTest {
    private val permit = PersonalUiaComposerPermit()
    private val visit = Any()
    private val capture = Any()
    private fun pin(rev: Long = 1, target: Any = visit, tap: Any = capture,
                    direct: Boolean = true, at: Int = 0) =
        SpeechDraftPin(permit, target, tap, rev, at, at, direct)

    @Test fun sendsAtMostOnceThroughOwner() {
        val x = SpeechDraftTransfer(pin(), true)
        var calls = 0
        fun deliver() = x.finish("Hallo", { pin() }) { p, text ->
            assertEquals(text, p.permit.draft)
            assertTrue(p.permit.consume())
            calls++
        }
        assertEquals(SpeechDelivery.DISPATCHED, deliver())
        assertEquals(SpeechDelivery.DROPPED, deliver())
        assertEquals(1, calls)
    }

    @Test fun uncertainHandoffCannotRunAgain() {
        val x = SpeechDraftTransfer(pin(), true)
        assertEquals(SpeechDelivery.UNKNOWN, x.finish("Text", { pin() }) { _, _ ->
            error("interrupted handoff")
        })
        assertEquals(SpeechDelivery.DROPPED, x.finish("Text", { pin() }) { _, _ -> fail() })
    }

    @Test fun cancelledOrStaleCannotReplaceDraft() {
        for (now in listOf(null, pin(3), pin(target = Any()), pin(tap = Any()))) {
            val x = SpeechDraftTransfer(pin(), true)
            assertEquals(SpeechDelivery.DROPPED,
                x.finish("Hallo", { now }) { _, _ -> fail() })
        }
        val x = SpeechDraftTransfer(pin(), true)
        x.cancel()
        assertEquals(SpeechDelivery.DROPPED, x.finish("a", { pin() }) { _, _ -> fail() })
        assertEquals("", permit.draft)
    }

    @Test fun commandAndChangedSendRightsRequireReview() {
        val x = SpeechDraftTransfer(pin(), true)
        assertEquals(SpeechDelivery.DRAFT,
            x.finish(" /setup test", { pin() }) { _, _ -> fail() })
        assertEquals(" /setup test", permit.draft)
        permit.draft = ""
        assertEquals(SpeechDelivery.DRAFT, SpeechDraftTransfer(pin(3), true)
            .finish("Text", { pin(3, direct = false) }) { _, _ -> fail() })
        assertFalse(permit.used)
    }

    @Test fun editDoesNotSendOrBreakSurrogatePairs() {
        permit.draft = "🦁!"
        assertEquals(SpeechDelivery.DROPPED, SpeechDraftTransfer(pin(at = 1), false)
            .finish("X", { pin(at = 1) }) { _, _ -> fail() })
        assertEquals(SpeechDelivery.DRAFT, SpeechDraftTransfer(pin(at = 2), false)
            .finish("X", { pin(at = 2) }) { _, _ -> fail() })
        assertEquals("🦁X!", permit.draft)
    }

    @Test fun respectsComposerByteLimitAndInvalidation() {
        assertEquals(SpeechDelivery.DROPPED, SpeechDraftTransfer(pin(), true)
            .finish("ä".repeat(2049), { pin() }) { _, _ -> fail() })
        permit.invalidate()
        assertEquals(SpeechDelivery.DROPPED, SpeechDraftTransfer(pin(), true)
            .finish("Hi", { pin() }) { _, _ -> fail() })
    }

    @Test fun mapsUtf16ToOriginalBytesAndRejectsUnrelatedEdits() {
        val row = requireNotNull(confirmedSpeechEdit("🦁 Öla!", "🦁 Ola!", 3, 6))
        assertEquals(5, row.firstByte)
        assertEquals(9, row.endByte)
        assertEquals("Ola", row.replacement)
        assertNull(confirmedSpeechEdit("🦁 Öla!", "🦁 Ola?", 3, 6))
        assertNull(confirmedSpeechEdit("a\u0301b", "acb", 1, 2))
    }
}
