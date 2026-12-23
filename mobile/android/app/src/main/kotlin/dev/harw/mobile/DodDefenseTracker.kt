package dev.harw.mobile

import java.security.MessageDigest
import java.util.Base64
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow

/** A bounded baseline of observation digests. Audit text, locators, verdicts,
 * decisions and record identifiers are never written to the phone. */
internal data class DodDefenseCheckpoint(val written: Long, val seen: Set<String>) {
    init {
        require(written >= 0L && seen.size <= MaxDefenseRows && seen.all { Digest.matches(it) })
    }

    companion object {
        const val MaxDefenseRows = 32
        private val Digest = Regex("[A-Za-z0-9_-]{43}")
    }
}

private fun MobileDodDefenseAuditRow.observationKey(): String {
    val binding = "harw:dod-audit:v1\u0000$recordDigest\u0000$issuedUnix\u0000${action.name}\u0000${outcome.name}"
    return Base64.getUrlEncoder().withoutPadding().encodeToString(
        MessageDigest.getInstance("SHA-256").digest(binding.encodeToByteArray()),
    )
}

/** A decision is history, independent of both a finding and the current kernel state.
 * A later, resolved outcome on the same record is a new observation. */
internal class DodDefenseTracker(resume: DodDefenseCheckpoint? = null) {
    var checkpoint = resume
        private set
    var active: MobileDodDefenseAuditRow? = null
        private set

    fun update(verified: MobileDodDefenseAudit?): MobileDodDefenseAuditRow? {
        val prior = checkpoint
        if (verified == null || verified.writtenUnix < 0 ||
            verified.rows.size > DodDefenseCheckpoint.MaxDefenseRows ||
            (prior != null && verified.writtenUnix < prior.written)
        ) {
            active = null
            return null
        }
        val rows = verified.rows.associateBy { it.observationKey() }
        if (rows.size != verified.rows.size) {
            active = null
            return null
        }
        val fresh = if (prior == null) null else rows.entries.firstOrNull { it.key !in prior.seen }?.value
        checkpoint = DodDefenseCheckpoint(verified.writtenUnix, rows.keys.toSet())
        active = fresh ?: active?.takeIf { it in verified.rows }
        return fresh
    }
}
