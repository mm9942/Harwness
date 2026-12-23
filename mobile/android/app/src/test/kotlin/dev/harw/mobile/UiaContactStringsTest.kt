package dev.harw.mobile

import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class UiaContactStringsTest {
    private fun texts(folder: String): Map<String, String> =
        Regex("""<string name="([a-z_]+)">(.*)</string>""")
            .findAll(File("src/main/res/$folder/uia_contact_strings.xml").readText())
            .associate { it.groupValues[1] to it.groupValues[2] }

    private fun placeholders(text: String) =
        Regex("""%[0-9]+[$]s""").findAll(text).map { it.value }.sorted().toList()

    @Test
    fun everyLanguageHasTheSameTextsAndPlaceholders() {
        val english = texts("values")
        assertTrue("uia_contact_topics_unsupported" in english)
        for (folder in listOf("values-de", "values-es", "values-fr")) {
            val other = texts(folder)
            assertEquals(folder, english.keys, other.keys)
            for ((name, text) in english) {
                assertEquals("$folder $name", placeholders(text), placeholders(other.getValue(name)))
            }
        }
    }
}
