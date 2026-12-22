package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodHistoryCursor
import uniffi.harw_mobile_ffi.MobileDodHistoryRequest
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodIncidentEntry
import uniffi.harw_mobile_ffi.MobileDodQuery
import uniffi.harw_mobile_ffi.MobileDodRead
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
    val rows = journal.rows.filter { it.incidentId == incident || it.incidentId == null && it.findingId?.let(ids::contains) == true }
    return dodLinkedTimeline(snapshot, inbox, ids, rows, verified)
}

/** [rows] are the journal rows that belong here. Everything else is attached only by the exact producer record. */
private fun dodLinkedTimeline(
    snapshot: MobileDodSnapshot, inbox: MobileDodInbox, ids: Set<String>, rows: List<MobileDodDispatchEvent>,
    verified: MobileDodDefenseAudit?,
): List<DodTimelineEntry> {
    val findings = snapshot.findings.takeIf { snapshot.findingsState == "readable" }.orEmpty().filter {
        it.id in ids && it.recordDigest != null && snapshot.findings.count { other -> other.id == it.id } == 1
    }
    val digests = findings.associate { it.id to it.recordDigest }
    return buildList<DodTimelineEntry> {
        rows.forEach { add(DodTimelineEntry.Dispatch(it)) }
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

/** The steps of one entry of the incidents page. The server restarts its incident numbers with a new
 * log, so a number links an entry to loaded rows only together with a shared finding. */
internal fun dodEntryTimeline(
    snapshot: MobileDodSnapshot, entry: MobileDodIncidentEntry, verified: MobileDodDefenseAudit?,
): List<DodTimelineEntry> {
    val inbox = snapshot.inbox ?: return emptyList()
    if (snapshot.source != "system" || !inbox.sourceCurrent) return emptyList()
    val journal = inbox.journal?.rows.orEmpty()
    val number = entry.incidentId
    val sameGroup = number != null && journal.any {
        it.kind == "grouped" && it.incidentId == number && it.findingId?.let(entry.findings::contains) == true
    }
    if (sameGroup) return dodIncidentTimeline(snapshot, number, verified)
    val grouped = journal.filter { it.incidentId != null }.mapNotNull { it.findingId }.toSet()
    val ids = entry.findings.filterNot(grouped::contains).toSet()
    val rows = journal.filter { it.findingId?.let(ids::contains) == true }
    return dodLinkedTimeline(snapshot, inbox, ids, rows, verified)
}

/** Only the incidents page shows the server's own history. An older server never receives the field. */
internal fun MobileDodQuery.withIncidentHistory(section: DodSection, before: MobileDodHistoryCursor?): MobileDodQuery =
    if (section == DodSection.Incidents) copy(history = MobileDodHistoryRequest(before)) else this

/** [stored] is the server's own history, otherwise its log. [lost]: the server answered with its newest part instead. */
internal data class DodIncidentPlace(val stored: Boolean, val from: String?, val lost: Boolean) {
    val newest: Boolean get() = from == null || lost
}

/** One part of the list, newest first. An older server gives no [total]. [news] was found while the reader stayed here. */
internal data class DodIncidentList(
    val place: DodIncidentPlace, val rows: List<MobileDodIncidentEntry>,
    val total: ULong?, val older: MobileDodHistoryCursor?, val news: Boolean = false,
)

/** This read came from another tab and did not ask for the history. */
internal fun dodIncidentsPending(query: MobileDodQuery, read: MobileDodRead): Boolean =
    read.historySupported && query.history == null

/** Null while nothing is known. A server that keeps no history of its own falls back to its log. */
internal fun dodIncidentList(query: MobileDodQuery, read: MobileDodRead): DodIncidentList? {
    val snapshot = read.snapshot
    val page = snapshot.history
    if (page != null) {
        val place = DodIncidentPlace(stored = true, from = query.history?.before?.position, lost = page.cursorLost)
        return DodIncidentList(place, page.rows, page.total, page.nextBefore)
    }
    if (dodIncidentsPending(query, read)) return null
    val journal = snapshot.inbox?.journal ?: return null
    val from = query.journalAfter?.let { "${it.ownerEpoch}:${it.sequence}" }
    val place = DodIncidentPlace(stored = false, from = from, lost = journal.gap)
    return DodIncidentList(place, dodJournalEntries(snapshot), total = null, older = null)
}

/** Keeps the reader's place while the page is read again. Known rows are refreshed where they are. */
internal fun dodHeldIncidents(held: DodIncidentList?, latest: DodIncidentList?): DodIncidentList? {
    if (held == null || latest == null || held.place != latest.place || held.rows.isEmpty()) return latest
    val fresh = latest.rows.associateBy { it.id }
    val added = if (held.place.newest) {
        val known = held.rows.map { it.id }.toSet()
        fresh.keys.any { it !in known }
    } else {
        held.total != null && latest.total != null && latest.total > held.total
    }
    return held.copy(rows = held.rows.map { fresh[it.id] ?: it }, news = held.news || added)
}

private val dodSeverityOrder = listOf("critical", "high", "medium", "low", "info")

private fun dodSeverityRank(severity: String): Int =
    dodSeverityOrder.indexOf(severity).let { if (it < 0) dodSeverityOrder.size else it }

/** The loaded reports with these ids, the most serious first. An id that occurs twice identifies nothing. */
internal fun dodEntryFindings(snapshot: MobileDodSnapshot, ids: Collection<String>): List<MobileDodFinding> {
    if (snapshot.source != "system" || snapshot.findingsState != "readable") return emptyList()
    val wanted = ids.toSet()
    return snapshot.findings.filter { it.id in wanted }.groupBy { it.id }.values.mapNotNull { it.singleOrNull() }
        .sortedWith(compareBy<MobileDodFinding> { dodSeverityRank(it.severity) }.thenByDescending { it.observedUnix })
}

/** The log of an older server as the same kind of entries, newest first. Details come only from loaded reports. */
internal fun dodJournalEntries(snapshot: MobileDodSnapshot): List<MobileDodIncidentEntry> {
    val inbox = snapshot.inbox ?: return emptyList()
    val journal = inbox.journal ?: return emptyList()
    val members = dodIncidentMemberships(journal).orEmpty()
        .mapValues { (_, rows) -> rows.mapNotNull { it.findingId }.toSet() }
    val memberships = members.values.flatten().groupingBy { it }.eachCount()
    val entries = mutableListOf<Pair<ULong, MobileDodIncidentEntry>>()
    fun add(id: String, kind: String, number: ULong?, rows: List<MobileDodDispatchEvent>) {
        val findings = rows.mapNotNull { it.findingId }.distinct()
        val details = dodEntryFindings(snapshot, findings).firstOrNull()
        entries += rows.maxOf { it.sequence } to MobileDodIncidentEntry(
            id = id, kind = kind, incidentId = number,
            rule = details?.rule,
            severity = details?.severity ?: rows.mapNotNull { it.severity }.minByOrNull(::dodSeverityRank),
            summary = details?.summary,
            firstUnix = rows.minOf { it.atUnix }, lastUnix = rows.maxOf { it.atUnix },
            reports = findings.size.toULong(), findings = findings,
            outcome = rows.mapNotNull { it.recordedOutcome() }.lastOrNull(),
            origin = details?.origin,
        )
    }
    for ((number, ids) in members) {
        val rows = journal.rows.filter { row ->
            // A report in several groups says nothing about which of them a row without a number belongs to.
            row.incidentId == number ||
                row.incidentId == null && row.findingId?.let { it in ids && memberships[it] == 1 } == true
        }
        add("group:${inbox.ownerEpoch}:$number", "group", number, rows)
    }
    journal.rows.filter { row -> row.findingId?.let { it !in memberships } == true }.groupBy { it.findingId }
        .forEach { (id, rows) -> add("finding:$id", "single", null, rows) }
    return entries.sortedByDescending { it.first }.map { it.second }
}

/** A comment on an answer that has a row of its own. */
internal val MobileDodDispatchEvent.followsAnswer: Boolean get() = detail?.startsWith("normal-treatment-after-") == true

/** A notice with this detail reports the start of an assessment, not a result. */
internal val MobileDodDispatchEvent.assessmentRunning: Boolean get() = jobId != null && detail == "triage-running"

/** What this row records as a result, worded like the server's own history. Null when it records none. */
internal fun MobileDodDispatchEvent.recordedOutcome(): String? = when (kind) {
    "dropped", "starved" -> kind
    "question-withdrawn" -> "withdrawn"
    "answer-saved" -> "answered"
    "notice" -> when {
        jobId == null -> "notice".takeUnless { followsAnswer }
        assessmentRunning -> null
        detail == "triage-verdict" || detail == "triage-verdict-recovered" -> "verdict"
        else -> "failed"
    }
    else -> null
}
