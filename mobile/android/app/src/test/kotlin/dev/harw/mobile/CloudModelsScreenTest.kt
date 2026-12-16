package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.CloudModel
import uniffi.harw_mobile_ffi.CloudProvider
import uniffi.harw_mobile_ffi.CloudRole
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.ManageAuthKind
import uniffi.harw_mobile_ffi.ManageKnownAuth
import uniffi.harw_mobile_ffi.ManageSupport

class CloudModelsScreenTest {
    private val handle = "0123456789abcdef0123456789abcdef"
    private val fakeSecret = "sk-test-FAKE-0000000000000000"

    private fun support(
        manage: Boolean = true, stepup: Boolean = true, control: Boolean = true,
    ) = ManageSupport(
        manage = manage, stepup = stepup, observe = true, steer = true, approve = true, control = control,
    )

    private fun catalog(provider: String = "p", id: String = "org/m:1", lifecycle: String = "active", enabled: Boolean = true) =
        CloudCatalog(
            providers = listOf(CloudProvider(
                name = provider, api = "openai-chat", baseUrl = "https://example.test", enabled = enabled,
                authKind = ManageAuthKind.NONE, authName = null, hasSecret = false, models = listOf(id), maxConcurrency = null,
            )),
            models = listOf(CloudModel(
                key = "$provider/$id", id = id, name = null, provider = provider, aliases = emptyList(),
                contextWindow = null, maxTokens = null, reasoning = true, inputTypes = listOf("text"), lifecycle = lifecycle,
            )),
            roles = listOf(CloudRole("uia", "UIA", provider, id, "profile", "high")),
            liveProvider = null, liveModel = null, note = "",
        )

    @Test
    fun uiaGrantIsIndependentOfGenericStepUpAndNeverEnablesProviderWrites() {
        val owner = support(stepup = false)
        assertNull(uiaModelWriteBlock(owner, hasAccess = true))
        assertNotNull(manageWriteBlock(owner))
        assertFalse(configWritable(owner))
        assertNotNull(uiaModelWriteBlock(support(), hasAccess = false))
        for (blocked in listOf(
            null, owner.copy(control = false), owner.copy(approve = false),
            owner.copy(observe = false), owner.copy(manage = false),
        )) assertNotNull(uiaModelWriteBlock(blocked, hasAccess = true))
    }

    @Test
    fun uiaModelExplainsTheMissingDeviceRightsBeforeTheSeparateOwnerGrant() {
        val device = support(stepup = false)
        fun hint(control: Boolean, approve: Boolean) = requireNotNull(
            uiaModelWriteBlock(device.copy(control = control, approve = approve), hasAccess = false),
        )

        val missingApproval = hint(control = true, approve = false)
        assertTrue("Approve" in missingApproval)
        assertFalse("Control" in missingApproval)
        val missingControl = hint(control = false, approve = true)
        assertTrue("Control" in missingControl)
        assertFalse("Approve" in missingControl)
        val missingBoth = hint(control = false, approve = false)
        assertTrue("Control" in missingBoth && "Approve" in missingBoth)
        assertTrue("Owner-Gerät" in hint(control = true, approve = true))
        assertNull(uiaModelWriteBlock(device, hasAccess = true))
    }

    @Test
    fun uiaUsesOnlyAnEnabledCatalogModelAndDoesNotRewriteEffort() {
        val id = "org/m:1"
        assertEquals("/models set uia p/$id", uiaModelLine(catalog(), "p", id))
        assertNull(uiaModelLine(catalog(enabled = false), "p", id))
        assertNull(uiaModelLine(catalog(lifecycle = "retired"), "p", id))
        assertNull(uiaModelLine(catalog(), "p", "other"))
        assertNull(uiaModelLine(catalog(), "other", id))
        assertNull(uiaModelLine(catalog().copy(roles = emptyList()), "p", id))
        for (bad in listOf("m high", "a//b", "/m", "m/", "../m", "org/./m", "model\n/reset", "a".repeat(257))) {
            assertNull(uiaModelLine(catalog(id = bad), "p", bad))
        }
        assertNull(uiaModelLine(catalog(provider = "p/a"), "p/a", id))
        val long = "x".repeat(256)
        assertNull(uiaModelLine(catalog(provider = long, id = long), long, long))
    }

    @Test
    fun roleEditorDoesNotSurviveDisconnectProfileSwitchOrCatalogReplacement() {
        val first = SavedSessionProfile("first", "fixture")
        val second = SavedSessionProfile("second", "fixture")
        val profiles = SessionProfileCatalog(listOf(first, second), first.id)
        val online = WorkspaceState(
            profile = ServerProfile(version = 1u, label = "Cloud", serverNodeId = "host", serverPublicKeyHex = "pin"),
            profileCatalog = profiles, phase = ConnectionPhase.CONNECTED, generation = 9L,
            setupPending = false, deviceNodeId = "owner",
        )
        val source = requireNotNull(cloudModelSource(online))
        val catalog = catalog()
        val open = online.copy(manage = ManageState(catalog = catalog, catalogSource = source))
        assertTrue(open.currentCloudCatalog(source, catalog))
        for (changed in listOf(
            open.copy(phase = ConnectionPhase.RECONNECTING), open.copy(generation = 10L), open.copy(stopping = true),
            open.copy(deviceNodeId = "other"), open.copy(sessionResetEpoch = 1L), open.copy(local = true),
            open.copy(profile = source.profile.copy(serverPublicKeyHex = "replacement")),
            open.copy(profileCatalog = profiles.copy(activeId = second.id)),
            open.copy(manage = open.manage.copy(catalog = catalog.copy())),
            open.copy(manage = open.manage.copy(catalogError = "stale")),
        )) assertFalse(changed.currentCloudCatalog(source, catalog))
    }

