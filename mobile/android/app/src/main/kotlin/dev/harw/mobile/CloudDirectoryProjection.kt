package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

internal val CloudDirectoryRetentionChoices = listOf(0, 15, 60, 360, 1440)
internal const val CloudDirectoryDefaultMinutes = 60
internal const val CloudDirectoryMaxRows = 100

/** Same-boot monotonic freshness plus wall time. A reboot or clock rollback never extends retention. */
internal data class CloudDirectoryStamp(val boot: Long, val elapsedMs: Long, val wallMs: Long) {
    fun isFreshAt(now: CloudDirectoryStamp, retentionMinutes: Int): Boolean {
        if (retentionMinutes !in CloudDirectoryRetentionChoices || retentionMinutes == 0 ||
            boot < 0 || boot != now.boot || elapsedMs < 0 || wallMs <= 0 ||
            now.elapsedMs < elapsedMs || now.wallMs < wallMs
        ) return false
        val limit = retentionMinutes * 60_000L
        return now.elapsedMs - elapsedMs < limit && now.wallMs - wallMs < limit
    }
}

/** Deliberately NOT a MobileSessionRow: this DTO carries no session ID, cursor, or grant. */
internal data class CloudDirectoryLabel(val title: String, val detail: String = "") {
    init {
        require(title.length <= 192 && detail.length <= 96)
        require(title.none(Char::isISOControl) && detail.none(Char::isISOControl))
    }
    companion object {
        fun display(title: String, detail: String = "") = CloudDirectoryLabel(
            title.filterNot(Char::isISOControl).take(192), detail.filterNot(Char::isISOControl).take(96),
        )
    }
}

internal enum class CloudDirectorySection { Sessions, Projects }
internal data class CloudDirectorySlice(
    val observed: CloudDirectoryStamp,
    val complete: Boolean,
    val rows: List<CloudDirectoryLabel>,
    // Capture policy limits later reads. Extending the setting never revives old ciphertext.
    val retentionMinutes: Int = CloudDirectoryDefaultMinutes,
) {
    init { require(rows.size <= CloudDirectoryMaxRows && retentionMinutes in CloudDirectoryRetentionChoices && retentionMinutes > 0) }
    fun isFreshAt(now: CloudDirectoryStamp, currentRetention: Int): Boolean =
        currentRetention in CloudDirectoryRetentionChoices && observed.isFreshAt(now, minOf(retentionMinutes, currentRetention))
}

/** Independent last-good timestamps: replacing one section never refreshes the other. */
internal data class CloudDirectoryProjection(
    val scope: String,
    val sessions: CloudDirectorySlice? = null,
    val projects: CloudDirectorySlice? = null,
) {
    init { require(scope.length == 64 && scope.all { it in '0'..'9' || it in 'a'..'f' }) }
    fun visibleAt(now: CloudDirectoryStamp, retentionMinutes: Int): CloudDirectoryProjection? = copy(
        sessions = sessions?.takeIf { it.isFreshAt(now, retentionMinutes) },
        projects = projects?.takeIf { it.isFreshAt(now, retentionMinutes) },
    ).takeIf { it.sessions != null || it.projects != null }
    fun replace(section: CloudDirectorySection, slice: CloudDirectorySlice): CloudDirectoryProjection = when (section) {
        CloudDirectorySection.Sessions -> copy(sessions = slice)
        CloudDirectorySection.Projects -> copy(projects = slice)
    }
}

/** Bounded authenticated envelope. The key is supplied by the isolated Android cache key owner. */
internal object CloudDirectoryEnvelope {
    private const val Version: Byte = 2
    private const val IvBytes = 12
    private const val TagBytes = 16
    const val MaxBytes = 256 * 1024
    private fun aad(scope: String) = "harw/android/cloud-directory/v1\n$scope".encodeToByteArray()

    fun seal(value: CloudDirectoryProjection, key: SecretKey): ByteArray {
        val plain = ByteArrayOutputStream().use { buffer ->
            DataOutputStream(buffer).use { out ->
                out.writeUTF(value.scope)
                writeSlice(out, value.sessions)
                writeSlice(out, value.projects)
            }
            buffer.toByteArray()
        }
        try {
            require(plain.size <= MaxBytes - 1 - IvBytes - TagBytes)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, key)
            require(cipher.iv.size == IvBytes)
            cipher.updateAAD(aad(value.scope))
            return byteArrayOf(Version) + cipher.iv + cipher.doFinal(plain)
        } finally { plain.fill(0) }
    }

    fun open(bytes: ByteArray, expectedScope: String, key: SecretKey): CloudDirectoryProjection {
        require(bytes.size in (1 + IvBytes + TagBytes + 1)..MaxBytes && bytes[0] == Version)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, IvBytes))
        cipher.updateAAD(aad(expectedScope))
        val plain = cipher.doFinal(bytes, 1 + IvBytes, bytes.size - 1 - IvBytes)
        try {
            return DataInputStream(ByteArrayInputStream(plain)).use { input ->
                val scope = input.readUTF()
                require(scope == expectedScope)
                val value = CloudDirectoryProjection(scope, readSlice(input), readSlice(input))
                require(input.read() == -1)
                value
            }
        } finally { plain.fill(0) }
    }

    private fun writeSlice(out: DataOutputStream, slice: CloudDirectorySlice?) {
        out.writeBoolean(slice != null)
        if (slice == null) return
        out.writeLong(slice.observed.boot)
        out.writeLong(slice.observed.elapsedMs)
        out.writeLong(slice.observed.wallMs)
        out.writeBoolean(slice.complete)
        out.writeInt(slice.retentionMinutes)
        out.writeInt(slice.rows.size)
        for (row in slice.rows) { out.writeUTF(row.title); out.writeUTF(row.detail) }
    }

    private fun readSlice(input: DataInputStream): CloudDirectorySlice? {
        if (!input.readBoolean()) return null
        val stamp = CloudDirectoryStamp(input.readLong(), input.readLong(), input.readLong())
        val complete = input.readBoolean()
        val lifetime = input.readInt()
        val count = input.readInt()
        require(count in 0..CloudDirectoryMaxRows)
        return CloudDirectorySlice(stamp, complete, List(count) { CloudDirectoryLabel(input.readUTF(), input.readUTF()) }, lifetime)
    }
}
