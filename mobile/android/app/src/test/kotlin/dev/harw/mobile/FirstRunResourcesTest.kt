package dev.harw.mobile

import java.io.File
import java.util.Locale
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

class FirstRunResourcesTest {
    private fun textFor(language: HarwUiLanguage): Map<String, String> {
        val folder = if (language == HarwUiLanguage.English) "values" else "values-${language.code}"
        val strings = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/onboarding.xml"))
            .getElementsByTagName("string")
        return (0 until strings.length).associate { index ->
            val entry = strings.item(index) as Element
            entry.getAttribute("name") to entry.textContent.trim()
        }
    }

    @Test
    fun everyLanguageNamesTheAppAndHasFourDistinctSetupActionsWithoutFallback() {
        val expected = textFor(HarwUiLanguage.English).keys
        val actions = expected.filter { it.endsWith("_action") }
        assertEquals(4, actions.size)
        for (language in HarwUiLanguage.entries) {
            val text = textFor(language)
            assertEquals(language.code, expected, text.keys)
            assertTrue(language.code, text.values.all { it.isNotBlank() })
            assertEquals(language.code, 4, actions.map(text::getValue).toSet().size)
            for (key in listOf("onboarding_title", "onboarding_connect_detail")) {
                val formatted = text.getValue(key).format(Locale.ROOT, "FixtureApp")
                assertTrue("${language.code} $key", formatted.contains("FixtureApp"))
            }
        }
    }
}