    private fun known(auth: ManageKnownAuth) = ProviderAddRequest(
        known = true, catalogId = "anthropic", auth = auth, name = "anthropic-key", keyName = "anthropic-key",
        api = null, baseUrl = null, authHeader = null,
    )

    private fun custom(
        auth: ManageKnownAuth,
        api: String? = "openai-chat",
        url: String? = "https://llm.example.test/v1",
        header: String? = null,
    ) = ProviderAddRequest(
        known = false, catalogId = null, auth = auth, name = "eigen", keyName = "eigen-key",
        api = api, baseUrl = url, authHeader = header,
    )

    @Test
    fun modelsSetLineWithAndWithoutEffort() {
        assertEquals("/models set uia p/m high", modelsSetLine("uia", "p", "m", "high"))
        val plain = modelsSetLine("uia", "p", "m", null)
        assertEquals("/models set uia p/m", plain)
        assertFalse(plain!!.endsWith(" "))
        assertNull(modelsSetLine("uia", "p", "a b", null))
        assertNull(modelsSetLine("uia", "p", "m", "extreme"))
    }

    @Test
    fun modelSwitchAndScanLines() {
        assertEquals("/model switch p/m", modelSwitchLine("p", "m"))
        assertNull(modelSwitchLine("p", "a b"))
        assertNull(modelSwitchLine("p/q", "m"))
        assertEquals("/models scan", modelsScanLine(null))
        assertEquals("/models scan p", modelsScanLine("p"))
        assertNull(modelsScanLine("a b"))
    }

    @Test
    fun providerAddKnownLines() {
        assertEquals(
            "/provider add anthropic --auth api-key --name anthropic-key --key $handle",
            providerAddLine(known(ManageKnownAuth.API_KEY), handle),
        )
        val oauth = providerAddLine(known(ManageKnownAuth.OAUTH), null)
        assertEquals("/provider add anthropic --auth oauth --name anthropic-key", oauth)
        assertFalse(oauth!!.contains("--key"))
    }

    @Test
    fun providerAddCustomLines() {
        assertEquals(
            "/provider add-custom eigen --api openai-chat --base-url https://llm.example.test/v1 " +
                "--key $handle --auth-header bearer",
            providerAddLine(custom(ManageKnownAuth.API_KEY, header = "bearer"), handle),
        )
        val none = providerAddLine(custom(ManageKnownAuth.NONE), null)
        assertNotNull(none)
        assertTrue(none!!.endsWith("--no-auth"))
        assertNull(providerAddLine(custom(ManageKnownAuth.API_KEY), null))
        assertNull(providerAddLine(custom(ManageKnownAuth.NONE, api = "grpc"), null))
        assertNull(providerAddLine(custom(ManageKnownAuth.API_KEY), "abc def"))
        assertNull(providerAddLine(custom(ManageKnownAuth.NONE, url = "https://llm.example.test/" + "a".repeat(600)), null))
    }

    @Test
    fun customUrlRules() {
        assertNull(customBaseUrlProblem("https://llm.example.test/v1"))
        listOf(
            "http://llm.example.test/v1",
            "https://user:pw@llm.example.test/v1",
            "https://llm.example.test/v1?k=v",
            "https://llm.example.test/v1#f",
            "https://localhost/v1",
            "https://10.0.0.1/v1",
            "https://[::1]/",
            "https:///v1",
        ).forEach { assertNotNull(it, customBaseUrlProblem(it)) }
    }

    @Test
    fun writeBlockedWithoutControl() {
        assertEquals("Ändern braucht Profil Voll", manageWriteBlock(support(control = false)))
        assertNull(manageWriteBlock(support()))
        assertEquals(NO_MANAGE_TEXT, manageWriteBlock(null))
        assertNotNull(manageWriteBlock(support(stepup = false)))
    }

    @Test
    fun authLabelsNeverShowValues() {
        assertEquals("Secret-Store anthropic-key", authLabel(ManageAuthKind.SECRETS, "anthropic-key", true))
        assertEquals("Secret-Store anthropic-key (fehlt)", authLabel(ManageAuthKind.SECRETS, "anthropic-key", false))
    }

    @Test
    fun noSecretInLines() {
        // Nur der Griff darf in Zeilen stehen, nie der Klartext-Wert.
        val lines = listOf(
            providerAddLine(known(ManageKnownAuth.API_KEY), handle),
            providerAddLine(known(ManageKnownAuth.OAUTH), null),
            providerAddLine(custom(ManageKnownAuth.API_KEY, header = "x-api-key"), handle),
            providerAddLine(custom(ManageKnownAuth.NONE), null),
            modelsSetLine("uia", "p", "m", "high"),
            modelSwitchLine("p", "m"),
            authLabel(ManageAuthKind.SECRETS, "anthropic-key", true),
        )
        lines.forEach {
            assertNotNull(it)
            assertFalse(it!!.contains(fakeSecret))
        }
        assertTrue(lines[0]!!.contains(handle))
    }
}
