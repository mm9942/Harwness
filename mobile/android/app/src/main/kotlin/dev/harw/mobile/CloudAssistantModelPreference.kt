package dev.harw.mobile

import android.content.Context
import android.util.AtomicFile
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.FileNotFoundException

/** A preference belongs to one saved profile, server identity and enrolled device. */
internal data class CloudAssistantModelOwner(
    val profileId: String, val serverId: String, val serverKey: String, val deviceId: String,
) {
    init { require(listOf(profileId, serverId, serverKey, deviceId).all { it.isNotBlank() }) }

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

/** Stores only the explicitly selected model identifier, never messages or credentials. */
internal class CloudAssistantModelPreference(context: Context, owner: CloudAssistantModelOwner) {
    private val file = AtomicFile(context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}"))

    fun read(): String? {
        val stream = try { file.openRead() } catch (_: FileNotFoundException) { return null }
        return DataInputStream(stream).use { input ->
            check(input.readInt() == 1)
            val model = input.readUTF()
            check(validCloudAssistantModel(model) && input.read() == -1)
            model
        }
    }

    fun write(model: String?) {
        if (model == null) {
            file.delete()
            check(!file.baseFile.exists())
            return
        }
        require(validCloudAssistantModel(model))
        val stream = file.startWrite()
        try {
            DataOutputStream(stream).apply { writeInt(1); writeUTF(model); flush() }
            file.finishWrite(stream)
        } catch (error: Exception) {
            file.failWrite(stream)
            throw error
        }
    }
}

internal fun validCloudAssistantModel(model: String): Boolean =
    model.isNotBlank() && model.toByteArray(Charsets.UTF_8).size <= 4096 && model.none { it.isISOControl() }

/** A missing catalog is still loading or needs a refresh. It cannot revoke a choice. */
internal fun cloudModelMissing(model: String?, models: List<String>?, supported: Boolean): Boolean =
    model != null && (!supported || models?.contains(model) == false)
