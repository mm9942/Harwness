package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettings
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealth
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupOperation
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupProposal
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as SettingsStatus

class PersonalUiaSettingsTest {
    @Test
    fun profileProposalEffectsDoNotImplyAHealthResultOrApproval() {
        val proposed = MobilePersonalUiaSetupProposal(
            "fixture-uia", 12uL, "1234." + "a".repeat(64), true, false,
        )
        assertEquals(
            mapOf(
                R.string.uia_setup_proposal_replaces to true,
                R.string.uia_setup_proposal_context to false,
            ),
            proposed.effects().toMap(),
        )
    }

    @Test
    fun eachPreparedOperationNamesOnlyItsOwnEffects() {
        fun proposed(operation: MobilePersonalUiaSetupOperation, replaces: Boolean = false) =
            MobilePersonalUiaSetupProposal(
                "fixture-uia", 12uL, "1234." + "a".repeat(64), replaces, false, operation,
            )
        assertEquals(
            listOf(
                R.string.uia_setup_offer_replaces to true,
                R.string.uia_setup_offer_remote to false,
            ),
            proposed(
                MobilePersonalUiaSetupOperation.SelectModel("fixture-provider", "fixture/model", false),
                replaces = true,
            ).effects(),
        )
        assertEquals(
            listOf(
                R.string.uia_setup_offer_remote to true,
                R.string.uia_setup_offer_credential to false,
            ),
            proposed(
                MobilePersonalUiaSetupOperation.CheckProvider("fixture-provider", "fixture/model", true, false),
            ).effects(),
        )
        assertTrue(proposed(MobilePersonalUiaSetupOperation.CheckGateway).effects().isEmpty())
    }

    @Test
    fun setupObservationsRemainIndependentWithoutAProviderStatus() {
        val health = MobilePersonalUiaSetupHealth(
            "2026-03-08T19:00:00Z", true, false, false, true, false,
        )
        assertEquals(
            mapOf(
                R.string.uia_setup_config to true,
                R.string.uia_setup_auth to false,
                R.string.uia_setup_storage to false,
                R.string.uia_setup_model to true,
                R.string.uia_setup_assistant to false,
            ),
            health.observations().toMap(),
        )
    }

    @Test
    fun lostReplyRevocationChangedRevisionAndConfirmedChangeRetireTheOldComposer() {
        for (status in SettingsStatus.entries) {
            assertEquals(
                status in setOf(SettingsStatus.APPLIED, SettingsStatus.REVOKED,
                    SettingsStatus.REFRESH_REQUIRED, SettingsStatus.UNCONFIRMED),
                personalSettingsRetire(status),
            )
        }
        assertFalse(personalSettingsRetire(null))
    }

    @Test
    fun failedReadCannotReuseAnOlderGrantOrInventAChoice() = runBlocking {
        val session = PersonalUiaSettingsSession()
        session.read({ false }) { error("must stay locked") }
        assertFalse(session.visible)
        for (status in listOf(SettingsStatus.READY, SettingsStatus.UNSUPPORTED, SettingsStatus.DENIED)) {
            session.read({ true }) { MobilePersonalUiaSettings(status, 1uL, null, emptyList(), null) }
            assertEquals(if (status == SettingsStatus.READY) SettingsStatus.UNAVAILABLE else status, session.status)
            session.choose(0)
            session.apply({ true }, { true }) { _, _ -> throw AssertionError("no approved choice") }
            assertNull(session.data)
            assertNull(session.selected)
            session.clear()
        }
    }

    @Test
    fun pauseWithdrawsEvenAnInFlightCatalogAndReselectionDiscardsLateResults() = runBlocking {
        val session = PersonalUiaSettingsSession()
        val response = CompletableDeferred<MobilePersonalUiaSettings?>()
        val pending = launch(start = CoroutineStart.UNDISPATCHED) {
            session.read({ true }) { response.await() }
        }
        assertTrue(session.busy)
        session.read({ true }) { throw AssertionError("duplicate request") }
        session.clear()
        pending.join()
        assertTrue(pending.isCancelled)
        assertFalse(session.visible)
        assertFalse(session.busy)
        var current = true
        session.read({ current }) {
            current = false
            MobilePersonalUiaSettings(SettingsStatus.REVOKED, null, null, emptyList(), null)
        }
        assertFalse(session.visible)
        assertNull(session.status)
        assertNull(session.data)
    }
}
