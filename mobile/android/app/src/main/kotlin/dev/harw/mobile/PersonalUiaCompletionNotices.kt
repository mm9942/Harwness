package dev.harw.mobile

import java.security.MessageDigest
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityState
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus

private const val DigestLength = 64
private const val EntryLength = DigestLength * 2
private const val MaxEntries = 64
internal const val MaxPersonalUiaNoticeBytes = EntryLength * MaxEntries

private fun String.isDigest() = length == DigestLength && all { it in '0'..'9' || it in 'a'..'f' }

/** Never synthesize a local notice from a status label or an unverified completion. */
internal fun MobilePersonalUiaActivityStatus.completionNotice(): String? = completionNoticeId?.takeIf {
    kind == MobilePersonalUiaActivityKind.INTENT_CYCLE && state == MobilePersonalUiaActivityState.COMPLETED &&
        requiresOwnerAcceptance && (verifiedCriteria ?: 0u) in 1u..32u && workDriver == null && it.isDigest()
}

/** Encrypted by DeviceStore. Only profile digests and opaque device-bound event digests are retained. */
internal class PersonalUiaCompletionNotices private constructor(private val entries: List<String>) {
    fun contains(profileId: String, event: String): Boolean = entry(profileId, event) in entries

    fun acknowledge(profileId: String, event: String): PersonalUiaCompletionNotices {
        val key = entry(profileId, event)
        if (key in entries) return this
        return PersonalUiaCompletionNotices((entries + key).takeLast(MaxEntries))
    }

    fun retaining(catalog: SessionProfileCatalog): PersonalUiaCompletionNotices {
        val retained = catalog.rows.map { profileDigest(it.id) }.toSet()
        return PersonalUiaCompletionNotices(entries.filter { it.take(DigestLength) in retained })
    }

    fun encode(): ByteArray? = if (entries.isEmpty()) null else entries.joinToString("").encodeToByteArray()

    private fun entry(profileId: String, event: String): String {
        require(event.isDigest())
        return profileDigest(profileId) + event
    }

    private fun profileDigest(profileId: String): String {
        require(profileId.length in 1..64)
        return MessageDigest.getInstance("SHA-256")
            .digest(profileId.encodeToByteArray())
            .joinToString("") { (it.toInt() and 255).toString(16).padStart(2, '0') }
    }

    companion object {
        fun decode(bytes: ByteArray?): PersonalUiaCompletionNotices {
            if (bytes == null) return PersonalUiaCompletionNotices(emptyList())
            require(bytes.size in EntryLength..MaxPersonalUiaNoticeBytes && bytes.size % EntryLength == 0)
            val entries = bytes.decodeToString(throwOnInvalidSequence = true).chunked(EntryLength)
            require(entries.distinct().size == entries.size && entries.all {
                it.take(DigestLength).isDigest() && it.drop(DigestLength).isDigest()
            })
            return PersonalUiaCompletionNotices(entries)
        }
    }
}
