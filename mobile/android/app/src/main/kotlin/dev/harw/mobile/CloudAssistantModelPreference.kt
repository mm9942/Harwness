package dev.harw.mobile

import android.content.Context
import android.util.AtomicFile
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.FileNotFoundException
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

// Two windows can hold distinct owner objects for the same saved profile.
// Share only a revision under the opaque file key, never models or credentials.
private val modelRevisions = ConcurrentHashMap<String, MutableStateFlow<CloudAssistantModelRevision>>()

/** Identity changes on every attempt, including an uncertain commit or a switch back. */
internal class CloudAssistantModelRevision(val verified: Boolean)

/** A preference belongs to one saved profile, server identity and enrolled device. */
internal data class CloudAssistantModelOwner(
    val profileId: String, val serverId: String, val serverKey: String, val deviceId: String,
) {
    init { require(listOf(profileId, serverId, serverKey, deviceId).all { it.isNotBlank() }) }

    private val changes = modelRevisions.getOrPut(key()) { MutableStateFlow(CloudAssistantModelRevision(true)) }
    val revision = changes.asStateFlow()

    /** Caller holds SharedStorageLock. An I/O error can happen after the file was replaced. */
    fun change(expected: CloudAssistantModelRevision, save: () -> Unit) {
        check(expected === changes.value)
        var verified = false
        try {
            save()
            verified = true
        } finally {
            changes.value = CloudAssistantModelRevision(verified)
        }
    }

    fun matches(current: WorkspaceState, target: CloudAssistantTarget): Boolean =
        current.generation == target.generation && current.profile == target.profile &&
            current.profileVisit()?.id == profileId && current.deviceNodeId == deviceId &&
            target.profile.serverNodeId == serverId && target.profile.serverPublicKeyHex == serverKey

    fun key(): String {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            listOf("cloud-assistant-model-v1", profileId, serverId, serverKey, deviceId).forEach(output::writeUTF)
        }
        return sha256Hex(bytes.toByteArray())
    }
}

/** A tap must still refer to the selection that the composer actually showed. */
internal class CloudAssistantModelSnapshot(
    private val owner: CloudAssistantModelOwner,
    val revision: CloudAssistantModelRevision,
    val model: String?,
) {
    fun current(active: CloudAssistantModelOwner?): Boolean =
        active == owner && revision.verified && owner.revision.value === revision
}

/** Stores only the explicitly selected model identifier, never messages or credentials. */
internal class CloudAssistantModelPreference(context: Context, private val owner: CloudAssistantModelOwner) {
    private val file = AtomicFile(context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}"))

    fun read(): String? {
        check(owner.revision.value.verified)
        return readStored()
    }

    private fun readStored(): String? {
        val stream = try { file.openRead() } catch (missing: FileNotFoundException) {
            if (atomicFileExists(file.baseFile)) throw missing
            return null
        }
        return DataInputStream(stream).use { input ->
            check(input.readInt() == 1)
            val model = input.readUTF()
            check(validCloudAssistantModel(model) && input.read() == -1)
            model
        }
    }

    /** Called under SharedStorageLock. A stale picker cannot undo another window's choice. */
    fun write(model: String?, expectedRevision: CloudAssistantModelRevision = owner.revision.value) {
        require(model == null || validCloudAssistantModel(model))
        owner.change(expectedRevision) { replace(model) }
    }

    private fun replace(model: String?) {
        if (model == null) {
            file.delete()
            check(!atomicFileExists(file.baseFile))
            return
        }
        val stream = file.startWrite()
        try {
            DataOutputStream(stream).apply { writeInt(1); writeUTF(model); flush() }
            file.finishWrite(stream)
        } catch (error: Exception) {
            file.failWrite(stream)
            throw error
        }
        check(readStored() == model)
    }
}

/** Mirrors valid_cloud_assistant_model_route in harw-protocol. Only the first slash separates
 * provider and model. All allowed characters are ASCII, so lengths here are also byte lengths. */
internal fun validCloudAssistantModel(model: String): Boolean {
    val separator = model.indexOf('/')
    if (model.length > 384 || separator !in 1..128 || separator == model.lastIndex) return false
    return model.take(separator).all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it in "-_." } &&
        model.drop(separator + 1).all { it in '!'..'~' && it != ',' }
}

/** Recheck the exact route for restored selections and queued messages, even after a refresh. */
internal fun cloudModelConfirmed(model: String?, models: List<String>?, supported: Boolean): Boolean =
    model == null || (supported && validCloudAssistantModel(model) && models?.count { it == model } == 1)

internal fun cloudModelOptions(models: List<String>): List<String> {
    val occurrences = models.groupingBy { it }.eachCount()
    return models.filter { validCloudAssistantModel(it) && occurrences[it] == 1 }
}

/** A missing catalog is still loading or needs a refresh. It cannot revoke a choice. */
internal fun cloudModelMissing(model: String?, models: List<String>?, supported: Boolean): Boolean =
    model != null && (!supported || !validCloudAssistantModel(model) ||
        (models != null && !cloudModelConfirmed(model, models, supported)))
