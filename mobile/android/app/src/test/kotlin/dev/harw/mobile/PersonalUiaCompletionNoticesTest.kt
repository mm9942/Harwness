package dev.harw.mobile

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class PersonalUiaCompletionNoticesTest {
    private val first = SavedSessionProfile("first-profile", "{}")
    private val other = SavedSessionProfile("other-profile", "{}")
    private val event = "ab".repeat(32)

    @Test
    fun explicitReadSurvivesRestartButNotForgettingTheProfile() {
        val empty = PersonalUiaCompletionNotices.decode(null)
        assertFalse(empty.contains(first.id, event))
        val seen = empty.acknowledge(first.id, event)
        val bytes = requireNotNull(seen.encode())
        assertFalse(bytes.decodeToString().contains(first.id))
        val restored = PersonalUiaCompletionNotices.decode(bytes)
        assertTrue(restored.contains(first.id, event))
        assertFalse(restored.contains(other.id, event))
        assertArrayEquals(bytes, restored.acknowledge(first.id, event).encode())
        val both = restored.acknowledge(other.id, event)
        val catalog = SessionProfileCatalog(listOf(first, other), first.id)
        val afterRemoval = both.retaining(catalog.forget(first.id, first))
        assertFalse(afterRemoval.contains(first.id, event))
        assertTrue(afterRemoval.contains(other.id, event))
        assertNull(afterRemoval.retaining(SessionProfileCatalog()).encode())
    }

    @Test
    fun noticeHistoryIsBoundedAndDamagedRecordsCannotSuppressNewNotices() {
        fun id(index: Int) = index.toString(16).padStart(64, '0')
        var seen = PersonalUiaCompletionNotices.decode(null)
        for (index in 1..65) seen = seen.acknowledge(first.id, id(index))
        val bytes = requireNotNull(seen.encode())
        assertEquals(MaxPersonalUiaNoticeBytes, bytes.size)
        val restored = PersonalUiaCompletionNotices.decode(bytes)
        assertFalse(restored.contains(first.id, id(1)))
        assertTrue(restored.contains(first.id, id(2)))
        assertTrue(restored.contains(first.id, id(65)))
        val duplicate = bytes.copyOf(128) + bytes.copyOf(128)
        for (invalid in listOf(bytes + 0.toByte(), bytes.copyOf(127), ByteArray(128), duplicate)) {
            assertThrows(IllegalArgumentException::class.java) { PersonalUiaCompletionNotices.decode(invalid) }
        }
    }
}
