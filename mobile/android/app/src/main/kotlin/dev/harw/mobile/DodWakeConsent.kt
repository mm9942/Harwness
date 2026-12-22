package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.security.MessageDigest
import java.util.Base64
import java.util.UUID
import uniffi.harw_mobile_ffi.MobileDodWakeState

internal const val MaxDodWakeBytes = 4096
private const val MaxWakeSeconds = 24 * 60 * 60L
private const val MaxHints = 64
private val OpaqueHex = Regex("[0-9a-f]{64}")
private val LocalDigest = Regex("[a-zA-Z0-9_-]{43}")
private val TokenFormat = Regex("[A-Za-z0-9._:-]{32,4096}")

internal fun validDodWakeToken(token: String) = TokenFormat.matches(token)

/** The provider has no authority to name a destination, node or event. */
internal fun dodWakeHint(
    data: Map<String, String>, from: String?, sender: String?, hasNotification: Boolean,
): String? {
    if (hasNotification || from.isNullOrEmpty() || from != sender || from.any { it !in '0'..'9' }) return null
    if (data.size != 3 || data["version"] != "1" || data["type"] != "dod_wake") return null
    return data["hint"]?.takeIf(OpaqueHex::matches)
}

internal fun dodWakeNow() = System.currentTimeMillis() / 1000L

/** Only an exact positive response can establish or rotate a lease. An
 * ambiguous write never infers consent from the next inspection. */
internal data class DodWakeGrant(
    val scopeKey: String,
    val authority: String,
    val revision: ULong,
    val issued: Long,
    val expires: Long,
) {
    init {
        require(LocalDigest.matches(scopeKey) && OpaqueHex.matches(authority))
        require(issued > 0 && expires > issued && expires - issued <= MaxWakeSeconds)
    }

    fun current(now: Long) = now in issued until expires

    fun matches(key: String, remote: MobileDodWakeState, now: Long) =
        scopeKey == key && remote.authority == authority && revision == remote.revision &&
            remote.expiresUnix == expires && current(now)

    companion object {
        fun accepted(
            key: String, offer: MobileDodWakeState, result: MobileDodWakeState, now: Long,
            previous: DodWakeGrant? = null,
        ): DodWakeGrant? {
            val end = result.expiresUnix ?: return null
            if (previous != null && !previous.matches(key, offer, now)) return null
            if (!OpaqueHex.matches(offer.authority) || result.authority != offer.authority ||
                offer.revision == ULong.MAX_VALUE || result.revision != offer.revision + 1uL ||
                now <= 0 || end <= now || end - now > MaxWakeSeconds ||
                (previous != null && end != previous.expires)
            ) return null
            return DodWakeGrant(key, result.authority, result.revision, previous?.issued ?: now, end)
        }
    }
}

/** Encrypted, single selected enrollment. Replay state survives process death.
 * No token, provider hint, host name, finding, question or deep link is saved. */
internal data class DodWakeConsent(
    val grant: DodWakeGrant,
    val rotate: Boolean = false,
    val lastPost: Long = 0,
    val seen: List<String> = emptyList(),
    val notice: UUID? = null,
) {
    init {
        require(seen.size <= MaxHints && seen.all(LocalDigest::matches) && seen.distinct().size == seen.size)
        require(if (seen.isEmpty()) lastPost == 0L && notice == null else grant.current(lastPost))
        require(!rotate || notice == null)
    }

    fun receive(hint: String, now: Long): DodWakeConsent? {
        if (rotate || !grant.current(now) || !OpaqueHex.matches(hint) ||
            (lastPost != 0L && now - lastPost < 60L)
        ) return null
        val digest = Base64.getUrlEncoder().withoutPadding().encodeToString(
            MessageDigest.getInstance("SHA-256").digest(hint.encodeToByteArray()),
        )
        if (digest in seen) return null
        return copy(lastPost = now, seen = (seen + digest).takeLast(MaxHints), notice = UUID.randomUUID())
    }

    fun consume(link: String?, now: Long): DodWakeConsent? {
        if (rotate || notice == null || !grant.current(now) || link != dodWakeLink(notice)) return null
        return copy(notice = null)
    }

    fun encode(): ByteArray {
        val buffer = ByteArrayOutputStream()
        DataOutputStream(buffer).use {
            it.writeInt(1)
            it.writeUTF(grant.scopeKey)
            it.writeUTF(grant.authority)
            it.writeLong(grant.revision.toLong())
            it.writeLong(grant.issued)
            it.writeLong(grant.expires)
            it.writeBoolean(rotate)
            it.writeLong(lastPost)
            it.writeInt(seen.size)
            seen.forEach(it::writeUTF)
            it.writeUTF(notice?.toString().orEmpty())
        }
        return buffer.toByteArray().also { require(it.size <= MaxDodWakeBytes) }
    }

    companion object {
        fun decode(bytes: ByteArray): DodWakeConsent {
            require(bytes.size <= MaxDodWakeBytes)
            return DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                require(input.readInt() == 1)
                val grant = DodWakeGrant(input.readUTF(), input.readUTF(), input.readLong().toULong(),
                    input.readLong(), input.readLong())
                val rotate = input.readUnsignedByte().also { require(it in 0..1) } == 1
                val last = input.readLong()
                val count = input.readInt().also { require(it in 0..MaxHints) }
                val seen = List(count) { input.readUTF() }
                val notice = input.readUTF().takeIf(String::isNotEmpty)?.let { UUID.fromString(it) }
                require(input.read() == -1)
                DodWakeConsent(grant, rotate, last, seen, notice)
            }
        }
    }
}

internal fun dodWakeLink(id: UUID) = "harw-alert://dod-wake/$id"
