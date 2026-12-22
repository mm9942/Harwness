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
 * ambiguous write never infers consent from the next inspection.
 *
 * A [standing] consent has no end. [authority], [revision] and [expires] then
 * only name the last known registration, which the app and the node renew. */
internal data class DodWakeGrant(
    val scopeKey: String,
    val authority: String,
    val revision: ULong,
    val issued: Long,
    val expires: Long,
    val standing: Boolean = false,
) {
    init {
        require(LocalDigest.matches(scopeKey) && OpaqueHex.matches(authority))
        require(issued > 0 && expires > issued && (standing || expires - issued <= MaxWakeSeconds))
    }

    fun current(now: Long) = standing || now in issued until expires

    /** The node still holds this standing consent, perhaps under a registration that needs a renewal. */
    fun held(key: String, remote: MobileDodWakeState) =
        standing && scopeKey == key && remote.standing && remote.expiresUnix != null

    fun matches(key: String, remote: MobileDodWakeState, now: Long) =
        scopeKey == key && remote.authority == authority && revision == remote.revision &&
            if (standing) held(key, remote) else remote.expiresUnix == expires && current(now)

    /** A silent renewal changes the registration, never the consent. */
    fun sameConsent(other: DodWakeGrant?) =
        if (standing) other?.standing == true && other.scopeKey == scopeKey && other.issued == issued
        else this == other

    /** How long a shown reminder may stay. */
    fun noticeMillis(now: Long) = (if (standing) MaxWakeSeconds else expires - now) * 1000L

    companion object {
        fun accepted(
            key: String, offer: MobileDodWakeState, result: MobileDodWakeState, now: Long,
            previous: DodWakeGrant? = null, standing: Boolean = false,
        ): DodWakeGrant? {
            val end = result.expiresUnix ?: return null
            if (standing && !offer.standing) return null
            if (previous?.standing == true) {
                if (!standing || !previous.held(key, offer)) return null
            } else if (previous != null && (!previous.matches(key, offer, now) || end != previous.expires)) return null
            if (!OpaqueHex.matches(offer.authority) || result.authority != offer.authority ||
                offer.revision == ULong.MAX_VALUE || result.revision != offer.revision + 1uL ||
                now <= 0 || end <= now || end - now > MaxWakeSeconds
            ) return null
            // Only a corrected clock can lie before the start of a consent.
            val issued = minOf(previous?.issued ?: now, now)
            return DodWakeGrant(key, result.authority, result.revision, issued, end, standing)
        }
    }
}

/** Encrypted, single selected enrollment. Replay state survives process death.
 * No token, provider hint, host name, finding, question or deep link is saved.
 *
 * A [withdrawn] row is no consent. It only remembers that the node has not yet
 * confirmed the end of a standing registration. */
internal data class DodWakeConsent(
    val grant: DodWakeGrant,
    val rotate: Boolean = false,
    val lastPost: Long = 0,
    val seen: List<String> = emptyList(),
    val notice: UUID? = null,
    val withdrawn: Boolean = false,
) {
    init {
        require(seen.size <= MaxHints && seen.all(LocalDigest::matches) && seen.distinct().size == seen.size)
        require(if (seen.isEmpty()) lastPost == 0L && notice == null else lastPost > 0 && grant.current(lastPost))
        require(!rotate || notice == null)
        require(!withdrawn || (grant.standing && notice == null))
    }

    fun receive(hint: String, now: Long): DodWakeConsent? {
        // A last reminder in the future comes from a corrected clock and blocks nothing.
        if (withdrawn || rotate || !grant.current(now) || !OpaqueHex.matches(hint) ||
            (lastPost != 0L && now - lastPost in 0L until 60L)
        ) return null
        val digest = Base64.getUrlEncoder().withoutPadding().encodeToString(
            MessageDigest.getInstance("SHA-256").digest(hint.encodeToByteArray()),
        )
        if (digest in seen) return null
        return copy(lastPost = now, seen = (seen + digest).takeLast(MaxHints), notice = UUID.randomUUID())
    }

    fun consume(link: String?, now: Long): DodWakeConsent? {
        if (withdrawn || rotate || notice == null || !grant.current(now) || link != dodWakeLink(notice)) return null
        return copy(notice = null)
    }

    fun encode(): ByteArray {
        val buffer = ByteArrayOutputStream()
        DataOutputStream(buffer).use {
            // A consent with an end keeps the layout of older versions of the app.
            it.writeInt(if (grant.standing) 2 else 1)
            it.writeUTF(grant.scopeKey)
            it.writeUTF(grant.authority)
            it.writeLong(grant.revision.toLong())
            it.writeLong(grant.issued)
            it.writeLong(grant.expires)
            if (grant.standing) {
                it.writeBoolean(true)
                it.writeBoolean(withdrawn)
            }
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
                fun flag() = input.readUnsignedByte().also { require(it in 0..1) } == 1
                val version = input.readInt().also { require(it in 1..2) }
                val scopeKey = input.readUTF()
                val authority = input.readUTF()
                val revision = input.readLong().toULong()
                val issued = input.readLong()
                val expires = input.readLong()
                val standing = version == 2
                if (standing) require(flag())
                val withdrawn = standing && flag()
                val grant = DodWakeGrant(scopeKey, authority, revision, issued, expires, standing)
                val rotate = flag()
                val last = input.readLong()
                val count = input.readInt().also { require(it in 0..MaxHints) }
                val seen = List(count) { input.readUTF() }
                val notice = input.readUTF().takeIf(String::isNotEmpty)?.let { UUID.fromString(it) }
                require(input.read() == -1)
                DodWakeConsent(grant, rotate, last, seen, notice, withdrawn)
            }
        }
    }
}

internal fun dodWakeLink(id: UUID) = "harw-alert://dod-wake/$id"
