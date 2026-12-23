package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileLearningRefusal

class PersonalUiaLearningPaneTest {
    @Test
    fun onlyTheRefusedSwitchOfANamedConversationHasItsOwnSentence() {
        val unsupported = MobileLearningRefusal.NOT_SUPPORTED
        for (wanted in listOf(false, true)) {
            assertEquals(
                R.string.uia_learning_control_named_refused,
                learningRefusal(unsupported, named = true, switched = wanted),
            )
            assertEquals(
                R.string.uia_persona_editor_refused_unsupported,
                learningRefusal(unsupported, named = false, switched = wanted),
            )
        }
        // Another change in a named conversation.
        assertEquals(
            R.string.uia_persona_editor_refused_unsupported,
            learningRefusal(unsupported, named = true, switched = null),
        )
        assertEquals(
            R.string.uia_learning_control_refused_paused,
            learningRefusal(MobileLearningRefusal.PAUSED, named = true, switched = false),
        )
    }
}
