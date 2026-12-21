package dev.harw.mobile

import java.util.UUID
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileSessionState

/** Only a random, one-use token is visible to Android. The process owning the
 * authenticated observation owns the destination and withdraws it with the event. */
internal class AlertNavigation<K : Any, D : Any>(private val authority: String, private val capacity: Int) {
    private val posted = LinkedHashMap<K, Pair<String, D>>()

    @Synchronized
    fun issue(key: K, destination: D): String {
        val link = "harw-alert://$authority/" + UUID.randomUUID().toString()
        posted.remove(key)
        posted[key] = link to destination
        if (posted.size > capacity) posted.remove(posted.keys.first())
        return link
    }

    @Synchronized
    fun consume(link: String?): D? {
        if (link == null || link.length > 128) return null
        val match = posted.entries.firstOrNull { it.value.first == link } ?: return null
        return posted.remove(match.key)?.second
    }

    @Synchronized
    fun owns(key: K, destination: D): Boolean = posted[key]?.second == destination

    @Synchronized
    fun withdraw(key: K) { posted.remove(key) }
}

internal data class SessionAlertVisit(
    val target: SessionAlertTarget,
    val generation: Long,
    val updatedAt: String,
) {
    fun current(directory: SessionAlertDirectory?): Boolean = directory != null && directory.generation == generation &&
        directory.visit(target) == this

    fun replacement(directory: SessionAlertDirectory): SessionAlertVisit? =
        if (target.kind == SessionAlertKind.Approval && generation == directory.generation) {
            directory.visit(target)?.takeUnless { it == this }
        } else null
}

internal fun SessionAlertDirectory.visit(target: SessionAlertTarget): SessionAlertVisit? {
    if (scope != target.id.scope) return null
    val session = sessions.singleOrNull { it.sessionId == target.id.sessionId } ?: return null
    val expected = when (target.kind) {
        SessionAlertKind.Approval -> MobileSessionState.WAITING_FOR_APPROVAL
        SessionAlertKind.TurnEnd -> MobileSessionState.IDLE
    }
    if (session.state != expected) return null
    return SessionAlertVisit(target, generation, session.updatedAt)
}

internal val sessionAlertLinks = AlertNavigation<SessionAlertTarget, SessionAlertVisit>("session", 256)
internal val dodAlertLinks = AlertNavigation<Pair<DodAlertScope, Int>, DodRoute>("dod", 16)

/** Event details never leave process memory. A fresh authenticated read is mandatory
 * after unlock before any linked finding, question or enforcement result is shown. */
internal sealed interface DodAlertDestination {
    val section: DodSection
    fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean

    data class Question(val ticket: MobileDodTicket) : DodAlertDestination {
        override val section = DodSection.Inbox
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean {
            val inbox = snapshot.inbox ?: return false
            return snapshot.source == "system" && inbox.sourceCurrent && inbox.ownerEpoch == ticket.ownerEpoch &&
                inbox.questions.singleOrNull { it.ticket == ticket }?.let { it.expiresUnix > inbox.asOfUnix } == true
        }
    }

    data class Finding(val cursor: MobileDodCursor, val digest: String?, val after: MobileDodCursor?) : DodAlertDestination {
        override val section = DodSection.Findings
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean {
            val page = snapshot.feed ?: return false
            return snapshot.source == "system" && !page.gap && page.rows.singleOrNull {
                it.instance == cursor.instance && it.sequence == cursor.sequence && it.recordDigest == digest
            } != null
        }
    }

    data class Enforcement(val row: MobileDodDefenseAuditRow) : DodAlertDestination {
        override val section = DodSection.Decisions
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean =
            snapshot.source == "system" && audit.history?.rows?.singleOrNull { it == row } != null
    }

    data class Dispatch(val epoch: String?) : DodAlertDestination {
        override val section = DodSection.Decisions
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean =
            epoch == null || snapshot.inbox?.ownerEpoch == epoch
    }

    data object Coverage : DodAlertDestination {
        override val section = DodSection.Sensors
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView) = true
    }
}
