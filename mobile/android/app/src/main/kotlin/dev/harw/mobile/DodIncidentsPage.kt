package dev.harw.mobile

import androidx.annotation.PluralsRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodHistoryCursor
import uniffi.harw_mobile_ffi.MobileDodIncidentEntry
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot

/** [incidents] is null while nothing is known. [pending]: this read did not ask for the history yet. */
internal fun LazyListScope.dodIncidentsPage(
    page: DodPageContext, incidents: DodIncidentList?, pending: Boolean, inboxCurrent: Boolean,
    onOlder: (MobileDodHistoryCursor) -> Unit, onNewest: () -> Unit, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val snapshot = page.snapshot
    if (pending || incidents == null) {
        item(key = "incidents-missing") {
            if (pending) DodStatusLine(stringResource(R.string.dod_status_loading), DodTone.Neutral)
            else DodEmptyState(
                stringResource(R.string.dod_incidents_unavailable),
                text = stringResource(R.string.dod_incidents_empty_unsure),
            )
        }
        pastGap(snapshot)
        return
    }
    val place = incidents.place
    val stored = snapshot.history.takeIf { place.stored }
    item(key = "incidents-head") { DodIncidentsHeader(page, incidents, inboxCurrent, onNewest, onPage) }
    if (place.stored && place.lost) remark("lost") { stringResource(R.string.dod_incidents_lost) }
    if (stored?.complete == false) remark("incomplete") { stringResource(R.string.dod_incidents_incomplete) }
    val unreadable = stored?.unreadableLines ?: 0uL
    if (unreadable > 0uL) remark("unreadable") { dodCountText(R.plurals.dod_incidents_unreadable, unreadable) }
    if (!place.stored) remark("log") { stringResource(R.string.dod_incidents_log_only) }
    pastGap(snapshot)
    if (incidents.news) item(key = "incidents-news") {
        DodStatusLine(
            stringResource(R.string.dod_incidents_news), DodTone.Neutral,
            Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            actionLabel = stringResource(R.string.dod_incidents_news_show), onClick = onNewest,
        )
    }
    if (incidents.rows.isEmpty()) {
        // Only a complete history without a damaged line proves that there was nothing.
        val proven = stored != null && stored.complete && stored.unreadableLines == 0uL && stored.total == 0uL
        item(key = "incidents-empty") {
            DodEmptyState(
                stringResource(R.string.dod_incidents_empty),
                text = stringResource(
                    if (proven) R.string.dod_incidents_empty_text else R.string.dod_incidents_empty_unsure,
                ),
            )
        }
        return
    }
    items(incidents.rows, key = { "incident:" + it.id }) { DodIncidentCard(it, place.stored, page) }
    if (place.stored) item(key = "incidents-end") {
        val older = incidents.older
        if (older != null) DodCard {
            TextButton(onClick = { onOlder(older) }) { Text(stringResource(R.string.dod_incidents_older)) }
        } else Text(
            stringResource(R.string.dod_incidents_end), Modifier.fillMaxWidth().padding(horizontal = pageInset),
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

private fun LazyListScope.remark(name: String, text: @Composable () -> String) {
    item(key = "incidents-$name") { DodStatusLine(text(), DodTone.Neutral) }
}

/** A closed gap is history. It belongs beside the entries it may have cost, not among the warnings. */
private fun LazyListScope.pastGap(snapshot: MobileDodSnapshot) {
    val gap = snapshot.dispatcher?.gap?.takeIf { snapshot.installed && it.closedUnix != null } ?: return
    item(key = "incidents-gap") {
        dodPastGapText(gap)?.let { DodStatusLine(it, DodTone.Neutral) }
    }
}

@Composable
private fun DodIncidentsHeader(
    page: DodPageContext, incidents: DodIncidentList, inboxCurrent: Boolean,
    onNewest: () -> Unit, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val snapshot = page.snapshot
    val place = incidents.place
    DodCard {
        val stored = snapshot.history
        val inbox = snapshot.inbox
        if (place.stored) {
            if (stored != null) {
                DodHeading(dodCountText(R.plurals.dod_incidents_stored, stored.total))
                stored.oldestUnix?.let { Text(stringResource(R.string.dod_incidents_oldest, dodNoticeTime(it))) }
            }
            if (!place.newest) Text(stringResource(R.string.dod_incidents_older_page))
            if (!place.newest || place.lost) TextButton(onClick = onNewest) {
                Text(stringResource(R.string.dod_incidents_newest))
            }
        } else if (inbox != null) {
            DodJournalPaging(
                inbox, onPage, summary = dodCountText(R.plurals.dod_incidents_log, incidents.rows.size.toULong()),
            )
        }
        // The host's clock bridges the frame before inboxCurrent is measured again after each answer.
        val open = snapshot.openIncidentTotal(inboxCurrent || dodInboxCurrent(snapshot, page.nowUnix))
        if (open != null) Text(stringResource(R.string.dod_incidents_open, open.toString()))
        else DodTechnicalDetails("dod-incidents") {
            Text(stringResource(R.string.dod_incidents_open_unknown), style = MaterialTheme.typography.bodyMedium)
        }
    }
}

@Composable
private fun DodIncidentCard(entry: MobileDodIncidentEntry, stored: Boolean, page: DodPageContext) {
    val snapshot = page.snapshot
    val linked = remember(snapshot, entry) { dodEntryFindings(snapshot, entry.findings) }
    val known = dodRuleTitle(entry.rule)?.let { stringResource(it) } ?: entry.rule.visible() ?: entry.summary.visible()
    val title = known
        ?: stringResource(if (stored) R.string.dod_incidents_gone else R.string.dod_incidents_not_loaded)
    val meaning = if (known == null) {
        stringResource(if (stored) R.string.dod_incidents_gone_text else R.string.dod_incidents_not_loaded_text)
    } else {
        dodRuleMeaning(entry.rule)?.let { stringResource(it) } ?: entry.summary.visible()?.takeIf { it != known }
    }
    val attribution = linked.firstOrNull { it.rule == entry.rule }?.attribution
    val small = MaterialTheme.typography.bodySmall
    DodCard {
        val kind = stringResource(
            when (entry.kind) {
                "group" -> R.string.dod_incidents_kind_group
                "repeated" -> R.string.dod_incidents_kind_repeated
                "single" -> R.string.dod_incidents_kind_single
                else -> R.string.dod_incidents_kind_other
            },
        )
        val severity = entry.severity?.let { stringResource(R.string.dod_status_severity, dodServerWord(it)) }
        Text(
            listOfNotNull(kind, severity).joinToString(" · "), style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        DodHeading(title)
        meaning?.let { Text(it) }
        val last = dodWhenText(entry.lastUnix, page.nowUnix)
        Text(
            if (entry.reports > 1uL) dodCountText(R.plurals.dod_incidents_reports_last, entry.reports, last) else last,
            style = small,
        )
        // The details show the full values.
        if (entry.rule != null) Text(
            dodOriginLine(entry.origin, attribution), style = small, maxLines = 2, overflow = TextOverflow.Ellipsis,
        )
        Text(dodResultText(entry.outcome))
        var open by rememberSaveable(entry.id) { mutableStateOf(false) }
        TextButton(onClick = { open = !open }) {
            DodNamedAction(if (open) R.string.dod_origin_details_hide else R.string.dod_origin_details_show, title)
        }
        if (open) DodIncidentDetails(entry, linked, page)
    }
}

/** The story in the order a reader asks for it. Everything here is for reading, nothing answers a question. */
@Composable
private fun DodIncidentDetails(entry: MobileDodIncidentEntry, linked: List<MobileDodFinding>, page: DodPageContext) {
    val snapshot = page.snapshot
    val audit = page.audit.history
    val steps = remember(snapshot, entry, audit) { dodEntryTimeline(snapshot, entry, audit) }
    val attribution = linked.firstOrNull { it.rule == entry.rule }?.attribution
    val small = MaterialTheme.typography.bodySmall
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(16.dp)) {
        DodStoryPart(stringResource(R.string.dod_incidents_when_title)) {
            // No duration: the server's clock may have been set back in between.
            if (entry.reports > 1uL) {
                DodFactRow(stringResource(R.string.dod_incidents_first), dodWhenText(entry.firstUnix, page.nowUnix))
                DodFactRow(stringResource(R.string.dod_incidents_last), dodWhenText(entry.lastUnix, page.nowUnix))
                DodFactRow(stringResource(R.string.dod_incidents_reports), entry.reports.toString())
            } else {
                DodFactRow(stringResource(R.string.dod_incidents_reported), dodWhenText(entry.lastUnix, page.nowUnix))
            }
        }
        Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            DodOriginBlock(entry.origin, attribution, rule = entry.rule)
            if (entry.reports > 1uL && entry.rule != null) {
                Text(stringResource(R.string.dod_incidents_source_note), style = small)
            }
            entry.summary?.let { DodFactRow(stringResource(R.string.dod_origin_original_text), dodVisibleText(it)) }
        }
        DodStoryPart(stringResource(R.string.dod_incidents_answer_title)) {
            val answers = steps.filterIsInstance<DodTimelineEntry.Answer>()
            when {
                answers.isNotEmpty() -> answers.forEach { DodIncidentAnswer(it, page.nowUnix) }
                snapshot.asksAboutAny(linked, page.nowUnix) -> {
                    Text(stringResource(R.string.dod_incidents_answer_waiting))
                    TextButton(onClick = { page.openSection(DodSection.Inbox) }) {
                        Text(stringResource(R.string.dod_incidents_answer_open))
                    }
                }
                entry.outcome == "answered" -> Text(stringResource(R.string.dod_incidents_answer_elsewhere))
                else -> Text(stringResource(R.string.dod_incidents_answer_none))
            }
        }
        DodStoryPart(stringResource(R.string.dod_incidents_result_title)) {
            Text(dodResultText(entry.outcome))
            steps.filterIsInstance<DodTimelineEntry.Assessment>().forEach { step ->
                Text(stringResource(R.string.dod_incidents_assessment, dodServerWord(step.row.classification)))
                step.row.rationale.visible()?.let { Text(it, style = small) }
            }
            steps.filterIsInstance<DodTimelineEntry.Enforcement>().forEach { step ->
                Text(dodProtectionText(step))
                Text(dodWhenText(step.at, page.nowUnix), style = small)
            }
            Text(stringResource(R.string.dod_incidents_result_note), style = small)
        }
        DodStoryPart(stringResource(R.string.dod_incidents_steps_title)) {
            if (steps.isEmpty()) {
                Text(stringResource(R.string.dod_incidents_steps_none))
            } else {
                steps.forEach { step ->
                    Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}) {
                        Text(dodWhenText(step.at, page.nowUnix), style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text(dodStepText(step), style = MaterialTheme.typography.bodyMedium)
                    }
                }
                Text(stringResource(R.string.dod_incidents_steps_partial), style = small)
            }
        }
        DodLinkedReports(entry, linked, page)
        DodTechnicalDetails("incident:" + entry.id) { DodIncidentTechnical(entry, steps) }
    }
}

/** Looks like the title of [DodOriginBlock] and brings no outer margin. */
@Composable
private fun DodStoryPart(title: String, content: @Composable () -> Unit) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(title, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleSmall)
        content()
    }
}

