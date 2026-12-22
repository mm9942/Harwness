package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileChatSettingsPurpose
import uniffi.harw_mobile_ffi.MobileChatSettingsRestriction

class PersonalUiaTurnChoiceTest {
    private val applied = PersonalUiaAppliedTurn(listOf(MobileChatSettingsPurpose.CONVERSE), null)

    private fun chosen(slot: Any) = PersonalUiaTurnChoice().apply {
        bind(slot)
        purpose = MobileChatSettingsPurpose.RESEARCH
        restriction = MobileChatSettingsRestriction.READ_ONLY
        applied = this@PersonalUiaTurnChoiceTest.applied
    }

    @Test
    fun theChoiceSurvivesANewVisitOfTheSameAssistant() {
        val slot = Any()
        val choice = chosen(slot)
        choice.bind(slot)
        assertEquals(MobileChatSettingsPurpose.RESEARCH, choice.purpose)
        assertEquals(MobileChatSettingsRestriction.READ_ONLY, choice.restriction)
        assertSame(applied, choice.applied)
    }

    @Test
    fun anotherAssistantStartsWithoutAChoice() {
        val choice = chosen(Any())
        choice.bind(Any())
        assertNull(choice.purpose)
        assertNull(choice.restriction)
        assertNull(choice.applied)
        assertTrue(choice.isDefault)
    }

    @Test
    fun aChoiceNeverLeavesOnAConnectionThatCannotApplyIt() {
        val older = PersonalUiaComposerPermit()
        val supported = PersonalUiaComposerPermit(choiceSupported = true)
        val choice = PersonalUiaTurnChoice()
        assertTrue(choice.sendable(older))
        assertTrue(choice.sendable(supported))
        choice.purpose = MobileChatSettingsPurpose.PLAN
        assertFalse(choice.sendable(older))
        assertTrue(choice.sendable(supported))
        choice.purpose = null
        choice.restriction = MobileChatSettingsRestriction.NO_TOOLS
        assertFalse(choice.sendable(older))
        assertTrue(choice.sendable(supported))
    }

    @Test
    fun purposesOfTheHostAreNeverOffered() {
        assertFalse(MobileChatSettingsPurpose.REFLECT in PersonalUiaTurnPurposes)
        assertFalse(MobileChatSettingsPurpose.REPORT in PersonalUiaTurnPurposes)
    }
}
