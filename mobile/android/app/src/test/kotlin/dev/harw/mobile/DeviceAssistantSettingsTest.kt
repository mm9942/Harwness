package dev.harw.mobile

import android.content.SharedPreferences
import java.lang.reflect.Proxy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.ServerProfile

class DeviceAssistantSettingsTest {
    private val profile = ServerProfile(
        version = 1u,
        label = "Gateway",
        serverNodeId = "coordinator",
        serverPublicKeyHex = "pin-fixture",
        onion = "example.onion:443",
    )
    private val online = WorkspaceState(
        profile = profile,
        profileCatalog = SessionProfileCatalog(listOf(SavedSessionProfile("source", "fixture")), "source"),
        deviceNodeId = "phone",
        setupPending = false,
        phase = ConnectionPhase.CONNECTED,
        activeRoute = ConnectionRoute.ONION,
        generation = 7L,
    )

    @Test
    fun digestBindsTheInstanceToItsServerWithoutNamingIt() {
        val digest = cloudUiaDigest("server-a", "instance-1")
        assertEquals(digest, cloudUiaDigest("server-a", "instance-1"))
        assertNotEquals(digest, cloudUiaDigest("server-b", "instance-1"))
        assertNotEquals(digest, cloudUiaDigest("server-a", "instance-2"))
        assertFalse(digest.contains("instance-1"))
    }

    @Test
    fun scopeSurvivesReconnectAndOnionChangeButNotAnotherServer() {
        val scope = online.cloudUiaScope()
        assertNotNull(scope)
        assertNull(online.copy(local = true).cloudUiaScope())
        assertNull(online.copy(profile = null).cloudUiaScope())
        val offline = online.copy(phase = ConnectionPhase.DISCONNECTED, generation = null, activeRoute = null)
        assertEquals(scope, offline.cloudUiaScope())
        assertEquals(scope, online.copy(profile = profile.copy(onion = "moved.onion:443")).cloudUiaScope())
        assertNotEquals(scope, online.copy(profile = profile.copy(endpoint = "other.example:443")).cloudUiaScope())
        assertNotEquals(scope, online.copy(profile = profile.copy(serverPublicKeyHex = "other")).cloudUiaScope())
    }

    @Test
    fun fleetWorkerScopeFollowsItsPinnedRouteGeneration() {
        val worker = FleetWorkerBinding(
            "fleet", "origin", "owner-pin", "owner-onion", 1uL, "worker", "worker-pin", "control-onion",
        )
        fun scope(binding: FleetWorkerBinding) = online.copy(
            profileCatalog = SessionProfileCatalog(listOf(SavedSessionProfile("source", "fixture", worker = binding)), "source"),
        ).cloudUiaScope()
        assertNotNull(scope(worker))
        assertEquals(scope(worker), scope(worker.copy()))
        assertNotEquals(online.cloudUiaScope(), scope(worker))
        assertNotEquals(scope(worker), scope(worker.copy(originGeneration = 2uL)))
    }

    private data class Row(val name: String, val instance: String)

    @Test
    fun storedChoiceResolvesOnlyToItsOwnUniqueRow() {
        val first = Row("First", "instance-1")
        val second = Row("Second", "instance-2")
        val rows = listOf(first, second)
        val stored = cloudUiaDigest("server-a", "instance-2")
        assertEquals(second, chosenCloudUia(rows, "server-a", stored) { it.instance })
        assertNull(chosenCloudUia(rows, "server-a", null) { it.instance })
        assertNull(chosenCloudUia(listOf(first), "server-a", null) { it.instance })
        assertNull(chosenCloudUia(listOf(first), "server-a", stored) { it.instance })
        assertNull(chosenCloudUia(rows + second.copy(name = "Copy"), "server-a", stored) { it.instance })
        assertNull(chosenCloudUia(rows, "server-b", stored) { it.instance })
    }

