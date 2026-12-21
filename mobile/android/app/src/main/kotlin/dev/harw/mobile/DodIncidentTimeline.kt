package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodVerdict

internal sealed class DodTimelineEntry(val at: Long) {
    class Dispatch(val row: MobileDodDispatchEvent) : DodTimelineEntry(row.atUnix)
    class Observation(val row: MobileDodFinding) : DodTimelineEntry(row.observedUnix)
    class Assessment(val row: MobileDodVerdict) : DodTimelineEntry(row.createdUnix)
    class Answer(val row: MobileDodAnswerReceipt) : DodTimelineEntry(row.acceptedUnix)
    class Enforcement(val row: MobileDodDefenseAuditRow) : DodTimelineEntry(row.issuedUnix)
}

/** A page-local timeline. Only explicit incident memberships establish linkage.
 * Require an unambiguous producer record on this same verified page before
 * associating model annotations, answers or historical enforcement outcomes. */
internal fun dodIncidentTimeline(
    snapshot: MobileDodSnapshot, incident: ULong?, verified: MobileDodDefenseAudit?,
): List<DodTimelineEntry> {
    val inbox = snapshot.inbox ?: return emptyList()
    val journal = inbox.journal ?: return emptyList()
    if (incident == null || snapshot.source != "system" || !inbox.sourceCurrent) return emptyList()
    val members = journal.rows.filter { it.incidentId == incident && it.kind == "grouped" }
        .mapNotNull { it.findingId }.toSet()
    val ids = members.filterTo(mutableSetOf()) { id ->
        journal.rows.none { it.findingId == id && it.incidentId != null && it.incidentId != incident }
    }
    val findings = snapshot.findings.takeIf { snapshot.findingsState == "readable" }.orEmpty().filter {
        it.id in ids && it.recordDigest != null && snapshot.findings.count { other -> other.id == it.id } == 1
    }
    val digests = findings.associate { it.id to it.recordDigest }
    return buildList<DodTimelineEntry> {
        journal.rows.filter { it.incidentId == incident || it.incidentId == null && it.findingId?.let(ids::contains) == true }
            .forEach { add(DodTimelineEntry.Dispatch(it)) }
        findings.forEach { add(DodTimelineEntry.Observation(it)) }
        snapshot.verdicts?.takeIf { it.state == "readable" }?.rows?.filter {
            it.findingId in digests && digests[it.findingId] == it.recordDigest
        }?.forEach { add(DodTimelineEntry.Assessment(it)) }
        inbox.recentAnswers.filter {
            val ticket = it.request.ticket
            ticket.ownerEpoch == inbox.ownerEpoch && ticket.findingId in digests && digests[ticket.findingId] == ticket.recordDigest
        }.forEach { add(DodTimelineEntry.Answer(it)) }
        verified?.rows?.filter {
            it.recordDigest in digests.values && snapshot.findings.count { row -> row.recordDigest == it.recordDigest } == 1
        }?.forEach { add(DodTimelineEntry.Enforcement(it)) }
    }.sortedBy { it.at }
}
