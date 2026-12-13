package dev.harw.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ProviderVpnHintTest {
    @Test
    fun onlyMatchesTheDirectPublicXaiApi() {
        assertTrue(isPublicXaiEndpoint("https://api.x.ai/v1"))
        assertTrue(isPublicXaiEndpoint("https://API.X.AI:443/v1/"))
        assertFalse(isPublicXaiEndpoint("https://api.x.ai.example.org/v1"))
        assertFalse(isPublicXaiEndpoint("https://api.x.ai@127.0.0.1/v1"))
        assertFalse(isPublicXaiEndpoint("https://proxy@api.x.ai/v1"))
        assertFalse(isPublicXaiEndpoint("https://api.x.ai:8443/v1"))
        assertFalse(isPublicXaiEndpoint("http://api.x.ai/v1"))
        assertFalse(isPublicXaiEndpoint("https://api.x.ai/other/v1"))
        assertFalse(isPublicXaiEndpoint("https://api.x.ai/v1?redirect=other"))
        assertFalse(isPublicXaiEndpoint("invalid URL"))
    }
}
