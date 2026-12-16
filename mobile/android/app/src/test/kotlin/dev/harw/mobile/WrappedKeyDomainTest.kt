package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class WrappedKeyDomainTest {
    @Test
    fun fleetCustodyUsesASinglePurposeAndASeparateDirectoryAndAlias() {
        val fleet = WrappedKeyDomain.FleetHub
        val provider = WrappedKeyDomain.Provider
        assertTrue(fleet.accepts(FleetKeySlot))
        assertFalse(fleet.accepts("route-provider"))
        assertFalse(fleet.accepts("identity"))
        assertFalse(fleet.accepts("dod-answer-v1"))
        assertFalse(fleet.accepts("../hub-candidate-keys"))
        assertThrows(IllegalArgumentException::class.java) { fleet.aad("identity") }
        assertEquals("fleet-hub-role-v1", fleet.storageDirectory)
        assertNotEquals(provider.storageDirectory, fleet.storageDirectory)
        assertNotEquals(provider.keyAlias, fleet.keyAlias)
        assertNotEquals(provider.aad(FleetKeySlot).decodeToString(), fleet.aad(FleetKeySlot).decodeToString())
    }

    @Test
    fun preExistingProviderCiphertextKeepsItsNamespaceAndAssociatedData() {
        val provider = WrappedKeyDomain.Provider
        assertEquals("secrets", provider.storageDirectory)
        assertEquals(16 * 1024, provider.maxPlainBytes)
        assertEquals("dev.harw.mobile.secrets.v1:route-provider", provider.aad("route-provider").decodeToString())
    }

    @Test
    fun destinationProviderCredentialUsesTheEntireSlotNameLimit() {
        val slot = "route-v-" + "0".repeat(56)
        assertTrue(WrappedKeyDomain.Provider.accepts(slot))
        assertFalse(WrappedKeyDomain.Provider.accepts(slot + "0"))
        assertFalse(WrappedKeyDomain.FleetHub.accepts(slot))
    }

}
