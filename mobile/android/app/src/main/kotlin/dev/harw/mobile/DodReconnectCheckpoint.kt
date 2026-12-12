package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.security.MessageDigest
import java.util.Base64
import uniffi.harw_mobile_ffi.MobileDodCursor

/** Reconnect identity. The authenticated link/generation still fences every network operation. */
internal data class DodCheckpointScope(val profileId: String, val source: DodSourceScope) {
    fun key(): String {
        val identity = listOf("harw:dod-reconnect:v1", profileId, source.profile, source.device).joinToString("\u0000")
        val digest = MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray())
        return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
    }
}

// An established empty export is different from never observing this source.
internal data class DodFindingCheckpoint(val position: MobileDodCursor?)

internal data class DodReconnectCheckpoint(
    val finding: DodFindingCheckpoint?,
    val journal: DodJournalPosition?,
)

/** Opaque replay positions only. Notification bodies, findings and questions stay off disk. */
internal data class DodNotificationCheckpoints(
    private val byScope: Map<String, DodReconnectCheckpoint> = emptyMap(),
) {
    fun get(scope: DodCheckpointScope): DodReconnectCheckpoint? = byScope[scope.key()]

    fun record(scope: DodCheckpointScope, checkpoint: DodReconnectCheckpoint?): DodNotificationCheckpoints {
        val key = scope.key()
        if (byScope[key] == checkpoint) return this
        val next = LinkedHashMap(byScope)
        next.remove(key)
        if (checkpoint != null) next[key] = checkpoint
        if (next.size > MaxScopes) next.remove(next.keys.first())
        return DodNotificationCheckpoints(next)
    }

    fun encode(): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(Version)
            output.writeInt(byScope.size)
            for ((key, record) in byScope) {
                output.writeUTF(key)
                output.writeBoolean(record.finding != null)
                val finding = record.finding?.position
                if (record.finding != null) {
                    output.writeBoolean(finding != null)
                    if (finding != null) {
                        output.writeUTF(checkedPositionId(finding.instance))
                        output.writeLong(finding.sequence.toLong())
                    }
                }
                output.writeBoolean(record.journal != null)
                record.journal?.let {
                    output.writeUTF(checkedPositionId(it.epoch))
                    output.writeLong(it.sequence.toLong())
                }
            }
        }
        return bytes.toByteArray().also { require(it.size <= MaxDodCheckpointBytes) }
    }

    companion object {
        private const val Version = 1
        private const val MaxScopes = 16
        private val ScopeKey = Regex("[A-Za-z0-9_-]{43}")

        fun decode(bytes: ByteArray): DodNotificationCheckpoints {
            require(bytes.size <= MaxDodCheckpointBytes)
            return DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                require(input.readInt() == Version)
                val count = input.readInt()
                require(count in 0..MaxScopes)
                val records = LinkedHashMap<String, DodReconnectCheckpoint>()
                repeat(count) {
                    val key = input.readUTF()
                    require(ScopeKey.matches(key) && key !in records)
                    val finding = if (input.readBoolean()) {
                        val cursor = if (input.readBoolean()) {
                            MobileDodCursor(checkedPositionId(input.readUTF()), input.readLong().toULong())
                        } else null
                        DodFindingCheckpoint(cursor)
                    } else null
                    val journal = if (input.readBoolean()) {
                        DodJournalPosition(checkedPositionId(input.readUTF()), input.readLong().toULong())
                    } else null
                    require(finding != null || journal != null)
                    records[key] = DodReconnectCheckpoint(finding, journal)
                }
                require(input.read() == -1)
                DodNotificationCheckpoints(records)
            }
        }
    }
}

internal const val MaxDodCheckpointBytes = 16 * 1024

private fun checkedPositionId(value: String): String =
    value.also { require(it.length in 1..128 && it.all { c -> c in '!'..'~' }) }
