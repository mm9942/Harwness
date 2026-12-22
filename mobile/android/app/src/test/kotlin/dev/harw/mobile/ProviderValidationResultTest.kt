package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ProviderKind
import uniffi.harw_mobile_ffi.ProviderRoute
import uniffi.harw_mobile_ffi.ProviderValidation
import uniffi.harw_mobile_ffi.ValidationOutcome

class ProviderValidationResultTest {
    private val provider = ProviderRoute(
        id = "xai",
        kind = ProviderKind.OPEN_AI_COMPATIBLE,
        baseUrl = "https://api.x.ai/v1",
        defaultModel = "grok-4.6",
        hasSecret = true,
        active = true,
    )

    private val models = ProviderValidation(
        outcome = ValidationOutcome.VALID,
        httpStatus = null,
        modelCount = 1u,
        models = listOf("grok-4.6"),
        detail = null,
        saved = false,
    )

    @Test
    fun editingTheFirstModelKeepsTheActualProfileChoiceVisibleUntilActivation() {
        val edited = provider.copy(defaultModel = "grok-new")
        val overview = ProviderOverview(listOf(edited), provider.id, provider.defaultModel)
        assertEquals(ActiveLabel.InProfile("grok-4.6"), overview.activeLabel(edited))
        assertEquals(ActiveLabel.Default, overview.copy(activeModel = "grok-new").activeLabel(edited))
        assertNull(overview.copy(activeProvider = "other").activeLabel(edited))
        assertNull(overview.copy(activeModel = null).activeLabel(edited))
    }

    @Test
    fun checkingASavedRouteShowsItsModelsWithoutClaimingANewSave() {
        val checked = RouteValidation(provider, models, ProviderValidationAction.Check)
        assertFalse(checked.result.saved)
        assertTrue(checked.persisted)
        assertEquals(listOf("grok-4.6"), checked.activatableModels)
    }

    @Test
    fun onlyACommittedSuccessfulSaveCanOfferModelsFromTheNewRoute() {
        assertTrue(RouteValidation(provider, models, ProviderValidationAction.Save).activatableModels.isEmpty())
        val committed = RouteValidation(provider, models.copy(saved = true), ProviderValidationAction.Save)
        assertTrue(committed.persisted)
        assertEquals(listOf("grok-4.6"), committed.activatableModels)
        val timeout = models.copy(outcome = ValidationOutcome.UNREACHABLE)
        val failed = RouteValidation(provider, timeout, ProviderValidationAction.Save)
        assertFalse(failed.persisted)
        assertTrue(failed.activatableModels.isEmpty())
        assertTrue(RouteValidation(provider, timeout, ProviderValidationAction.Check).activatableModels.isEmpty())
    }
}
