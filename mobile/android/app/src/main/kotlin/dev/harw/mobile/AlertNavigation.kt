package dev.harw.mobile

import java.util.UUID
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodSensor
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
            return snapshot.currentHealth(0L) && inbox.sourceCurrent && !inbox.questionGap &&
                inbox.ownerEpoch == ticket.ownerEpoch && inbox.questions.singleOrNull {
                    it.ticket.revision == ticket.revision
                }?.let { it.ticket == ticket && it.expiresUnix > maxOf(snapshot.asOfUnix, inbox.asOfUnix) } == true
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

    data class Dispatch(val epoch: String?, val row: MobileDodDispatchEvent? = null) : DodAlertDestination {
        override val section = DodSection.Decisions
        val after: MobileDodJournalCursor?
            get() = if (epoch != null && row != null && row.sequence > 0uL) {
                MobileDodJournalCursor(epoch, row.sequence - 1uL)
            } else null

        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean {
            val inbox = snapshot.inbox
            if (snapshot.source != "system" || (epoch != null && inbox?.ownerEpoch != epoch)) return false
            if (row == null) return true // Source loss or a gap has no specific journal event.
            if (after == null || inbox?.sourceCurrent != true) return false
            val journal = inbox.journal ?: return false
            return !journal.gap && journal.headSequence >= row.sequence &&
                journal.rows.firstOrNull() == row && journal.rows.count { it.sequence == row.sequence } == 1
        }
    }

    data class Coverage(val target: DodCoverageTarget? = null) : DodAlertDestination {
        val sensorId: String? get() = (target as? DodCoverageTarget.Sensor)?.id
        override val section = if (target is DodCoverageTarget.Gap) DodSection.Findings else DodSection.Sensors
        override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean =
            snapshot.source == "system" && (target == null || target.current(snapshot))
    }
}

/** The observer only supplies a specific destination for an unambiguous event.
 * The ordinary authenticated query reloads the relevant section otherwise. */
internal fun dodDispatchDestination(
    inbox: MobileDodInbox?, notices: Set<DodJournalNotice>, sourceLost: Boolean,
): DodAlertDestination.Dispatch {
    val reload = DodAlertDestination.Dispatch(inbox?.ownerEpoch)
    if (sourceLost || inbox?.sourceCurrent != true || inbox.ownerEpoch.isBlank()) return reload
    val journal = inbox.journal?.takeUnless { it.gap } ?: return reload
    val kind = when (notices.singleOrNull()) {
        DodJournalNotice.Starved -> "starved"
        DodJournalNotice.SourceGap -> "source-gap"
        else -> return reload
    }
    val row = journal.rows.singleOrNull { it.kind == kind } ?: return reload
    if (row.sequence == 0uL || row.sequence > journal.headSequence) return reload
    return DodAlertDestination.Dispatch(inbox.ownerEpoch, row.copy())
}

internal sealed interface DodCoverageTarget {
    fun current(snapshot: MobileDodSnapshot): Boolean

    data class Sensor(val written: Long, val id: String, val row: MobileDodSensor?) : DodCoverageTarget {
        override fun current(snapshot: MobileDodSnapshot) =
            snapshot.healthWrittenUnix == written && snapshot.singleCoverageSensor() == this
    }

    data class Drops(val written: Long, val count: ULong) : DodCoverageTarget {
        override fun current(snapshot: MobileDodSnapshot) = snapshot.currentHealth(0L) &&
            snapshot.healthWrittenUnix == written && snapshot.probes?.dropped == count
    }

    data class Gap(val after: MobileDodCursor, val next: MobileDodCursor?) : DodCoverageTarget {
        override fun current(snapshot: MobileDodSnapshot) =
            snapshot.feed?.let { it.gap && it.next == next } == true
    }
}

private fun MobileDodSnapshot.singleCoverageSensor(): DodCoverageTarget.Sensor? {
    val written = healthWrittenUnix ?: return null
    if (!currentHealth(0L)) return null
    val inventory = dodSensorInventory(source, health, healthStale, sensorsTruncated, expectedSensors, sensors)
        ?: return null
    val degraded = sensors.filter {
        it.state != "not_present" && (it.state != "bound" || it.readings == null || it.errors == null)
    }
    if (inventory.missing.size + degraded.size != 1) return null
    val row = degraded.singleOrNull()
    val id = row?.id ?: inventory.missing.single()
    return if (id.isBlank()) null else DodCoverageTarget.Sensor(written, id, row?.copy())
}

internal fun dodCoverageDestination(
    snapshot: MobileDodSnapshot?, after: MobileDodCursor?, oldDrops: ULong?,
): DodAlertDestination.Coverage {
    val reload = DodAlertDestination.Coverage()
    if (snapshot?.source != "system") return reload
    val page = snapshot.feed
    if (page?.gap == true) {
        if (after == null) return reload
        return DodAlertDestination.Coverage(DodCoverageTarget.Gap(after.copy(), page.next?.copy()))
    }
    val written = snapshot.healthWrittenUnix ?: return reload
    if (!snapshot.currentHealth(0L)) return reload
    val drops = snapshot.probes?.dropped
    if (oldDrops != null && drops != null && drops > oldDrops) {
        return DodAlertDestination.Coverage(DodCoverageTarget.Drops(written, drops))
    }
    if (snapshot.findingsState != "readable" && !snapshot.verifiedEmpty) return reload
    return DodAlertDestination.Coverage(snapshot.singleCoverageSensor())
}

/** Recheck the new read including time spent waiting for the authenticated response.
 * The journal carries no ticket revision and cannot itself authorize a question. */
internal fun DodAlertDestination.availableAt(
    snapshot: MobileDodSnapshot, audit: DodDefenseAuditView, elapsed: Long,
): Boolean {
    if (elapsed !in 0L..30_000L || !available(snapshot, audit)) return false
    if (this is DodAlertDestination.Coverage) {
        return target == null || target is DodCoverageTarget.Gap || snapshot.currentHealth(elapsed)
    }
    val ticket = (this as? DodAlertDestination.Question)?.ticket
    if (ticket == null && this !is DodPendingPage && (this as? DodAlertDestination.Dispatch)?.row == null) {
        return true
    }
    val inbox = snapshot.inbox ?: return false
    val observed = maxOf(snapshot.asOfUnix, inbox.asOfUnix)
    val sampled = minOf(snapshot.asOfUnix, inbox.asOfUnix)
    if (this is DodAlertDestination.Dispatch) return dodSampleRemaining(observed, sampled, elapsed) > 0L
    return snapshot.currentHealth(elapsed) && inbox.questions.all {
        (ticket != null && it.ticket != ticket) ||
            dodSampleRemaining(observed, sampled, elapsed, plannedEnd = it.expiresUnix) > 0L
    }
}
