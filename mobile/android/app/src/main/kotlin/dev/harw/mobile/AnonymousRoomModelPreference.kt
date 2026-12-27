package dev.harw.mobile

import android.content.Context
import android.util.AtomicFile
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.FileNotFoundException

internal val anonymousRoomModelLock = Any()

/** Only an opaque local model ID is kept outside the vault, bound to its reset epoch. */
internal class AnonymousRoomModelPreference(private val context: Context, private val profile: LocalUiaProfile) {
    private val file = AtomicFile(context.noBackupFilesDir.resolve("private-room-model-${profile.key}"))

    fun read(): String? = synchronized(anonymousRoomModelLock) {
        val stream = try { file.openRead() } catch (missing: FileNotFoundException) {
            if (atomicFileExists(file.baseFile)) throw missing
            return@synchronized null
        }
        DataInputStream(stream).use { input ->
            check(input.readInt() == 1)
            val epoch = input.readLong()
            val id = input.readUTF()
            check(input.read() == -1 && validAnonymousModelId(id))
            if (epoch == LocalUiaVaultReset.epoch(context, profile.key)) id else null
        }
    }

    fun write(
        id: String?,
        epoch: Long = LocalUiaVaultReset.epoch(context, profile.key),
        expectedRevision: Long = localUiaModelRevision.value,
    ) = synchronized(anonymousRoomModelLock) {
        check(epoch == LocalUiaVaultReset.epoch(context, profile.key))
        check(expectedRevision == localUiaModelRevision.value)
        require(id == null || validAnonymousModelId(id))
        try {
            replace(id, epoch)
        } finally {
            notifyRoomModelChange()
        }
    }

    private fun replace(id: String?, epoch: Long) {
        if (id == null) {
            erase()
            return
        }
        val stream = file.startWrite()
        try {
            DataOutputStream(stream).apply {
                writeInt(1)
                writeLong(epoch)
                writeUTF(id)
                flush()
            }
            file.finishWrite(stream)
        } catch (error: Exception) {
            file.failWrite(stream)
            throw error
        }
        check(read() == id)
    }

    fun erase() = synchronized(anonymousRoomModelLock) {
        file.delete()
        check(!atomicFileExists(file.baseFile))
    }
}

internal fun validAnonymousModelId(id: String): Boolean =
    id.isNotEmpty() && id.length <= 256 && id.all { it.isLetterOrDigit() || it == '-' || it == '_' || it == '.' }
