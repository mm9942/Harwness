package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test

class DodQuestionTrackerTest {
    private fun frame(vararg revisions: ULong, epoch: String = "one", current: Boolean = true) =
        DodQuestionFrame(epoch, current, revisions.size.toUInt(), revisions.toSet())

    @Test fun firstAttachAndDuplicate() {
        val t = DodQuestionTracker()
        assertEquals(DodQuestionUpdate(true, false), t.update(frame(1uL)))
        assertEquals(DodQuestionUpdate(false, false), t.update(frame(1uL)))
    }

    @Test fun replacementAtSameCountIsNewQuestion() {
        val t = DodQuestionTracker()
        t.update(frame(1uL))
        assertEquals(DodQuestionUpdate(true, false), t.update(frame(2uL)))
    }

    @Test fun resolvedOrExpiredCancels() {
        val t = DodQuestionTracker()
        t.update(frame(1uL))
        assertEquals(DodQuestionUpdate(false, true), t.update(frame()))
        assertEquals(DodQuestionUpdate(false, false), t.update(frame()))
    }

    @Test fun staleSourceCancelsAndRecoveryCanNotify() {
        val t = DodQuestionTracker()
        t.update(frame(1uL))
        assertEquals(DodQuestionUpdate(false, true), t.update(frame(1uL, current = false)))
        assertEquals(DodQuestionUpdate(true, false), t.update(frame(1uL)))
    }

    @Test fun epochReplacementAndDeliveryFailure() {
        val t = DodQuestionTracker()
        t.update(frame(1uL))
        assertEquals(DodQuestionUpdate(true, false), t.update(frame(1uL, epoch = "two")))
        t.invalidateDelivery()
        assertEquals(DodQuestionUpdate(true, false), t.update(frame(1uL, epoch = "two")))
    }
}