@Composable
private fun DodIncidentAnswer(step: DodTimelineEntry.Answer, nowUnix: Long) {
    Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}) {
        Text(stringResource(R.string.dod_incidents_answer_given, stringResource(dodAnswerLabel(step.row.request.answer))))
        Text(dodWhenText(step.at, nowUnix), style = MaterialTheme.typography.bodySmall)
        Text(stringResource(receiptDescription(step.row)), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun DodLinkedReports(entry: MobileDodIncidentEntry, linked: List<MobileDodFinding>, page: DodPageContext) {
    val missing = entry.findings.distinct().size - linked.size
    val more = entry.reports > entry.findings.size.toULong()
    if (linked.isEmpty() && missing <= 0 && !more) return
    DodStoryPart(stringResource(R.string.dod_incidents_linked_title)) {
        linked.forEach { finding ->
            val title = dodRuleTitle(finding.rule)?.let { stringResource(it) } ?: dodVisibleText(finding.rule)
            Column(Modifier.fillMaxWidth()) {
                Text(title, style = MaterialTheme.typography.bodyMedium)
                Text(dodWhenText(finding.observedUnix, page.nowUnix), style = MaterialTheme.typography.bodySmall)
                TextButton(onClick = { page.openFinding(finding.id) }) {
                    DodNamedAction(R.string.dod_incidents_linked_open, title)
                }
            }
        }
        val small = MaterialTheme.typography.bodySmall
        if (missing > 0) Text(dodCountText(R.plurals.dod_incidents_linked_missing, missing.toULong()), style = small)
        if (more) Text(stringResource(R.string.dod_incidents_linked_more), style = small)
    }
}

@Composable
private fun DodIncidentTechnical(entry: MobileDodIncidentEntry, steps: List<DodTimelineEntry>) {
    val small = MaterialTheme.typography.bodySmall
    Text(stringResource(R.string.dod_incidents_id, dodVisibleText(entry.id)), style = small)
    entry.incidentId?.let { Text(stringResource(R.string.dod_status_incident, it.toString()), style = small) }
    entry.findings.forEach { Text(stringResource(R.string.dod_status_finding, dodVisibleText(it)), style = small) }
    entry.rule?.let { DodFactRow(stringResource(R.string.dod_origin_rule), dodVisibleText(it)) }
    DodFactRow(stringResource(R.string.dod_incidents_first), dodTime(entry.firstUnix))
    DodFactRow(stringResource(R.string.dod_incidents_last), dodTime(entry.lastUnix))
    steps.filterIsInstance<DodTimelineEntry.Dispatch>().forEach { step ->
        val job = step.row.jobId?.let { stringResource(R.string.dod_status_job, it.toString()) }
        val parts = listOfNotNull(dodVisibleText(step.row.kind), job, step.row.detail.visible())
        Text(parts.joinToString(" · "), style = small)
    }
    steps.filterIsInstance<DodTimelineEntry.Enforcement>().forEach { step ->
        Text(stringResource(R.string.dod_defense_record, dodVisibleText(step.row.recordDigest)), style = small)
    }
}

/** A button text that also names its entry for a screen reader. */
@Composable
private fun DodNamedAction(label: Int, title: String) {
    val text = stringResource(label)
    val description = stringResource(R.string.dod_origin_item, text, title)
    Text(text, Modifier.clearAndSetSemantics { contentDescription = description })
}

/** No recorded result and a result this app does not know are two different answers. */
@Composable
private fun dodResultText(outcome: String?): String = stringResource(
    when (outcome) {
        null -> R.string.dod_incidents_result_none
        "answered" -> R.string.dod_look_outcome_answer_saved
        else -> dodOutcomeText(outcome) ?: R.string.dod_incidents_result_unfamiliar
    },
)

@Composable
private fun dodProtectionText(step: DodTimelineEntry.Enforcement): String = stringResource(
    R.string.dod_incidents_protection, stringResource(step.row.action.label), stringResource(step.row.outcome.label),
)

@Composable
private fun dodStepText(step: DodTimelineEntry): String = when (step) {
    is DodTimelineEntry.Dispatch -> dodDispatchText(step.row)
    is DodTimelineEntry.Observation -> stringResource(
        R.string.dod_incidents_step_seen,
        dodRuleTitle(step.row.rule)?.let { stringResource(it) } ?: dodVisibleText(step.row.rule),
    )
    is DodTimelineEntry.Assessment ->
        stringResource(R.string.dod_incidents_assessment, dodServerWord(step.row.classification))
    is DodTimelineEntry.Answer ->
        stringResource(R.string.dod_incidents_answer_given, stringResource(dodAnswerLabel(step.row.request.answer)))
    is DodTimelineEntry.Enforcement -> dodProtectionText(step)
}

@Composable
private fun dodDispatchText(row: MobileDodDispatchEvent): String {
    if (row.assessmentRunning) return stringResource(R.string.dod_incidents_step_running)
    if (row.followsAnswer) return stringResource(R.string.dod_incidents_step_after_answer)
    // The kind of a saved answer already has a sentence of its own.
    val code = row.recordedOutcome()?.takeUnless { it == "answered" } ?: row.kind
    return dodOutcomeText(code)?.let { stringResource(it) } ?: dodServerWord(row.kind)
}

/** A word of the server in the language of the app, otherwise as visible raw text. */
@Composable
private fun dodServerWord(value: String): String =
    dodStatusLabel(value)?.let { stringResource(it) } ?: dodVisibleText(value)

/** The count goes in as text, because it can be larger than the plural quantity. */
@Composable
private fun dodCountText(@PluralsRes label: Int, count: ULong, vararg more: String): String =
    pluralStringResource(label, count.coerceAtMost(Int.MAX_VALUE.toULong()).toInt(), count.toString(), *more)

private fun String?.visible(): String? = this?.takeUnless(String::isBlank)?.let(::dodVisibleText)

/** Only a question about exactly these records. Without a loaded inbox nothing is known to be waiting. */
private fun MobileDodSnapshot.asksAboutAny(findings: List<MobileDodFinding>, nowUnix: Long): Boolean =
    inbox?.questions.orEmpty().any { question ->
        question.expiresUnix > nowUnix && findings.any {
            it.id == question.ticket.findingId && it.recordDigest == question.ticket.recordDigest
        }
    }
