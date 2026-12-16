package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ProviderCredentialActionTest {
    @Test
    fun savedCredentialCanBeReplacedInPlaceWithoutDependingOnItsImportSource() {
        assertEquals(ProviderCredentialAction.Replace, providerCredentialAction(hasSecret = true, imported = false))
        assertEquals(ProviderCredentialAction.Replace, providerCredentialAction(hasSecret = true, imported = true))
        assertEquals(ProviderCredentialAction.Enter, providerCredentialAction(hasSecret = false, imported = true))
        assertNull(providerCredentialAction(hasSecret = false, imported = false))
    }
}
