package dev.harw.mobile

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PersonalUiaNoticeCheckTest {
    private val scope = "1".repeat(64)
    private val otherScope = "2".repeat(64)
    private val first = "3".repeat(64)
    private val second = "4".repeat(64)

    @Test
    fun onlyAMessageAfterTheFirstCheckIsNew() {
        assertFalse(PersonalUiaAlertProgress().newChat(scope, first))
        val read = PersonalUiaAlertProgress(chatScope = scope)
        assertTrue(read.newChat(scope, first))
        assertFalse(read.newChat(scope, null))
        val unread = read.copy(chatEvent = first)
        assertFalse(unread.newChat(scope, first))
        assertTrue(unread.newChat(scope, second))
    }

    @Test
    fun anotherScopeDoesNotRepeatAnUnreadMessage() {
        // The same message has another digest after a restart of the gateway.
        assertFalse(PersonalUiaAlertProgress(scope, first).newChat(otherScope, second))
        assertTrue(PersonalUiaAlertProgress(scope).newChat(otherScope, second))
    }

    @Test
    fun onlyALaterNoticeIsNewAndNeverObservedIsNotNone() {
        assertFalse(PersonalUiaAlertProgress().newNotice(5L))
        val none = PersonalUiaAlertProgress(noticeMillis = 0L)
        assertTrue(none.newNotice(5L))
        assertFalse(none.newNotice(null))
        val seen = none.copy(noticeMillis = 5L)
        assertFalse(seen.newNotice(4L))
        assertFalse(seen.newNotice(5L))
        assertTrue(seen.newNotice(6L))
    }

    @Test
    fun theSavedProgressIsReadBackExactly() {
        for (progress in listOf(
            PersonalUiaAlertProgress(),
            PersonalUiaAlertProgress(noticeMillis = 0L),
            PersonalUiaAlertProgress(scope),
            PersonalUiaAlertProgress(scope, first, 5L, PersonalUiaAlertLink + "chat", PersonalUiaAlertLink + "notice"),
        )) {
            assertEquals(progress, decodePersonalUiaAlertProgress(encodePersonalUiaAlertProgress(progress)))
        }
    }

    @Test
    fun aDamagedProgressIsNotUsed() {
        fun saved(
            format: String = "1", chatScope: String = scope, event: String = first, millis: String = "5",
            chat: String = "-", notice: String = "-",
        ) = listOf(format, chatScope, event, millis, chat, notice).joinToString("\n")
        assertEquals(PersonalUiaAlertProgress(scope, first, 5L), decodePersonalUiaAlertProgress(saved()))
        for (damaged in listOf(
            "", saved(format = "2"), saved() + "\n-",
            saved(chatScope = "A".repeat(64)), saved(chatScope = scope.dropLast(1)), saved(event = "soon"),
            // An event without its scope.
            saved(chatScope = "-"),
            saved(millis = "-1"), saved(millis = "05"), saved(millis = "soon"),
            saved(chat = "https://example.invalid/"), saved(notice = PersonalUiaAlertLink + "a".repeat(128)),
        )) {
            assertNull(damaged, decodePersonalUiaAlertProgress(damaged))
        }
    }

    /** The references read and the assistants ended. [answers] are given in this order. */
    private fun round(
        vararg answers: AlertRead, ids: List<String> = listOf("a"), found: Boolean = true,
        current: (reads: Int) -> Boolean = { true },
    ): Pair<List<String>, List<String>> = runBlocking {
        val left = ArrayDeque(answers.toList())
        val reads = mutableListOf<String>()
        val ended = mutableListOf<String>()
        personalUiaAlertRound(
            ids,
            current = { current(reads.size) },
            saved = { "saved $it" },
            read = { _, reference ->
                reads += reference
                left.removeFirst()
            },
            refresh = { open -> if (found) open.associateWith { "verified $it" } else null },
            end = { ended += it },
        )
        assertTrue(left.isEmpty())
        reads to ended
    }

    @Test
    fun onlyTwoRefusalsOfAVerifiedSelectionEndARelease() {
        val refused = AlertRead.Refused
        assertEquals(listOf("saved a", "verified a", "verified a") to listOf("a"), round(refused, refused, refused))
        for (other in listOf(AlertRead.Known, AlertRead.Unknown, AlertRead.Stale)) {
            assertEquals("$other", emptyList<String>(), round(refused, other).second)
            assertEquals("$other", emptyList<String>(), round(refused, refused, other).second)
        }
    }

    @Test
    fun anUnreachableHostOrAnotherConnectionEndsNothing() {
        val refused = AlertRead.Refused
        assertEquals(listOf("saved a") to emptyList<String>(), round(AlertRead.Unknown))
        assertEquals(listOf("saved a") to emptyList<String>(), round(refused, found = false))
        assertEquals(emptyList<String>(), round(refused, refused, refused, current = { it < 3 }).second)
        assertEquals(
            listOf("saved a") to emptyList<String>(),
            round(AlertRead.Known, ids = listOf("a", "b"), current = { it < 1 }),
        )
    }
}
