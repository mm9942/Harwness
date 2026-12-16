package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

class ChatVersionsDedupeTest {
    private fun user(id: String, vararg refs: String) =
        TranscriptEntry(id, TranscriptKind.USER, "Same prompt", null, refs.toList(), null)

    @Test
    fun separateStableIdsKeepTheirOwnImageReferencesInOrder() {
        val first = user("first", "one", "two")
        val second = user("second", "three", "four")
        val shown = dedupeUserRuns(listOf(first, second))
        assertEquals(listOf("first", "second"), shown.map { it.id })
        assertEquals(listOf(listOf("one", "two"), listOf("three", "four")), shown.map { it.images })
        assertEquals("second", selectedForkRow(shown, 1, Int.MAX_VALUE)?.selected?.itemId)
    }

    @Test
    fun separateStableIdsStayVisibleEvenWhenContentAndReferencesMatch() {
        val first = user("first", "shared")
        val second = user("second", "shared")
        assertEquals(listOf(first, second), dedupeUserRuns(listOf(first, second)))
    }

    @Test
    fun versionNavigationKeepsPreviousSuffixSeparateFromActiveHistory() {
        val prefix = TranscriptEntry("prior", TranscriptKind.ASSISTANT, "Earlier answer", null, emptyList(), null)
        val first = user("original", "old-asset")
        val firstReply = TranscriptEntry("old-reply", TranscriptKind.ASSISTANT, "Original answer", null, emptyList(), null)
        val later = user("following", "later-asset")
        val regenerated = user("new-id", "old-asset")
        val live = listOf(prefix, regenerated)
        val saved = mapOf("prior" to listOf(ChatVersion(listOf(first, firstReply, later))))
        fun display(index: Int?) = applyViewing(live, VersionsUi(
            saved, if (index == null) emptyMap() else mapOf("prior" to index), { _, _ -> }, { _, _, _ -> },
        ))
        assertEquals(listOf(prefix, first, firstReply, later) to 1, display(0))
        assertEquals(live to Int.MAX_VALUE, display(null))
        assertEquals(listOf("prior", "new-id"), live.map { it.id })
    }

    @Test
    fun ordinarySendNeedsTheVisibleCurrentTailEvenWhenANewReplyArrives() {
        val old = user("old", "old-image")
        val archived = mapOf("" to listOf(ChatVersion(listOf(old))))
        val earlier = mapOf("" to 0)
        fun ui(selection: Map<String, Int>) = VersionsUi(
            archived, selection, { _, _ -> error("unexpected navigation") }, { _, _, _ -> error("unexpected rewrite") },
        )
        val live = listOf(user("current"), user("new-prompt"),
            TranscriptEntry("reply", TranscriptKind.ASSISTANT, "Answer", null, emptyList(), null))
        assertFalse(ui(earlier).canSendNewMessage(live, earlier))
        assertEquals(listOf(old) to 0, applyViewing(live, ui(earlier)))
        val returned = ui(emptyMap())
        assertTrue(returned.canSendNewMessage(live, emptyMap()))
        assertEquals(live to Int.MAX_VALUE, applyViewing(live, returned))
        assertEquals(listOf(old) to 0, applyViewing(live, ui(earlier)))
    }

    @Test
    fun staleSendCallbacksCannotCrossAChangeOfViewedVersion() {
        val live = listOf(user("first"), user("current"))
        val versions = mapOf("first" to listOf(ChatVersion(listOf(user("earlier")))))
        val earlier = mapOf("first" to 0)
        val currentUi = VersionsUi(versions, emptyMap(), { _, _ -> }, { _, _, _ -> })
        val olderUi = VersionsUi(versions, earlier, { _, _ -> }, { _, _, _ -> })
        assertFalse(currentUi.canSendNewMessage(live, earlier))
        assertFalse(olderUi.canSendNewMessage(live, emptyMap()))
        assertFalse(olderUi.canSendNewMessage(live, earlier))
        assertTrue(currentUi.canSendNewMessage(live, emptyMap()))
    }

    @Test
    fun consecutiveReplayOfSameStableItemStillCollapses() {
        val event = user("same-event", "one", "two")
        assertEquals(listOf(event), dedupeUserRuns(listOf(event, event.copy())))
    }
}
