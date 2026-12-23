package dev.harw.mobile

import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileLearningNoteEffect
import uniffi.harw_mobile_ffi.MobileLearningRefusal
import uniffi.harw_mobile_ffi.MobileSensitivity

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

    @Test
    fun aRefusedNoteChangeNamesItsOwnReason() {
        for ((reason, text) in listOf(
            MobileLearningRefusal.NOT_PERMITTED to R.string.uia_learning_control_note_refused_rule,
            MobileLearningRefusal.NOT_SUPPORTED to R.string.uia_learning_control_note_refused_field,
            MobileLearningRefusal.OUTSIDE_TIME to R.string.uia_learning_control_note_refused_time,
            MobileLearningRefusal.PAUSED to R.string.uia_learning_control_refused_paused,
        )) assertEquals(text, learningNoteRefusal(reason))
    }

    @Test
    fun aLineIsTrimmedAndHasNoHiddenCharacters() {
        assertEquals("Likes tea", learningLine("  Likes tea ", 9))
        assertNull(learningLine("Likes tea", 8))
        // One character outside the basic plane counts once.
        assertEquals("\uD83C\uDF75", learningLine("\uD83C\uDF75", 1))
        assertNull(learningLine("  ", 9))
        for (hidden in listOf('\n', '\u0007', '\u061c', '\u200e', '\u2028', '\u202e', '\u2066', '\u206f')) {
            assertNull(learningLine("a${hidden}b", 9))
        }
    }

    @Test
    fun onlyANormalNoteWithoutAProjectCanReachTheModel() {
        val normal = MobileSensitivity.NORMAL
        assertEquals(MobileLearningNoteEffect.OWNER_ONLY, learningNoteEffect(false, normal, null))
        assertEquals(
            MobileLearningNoteEffect.UNCLASSIFIED,
            learningNoteEffect(true, MobileSensitivity.UNSPECIFIED, "project"),
        )
        assertEquals(MobileLearningNoteEffect.PROJECT, learningNoteEffect(true, normal, "project"))
        assertEquals(MobileLearningNoteEffect.WHEN_DISCLOSED, learningNoteEffect(true, normal, null))
    }

    private fun texts(folder: String, file: String): Map<String, String> =
        Regex("""<string name="([a-z_]+)">(.*)</string>""")
            .findAll(File("src/main/res/$folder/$file").readText())
            .associate { it.groupValues[1] to it.groupValues[2] }

    private fun placeholders(text: String) =
        Regex("""%[0-9]+[$]s""").findAll(text).map { it.value }.sorted().toList()

    @Test
    fun everyLanguageHasTheSameTextsAndPlaceholders() {
        for ((file, known) in listOf(
            "uia_learning_control_strings.xml" to "uia_learning_control_note_automatic",
            "uia_persona_editor_strings.xml" to "uia_persona_editor_learning_ends",
        )) {
            val english = texts("values", file)
            assertTrue(known in english)
            for (folder in listOf("values-de", "values-es", "values-fr")) {
                val other = texts(folder, file)
                assertEquals(folder, english.keys, other.keys)
                for ((name, text) in english) {
                    assertEquals("$folder $name", placeholders(text), placeholders(other.getValue(name)))
                }
            }
        }
    }
}
