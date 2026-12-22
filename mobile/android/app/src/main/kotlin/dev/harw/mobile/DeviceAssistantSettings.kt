package dev.harw.mobile

import android.content.Context
import android.content.SharedPreferences
import java.security.MessageDigest
import java.util.Base64
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.UiaStore

// "cloudUia" is the personal UIA of a server. CloudAssistant is something else:
// the shared private assistant of the gateway.

private const val AssistantPreferencesName = "harw_assistant_settings"

// The picker and the migration can run in two windows at the same time.
private val cloudChoiceLock = Any()

/** The UIA this device uses for new local chats. */
internal sealed interface LocalAssistantChoice {
    data class Ready(
        val uiaId: String,
        val name: String,
        val model: String?,
        val effort: String?,
    ) : LocalAssistantChoice

    /** Nothing is selected, or the selected definition is gone or unusable. */
    data object Unavailable : LocalAssistantChoice

    /** The setting could not be read. */
    data object Failed : LocalAssistantChoice
}

/** Reads the device setting. An empty name is passed through; the UI names it. */
internal suspend fun readLocalAssistant(context: Context): LocalAssistantChoice = try {
    val setup = withContext(Dispatchers.IO) { UiaStore(context.filesDir.path).use { it.localAssistant() } }
    val id = setup.uiaId
    if (!setup.available || id.isNullOrBlank()) {
        LocalAssistantChoice.Unavailable
    } else {
        LocalAssistantChoice.Ready(id, setup.name, setup.model, setup.effort)
    }
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    LocalAssistantChoice.Failed
}

/** The server profile a cloud choice belongs to, null for the device itself. Works offline. */
internal fun WorkspaceState.cloudUiaScope(): String? = if (local) null else sessionSourceKey()

private fun assistantDigest(text: String): String {
    val digest = MessageDigest.getInstance("SHA-256").digest(text.encodeToByteArray())
    return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
}

internal fun cloudUiaDigest(scope: String, instanceId: String): String =
    assistantDigest("harw:assistant-choice:v1\n$scope\n$instanceId")

/** The chosen personal UIA per server profile. A display preference, not an authorization. */
internal class DeviceAssistantSettings(private val prefs: SharedPreferences) {
    constructor(context: Context) : this(
        context.applicationContext.getSharedPreferences(AssistantPreferencesName, Context.MODE_PRIVATE),
    )

    fun hasCloudChoice(scope: String): Boolean = cloudChoice(scope) != null

    /** The stored digest, never an instance id. */
    fun cloudChoice(scope: String): String? = prefs.all[key(scope)] as? String

    /** False means the previous choice still stands. */
    fun setCloudChoice(scope: String, instanceId: String): Boolean = synchronized(cloudChoiceLock) {
        write(scope, instanceId)
    }

    /** Stores an earlier selection; false if anything is stored already. */
    fun adoptCloudChoice(scope: String, instanceId: String): Boolean = synchronized(cloudChoiceLock) {
        !hasCloudChoice(scope) && write(scope, instanceId)
    }

    private fun write(scope: String, instanceId: String): Boolean {
        val key = key(scope)
        val previous = cloudChoice(scope)
        if (prefs.edit().putString(key, cloudUiaDigest(scope, instanceId)).commit()) return true
        // A failed commit still changes the values in memory.
        val undo = prefs.edit()
        if (previous == null) undo.remove(key) else undo.putString(key, previous)
        undo.commit()
        return false
    }

    private fun key(scope: String): String = "cloud_v1_" + assistantDigest(scope)
}

/** One directory read. [hasSetting] without [chosen] means the stored UIA is no longer available.
 * [chosen] is one of [choices] and is closed with them. */
internal class CloudUiaRows(
    val choices: List<MobilePersonalUiaChoice>,
    val chosen: MobilePersonalUiaChoice?,
    val hasSetting: Boolean,
) : AutoCloseable {
    override fun close() = choices.forEach { it.selection.close() }
}

/** Null also when the stored UIA is missing or not unique. */
internal fun <T : Any> chosenCloudUia(
    rows: List<T>,
    scope: String,
    stored: String?,
    instanceId: (T) -> String,
): T? = if (stored == null) null else rows.singleOrNull { cloudUiaDigest(scope, instanceId(it)) == stored }

/** An earlier selection counts only when it matches exactly one listed UIA. */
internal fun <T : Any> earlierCloudUia(rows: List<T>, matches: (T) -> Boolean): T? = rows.singleOrNull(matches)