    @Test
    fun earlierSelectionNeedsExactlyOneMatchingRow() {
        val rows = listOf("instance-1", "instance-2")
        assertEquals("instance-2", earlierCloudUia(rows) { it == "instance-2" })
        assertNull(earlierCloudUia(rows) { it == "instance-3" })
        assertNull(earlierCloudUia(rows + "instance-2") { it == "instance-2" })
        assertNull(earlierCloudUia(listOf("instance-1")) { it == "instance-2" })
    }

    @Test
    fun migrationNeverReplacesAStoredChoice() {
        val settings = DeviceAssistantSettings(MemoryPreferences().prefs)
        assertFalse(settings.hasCloudChoice("server-a"))
        assertTrue(settings.adoptCloudChoice("server-a", "instance-1"))
        assertTrue(settings.hasCloudChoice("server-a"))
        assertEquals(cloudUiaDigest("server-a", "instance-1"), settings.cloudChoice("server-a"))
        assertFalse(settings.adoptCloudChoice("server-a", "instance-2"))
        assertEquals(cloudUiaDigest("server-a", "instance-1"), settings.cloudChoice("server-a"))
        assertTrue(settings.setCloudChoice("server-a", "instance-2"))
        assertEquals(cloudUiaDigest("server-a", "instance-2"), settings.cloudChoice("server-a"))
    }

    @Test
    fun serversKeepIndependentChoicesAcrossRestart() {
        val memory = MemoryPreferences()
        val settings = DeviceAssistantSettings(memory.prefs)
        assertTrue(settings.setCloudChoice("server-a", "instance-1"))
        assertNull(settings.cloudChoice("server-b"))
        assertTrue(settings.setCloudChoice("server-b", "instance-2"))
        val restarted = DeviceAssistantSettings(memory.prefs)
        assertEquals(cloudUiaDigest("server-a", "instance-1"), restarted.cloudChoice("server-a"))
        assertEquals(cloudUiaDigest("server-b", "instance-2"), restarted.cloudChoice("server-b"))
        assertEquals(2, memory.values.size)
        for (text in memory.values.keys + memory.values.values) {
            for (plain in listOf("server-a", "server-b", "instance-1", "instance-2")) assertFalse(text.contains(plain))
        }
    }

    @Test
    fun failedWriteLeavesThePreviousChoice() {
        val memory = MemoryPreferences()
        val settings = DeviceAssistantSettings(memory.prefs)
        memory.failing = true
        assertFalse(settings.setCloudChoice("server-a", "instance-1"))
        assertFalse(settings.adoptCloudChoice("server-a", "instance-1"))
        assertTrue(memory.values.isEmpty())
        memory.failing = false
        assertTrue(settings.setCloudChoice("server-a", "instance-1"))
        memory.failing = true
        assertFalse(settings.setCloudChoice("server-a", "instance-2"))
        assertEquals(cloudUiaDigest("server-a", "instance-1"), settings.cloudChoice("server-a"))
    }

    /** Like Android, a failed commit still changes the values in memory. */
    private class MemoryPreferences {
        val values = mutableMapOf<String, String>()
        var failing = false
        val prefs: SharedPreferences = Proxy.newProxyInstance(
            SharedPreferences::class.java.classLoader, arrayOf<Class<*>>(SharedPreferences::class.java),
        ) { _, method, _ ->
            when (method.name) {
                "getAll" -> values.toMap()
                "edit" -> editor()
                else -> error(method.name)
            }
        } as SharedPreferences

        private fun editor(): SharedPreferences.Editor {
            val pending = mutableMapOf<String, String?>()
            return Proxy.newProxyInstance(
                SharedPreferences.Editor::class.java.classLoader,
                arrayOf<Class<*>>(SharedPreferences.Editor::class.java),
            ) { proxy, method, args ->
                when (method.name) {
                    "putString" -> proxy.also { pending[args[0] as String] = args[1] as String }
                    "remove" -> proxy.also { pending[args[0] as String] = null }
                    "commit" -> {
                        for ((key, value) in pending) if (value == null) values.remove(key) else values[key] = value
                        !failing
                    }
                    else -> error(method.name)
                }
            } as SharedPreferences.Editor
        }
    }
}
