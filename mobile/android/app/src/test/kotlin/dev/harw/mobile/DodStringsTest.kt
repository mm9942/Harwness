package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

/** The security texts of all dod*.xml files. A language may place a text in another file,
 * so only the union per language is compared. */
class DodStringsTest {
    // Match %% first so it claims no argument.
    private val format = Regex("""%%|%(?:[0-9]+[$])?[-#+ 0,(]*[0-9]*(?:\.[0-9]+)?[a-zA-Z]""")

    private fun placeholders(text: String): List<String> =
        format.findAll(text).map { it.value }.filter { it != "%%" }.sorted().toList()

    private fun Element.children(): List<Element> =
        (0 until childNodes.length).mapNotNull { childNodes.item(it) as? Element }

    /** "tag/name" to the placeholders of each quantity. A plain string counts as "other". */
    private fun texts(folder: String): Map<String, Map<String, List<String>>> {
        val files = File("src/main/res/$folder").listFiles().orEmpty()
            .filter { it.name.startsWith("dod") && it.extension == "xml" }.sortedBy { it.name }
        assertTrue("No security text files in $folder", files.isNotEmpty())
        val parser = DocumentBuilderFactory.newInstance().newDocumentBuilder()
        val result = mutableMapOf<String, Map<String, List<String>>>()
        for (file in files) {
            for (entry in parser.parse(file).documentElement.children()) {
                if (entry.tagName != "string" && entry.tagName != "plurals") continue
                val key = "${entry.tagName}/${entry.getAttribute("name")}"
                assertTrue("$folder/${file.name} defines $key again", key !in result)
                result[key] = if (entry.tagName == "string") {
                    mapOf("other" to placeholders(entry.textContent))
                } else {
                    entry.children().filter { it.tagName == "item" }
                        .associate { it.getAttribute("quantity") to placeholders(it.textContent) }
                }
            }
        }
        assertTrue("No security texts in $folder", result.isNotEmpty())
        return result
    }

    @Test
    fun everyLanguageHasTheSameSecurityTextsAndPlaceholders() {
        val english = texts("values")
        for (folder in listOf("values-de", "values-es", "values-fr")) {
            val localized = texts(folder)
            val missing = english.keys - localized.keys
            val extra = localized.keys - english.keys
            assertTrue("$folder missing $missing, unexpected $extra", missing.isEmpty() && extra.isEmpty())
            for ((key, forms) in localized) {
                val source = english.getValue(key)
                for ((quantity, actual) in forms) {
                    // A language may add plural forms beyond those used in English.
                    assertEquals("$folder $key $quantity", source[quantity] ?: source.getValue("other"), actual)
                }
            }
        }
    }

    @Test
    fun aLiteralPercentClaimsNoArgument() {
        assertEquals(listOf("%1\$s", "%2\$d"), placeholders("%2\$d %% %1\$s"))
        assertEquals(emptyList<String>(), placeholders("100%% sure"))
    }
}
