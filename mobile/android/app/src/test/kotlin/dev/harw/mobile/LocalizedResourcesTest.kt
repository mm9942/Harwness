package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

class LocalizedResourcesTest {
    // Match literal escapes before conversions so %% never claims an argument.
    private val format = Regex(
        """%%|%n|%(?:([1-9][0-9]*)[$])?[-#+ 0,(]*[0-9]*(?:\.[0-9]+)?([tT][a-zA-Z]|[bBhHsScCdoxXeEfgGaA])""",
    )

    private fun arguments(text: String, label: String): List<String> {
        val tokens = format.findAll(text).filter { it.groups[2] != null }.toList()
        if (tokens.isNotEmpty()) {
            assertTrue("$label has an invalid percent escape", '%' !in format.replace(text, ""))
        }
        return tokens.map { match ->
            val (position, conversion) = match.destructured
            assertTrue("$label needs positional arguments", tokens.size == 1 || position.isNotEmpty())
            "${position.ifEmpty { "1" }}:$conversion"
        }.sorted()
    }

    private fun Element.children(): List<Element> =
        (0 until childNodes.length).mapNotNull { childNodes.item(it) as? Element }

    private data class Resource(val formats: Map<String, List<String>>)

    private fun resources(language: HarwUiLanguage): Map<String, Resource> {
        val folder = if (language == HarwUiLanguage.English) "values" else "values-${language.code}"
        val files = File("src/main/res/$folder").listFiles().orEmpty()
            .filter { it.extension == "xml" }.sortedBy { it.name }
        val parser = DocumentBuilderFactory.newInstance().apply {
            setFeature("http://apache.org/xml/features/disallow-doctype-decl", true)
        }.newDocumentBuilder()
        val result = mutableMapOf<String, Resource>()
        for (file in files) {
            for (entry in parser.parse(file).documentElement.children()) {
                val forms = when (entry.tagName) {
                    "string" -> listOf(entry)
                    "plurals" -> entry.children().filter { it.tagName == "item" }
                    else -> continue
                }
                val key = "${entry.tagName}/${entry.getAttribute("name")}"
                val label = "$folder/${file.name} $key"
                if (entry.getAttribute("translatable") == "false") {
                    assertEquals("$label must live in values", HarwUiLanguage.English, language)
                    continue
                }
                assertTrue("$label duplicate resource", key !in result)
                val formats = mutableMapOf<String, List<String>>()
                for (form in forms) {
                    val quantity = if (entry.tagName == "string") "other" else form.getAttribute("quantity")
                    val text = form.textContent
                    assertTrue("$label missing quantity", quantity.isNotEmpty())
                    assertTrue("$label duplicate $quantity", quantity !in formats)
                    assertTrue("$label blank $quantity", text.isNotBlank())
                    formats[quantity] = if (entry.getAttribute("formatted") == "false") {
                        emptyList()
                    } else {
                        arguments(text, "$label $quantity")
                    }
                }
                assertTrue("$label missing default form", "other" in formats)
                result[key] = Resource(formats)
            }
        }
        assertTrue("Missing strings in $folder", result.isNotEmpty())
        return result
    }

    @Test
    fun everyLanguageSuppliesAllTranslatableStringsAndTheirFormatArguments() {
        val english = resources(HarwUiLanguage.English)
        for (language in HarwUiLanguage.entries) {
            if (language == HarwUiLanguage.English) continue
            val localized = resources(language)
            val missing = english.keys - localized.keys
            val extra = localized.keys - english.keys
            assertTrue("${language.code} missing $missing, unexpected $extra", missing.isEmpty() && extra.isEmpty())
            for ((key, resource) in localized) {
                val label = "${language.code} $key"
                val source = english.getValue(key).formats
                val absent = source.keys - resource.formats.keys
                assertTrue("$label missing $absent", absent.isEmpty())
                for ((quantity, actual) in resource.formats) {
                    // A language may add plural forms beyond those used in English.
                    val expected = source[quantity] ?: source.getValue("other")
                    assertEquals("$label $quantity", expected, actual)
                }
            }
        }
    }

    @Test
    fun formattingAllowsReorderingAndSingleImplicitArgumentsWithoutDroppingRepeatedSlots() {
        assertEquals(listOf("1:d", "2:s", "2:s"), arguments("%2\$s %1\$d%% %2\$s", "fixture"))
        assertEquals(arguments("%1\$d", "fixture"), arguments("%d", "fixture"))
        assertEquals(emptyList<String>(), arguments("%%", "fixture"))
    }
}
