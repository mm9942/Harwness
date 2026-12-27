package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.QuestionAnswer
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

internal enum class DodInboxFilter(val label: Int) {
    All(R.string.dod_inbox_filter_all),
    Open(R.string.dod_inbox_filter_open),
    Unconfirmed(R.string.dod_inbox_filter_unconfirmed),
    Answered(R.string.dod_inbox_filter_answered),
}

/** The loaded finding of exactly this record. Null is normal: only some findings are loaded, and
 * an unverified or unreadable source names none. */
internal fun dodRecordedFinding(
    snapshot: MobileDodSnapshot, findingId: String, recordDigest: String,
): MobileDodFinding? {
    if (snapshot.source != "system" || snapshot.findingsState != "readable") return null
    return snapshot.findings.singleOrNull { it.id == findingId && it.recordDigest == recordDigest }
}

/** What the app may say about the source of a question. */
internal sealed interface DodQuestionSource {
    data class Matched(val finding: MobileDodFinding) : DodQuestionSource
    /** Only what the question itself carries. A user number of zero is real, null is unknown. */
    data class Reported(val sensor: String, val uid: UInt?) : DodQuestionSource
}

internal fun dodQuestionSource(snapshot: MobileDodSnapshot, question: MobileDodQuestion): DodQuestionSource =
    dodRecordedFinding(snapshot, question.ticket.findingId, question.ticket.recordDigest)
        ?.let { DodQuestionSource.Matched(it) }
        ?: DodQuestionSource.Reported(question.sensor, question.uid)

/** The server only asks about connections to the computer itself, so a question without a loaded
 * finding has the same title. Null for a rule this app does not know: show the raw value. */
@StringRes
internal fun dodQuestionTitle(rule: String?): Int? =
    if (rule == null || rule == "egress-flow") R.string.dod_question_found_title else dodRuleTitle(rule)

@StringRes
internal fun dodQuestionMeaning(rule: String?): Int? =
    if (rule == null || rule == "egress-flow") R.string.dod_question_found_meaning else dodRuleMeaning(rule)

/** What the server does with an answer. */
@StringRes
internal fun dodAnswerEffect(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT -> R.string.dod_question_effect_allow
    MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_question_effect_low
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_question_effect_normal
}

/** Why a question cannot be answered now. */
internal enum class DodAnswerBlock(@StringRes val text: Int) {
    Stopped(R.string.dod_question_block_stopped),
    NoInbox(R.string.dod_question_block_no_inbox),
    Unverified(R.string.dod_question_block_unverified),
    NoRight(R.string.dod_question_block_no_right),
    Stale(R.string.dod_question_block_stale),
    Delayed(R.string.dod_question_block_delayed),
    Gap(R.string.dod_question_block_gap),
    Reloading(R.string.dod_question_block_reloading),
    Busy(R.string.dod_question_block_busy),
    Expired(R.string.dod_question_block_expired),
    Unconfirmed(R.string.dod_question_block_unconfirmed),
    Answered(R.string.dod_question_block_answered),
    NotLoaded(R.string.dod_question_block_not_loaded),
    ReadFailed(R.string.dod_question_block_read_failed),
}

/** The reason that holds for the whole page. Null needs a fresh and complete check by the caller too. */
internal fun dodAnswerBlock(page: DodPageContext, answerSupported: Boolean, ready: Boolean): DodAnswerBlock? {
    val snapshot = page.snapshot
    val inbox = snapshot.inbox
    return when {
        snapshot.dispatcherStopped() -> DodAnswerBlock.Stopped
        inbox == null -> DodAnswerBlock.NoInbox
        snapshot.source != "system" || snapshot.healthStale == null -> DodAnswerBlock.Unverified
        !answerSupported -> DodAnswerBlock.NoRight
        snapshot.healthStale == true -> DodAnswerBlock.Stale
        !inbox.sourceCurrent -> DodAnswerBlock.Delayed
        inbox.questionGap -> DodAnswerBlock.Gap
        !page.fresh || !ready -> DodAnswerBlock.Reloading
        else -> null
    }
}

/** The reason for one question. Only null enables its buttons. */
internal fun dodQuestionBlock(
    question: MobileDodQuestion, pageBlock: DodAnswerBlock?, answer: DodAnswerStatus, nowUnix: Long,
): DodAnswerBlock? {
    val ticket = question.ticket
    return when {
        question.expiresUnix <= nowUnix -> DodAnswerBlock.Expired
        answer.unresolved.any { it.ticket == ticket } -> DodAnswerBlock.Unconfirmed
        answer.receipt?.request?.ticket == ticket -> DodAnswerBlock.Answered
        pageBlock != null -> pageBlock
        answer.sending || answer.checking != null -> DodAnswerBlock.Busy
        !answer.loaded -> if (answer.messageRes == R.string.dod_status_answer_read_failed) {
            DodAnswerBlock.ReadFailed
        } else DodAnswerBlock.NotLoaded
        // The store decides last, whatever the reasons above know.
        !answer.mayAnswer(ticket) -> DodAnswerBlock.Busy
        else -> null
    }
}

/** Reasons that do not pass by themselves within seconds. They are said once above the questions. */
private val DodAnswerBlock.lasting: Boolean
    get() = when (this) {
        DodAnswerBlock.Stopped, DodAnswerBlock.Unverified, DodAnswerBlock.NoRight, DodAnswerBlock.Stale,
        DodAnswerBlock.Delayed, DodAnswerBlock.Gap -> true
        DodAnswerBlock.NoInbox, DodAnswerBlock.Reloading, DodAnswerBlock.Busy, DodAnswerBlock.Expired,
        DodAnswerBlock.Unconfirmed, DodAnswerBlock.Answered, DodAnswerBlock.NotLoaded,
        DodAnswerBlock.ReadFailed -> false
    }

/** Why a server that only reports asks nothing. Null for a server that may ask or whose mode is not known. */
@StringRes
internal fun dodNotifyOnlyText(ownerStatus: String?): Int? = when {
    ownerStatus == null || !ownerStatus.startsWith("notify only") -> null
    "model is not configured" in ownerStatus -> R.string.dod_question_notify_no_model
    "egress unavailable" in ownerStatus -> R.string.dod_question_notify_no_route
    else -> R.string.dod_question_notify_only
}

internal data class DodInboxEmpty(@StringRes val title: Int, @StringRes val text: Int?)

/** What a page without a question means. Only a current inbox says that no question is open. */
internal fun dodInboxEmpty(page: DodPageContext, after: MobileDodQuestionCursor?): DodInboxEmpty {
    val snapshot = page.snapshot
    val inbox = snapshot.inbox
    val stopped = snapshot.dispatcherStopped()
    return when {
        inbox == null -> DodInboxEmpty(
            R.string.dod_question_empty_unavailable,
            when {
                stopped -> R.string.dod_question_block_stopped
                snapshot.ownerStatus == "dispatcher owner unavailable" -> R.string.dod_notice_assessment_meaning
                else -> R.string.dod_question_block_no_inbox
            },
        )
        after != null || inbox.questionGap ->
            DodInboxEmpty(R.string.dod_question_empty_page, R.string.dod_question_empty_page_text)
        inbox.pendingTotal > 0u ->
            DodInboxEmpty(R.string.dod_question_empty_page, R.string.dod_question_empty_page_more)
        stopped -> DodInboxEmpty(R.string.dod_question_empty_delayed, R.string.dod_question_block_stopped)
        !inbox.sourceCurrent ->
            DodInboxEmpty(R.string.dod_question_empty_delayed, R.string.dod_question_empty_delayed_text)
        else -> DodInboxEmpty(R.string.dod_question_empty_none, dodNotifyOnlyText(snapshot.ownerStatus))
    }
}

/** A time a deadline ends. [dodWhenText] alone would call the last minute before it "just now". */
@Composable
internal fun dodUntilText(unix: Long, now: Long): String =
    if (unix - now in 1L..60L) stringResource(R.string.dod_question_until_soon) else dodWhenText(unix, now)

/** What a search finds beyond the fields of the question itself. */
private fun dodQuestionSearchValues(
    snapshot: MobileDodSnapshot, question: MobileDodQuestion, label: (Int) -> String,
): Array<String> {
    val finding = (dodQuestionSource(snapshot, question) as? DodQuestionSource.Matched)?.finding
    val origin = if (finding == null) emptyList() else dodOriginSearchValues(finding.origin, finding.attribution)
    return (origin + listOfNotNull(
        dodQuestionTitle(finding?.rule)?.let(label), dodRuleTitle(finding?.rule)?.let(label), finding?.rule,
        dodSensorText(question.sensor, null)?.let { label(it.name) },
    )).toTypedArray()
}

/** [ready] is the caller's full check. A page that is only kept adds nothing to it and never answers. */
internal fun LazyListScope.dodInboxPage(
    page: DodPageContext, pagingSupported: Boolean, answerSupported: Boolean, answer: DodAnswerStatus,
    confirmationError: String?, receiptRequested: String?, receiptNotice: Int?, ready: Boolean, after: MobileDodQuestionCursor?,
    onPage: (MobileDodQuestionCursor?) -> Unit, focused: MobileDodTicket?, search: String, onSearch: (String) -> Unit,
    filter: DodInboxFilter, onFilter: (DodInboxFilter) -> Unit, onCheck: (String) -> Unit,
    label: (Int) -> String, onAsk: ((DodHelpRequest) -> Unit)?,
    onAnswer: (MobileDodQuestion, MobileDodAnswer) -> Unit,
) {
    val snapshot = page.snapshot
    val inbox = snapshot.inbox
    // Without an inbox there is no search field, so an older search must not hide an unconfirmed answer.
    val terms = if (inbox == null) emptyList() else dodSearchTerms(search)
    val chosen = if (inbox == null) DodInboxFilter.All else filter
    fun matches(kind: DodInboxFilter, vararg fields: String?): Boolean =
        (chosen == DodInboxFilter.All || chosen == kind) && dodTermsMatch(terms, *fields)

    val unresolved = answer.unresolved.filter {
        matches(DodInboxFilter.Unconfirmed, it.requestId, it.ticket.findingId, it.ticket.recordDigest)
    }
    val questions = inbox?.questions.orEmpty().filter {
        matches(DodInboxFilter.Open, it.ticket.findingId, it.ticket.recordDigest, it.severity,
            dodStatusLabel(it.severity)?.let(label), it.sensor, it.uid?.toString(), it.cgroupKid?.toString(),
            *dodQuestionSearchValues(snapshot, it, label))
    }.sortedByDescending { it.ticket == focused }
    val receipts = inbox?.recentAnswers.orEmpty().filter {
        matches(DodInboxFilter.Answered, it.request.requestId, it.request.ticket.findingId, it.request.ticket.recordDigest,
            label(dodAnswerLabel(it.request.answer)), label(receiptDescription(it)),
            label(dodDispositionEffect(it.disposition)))
    }

    if (confirmationError != null || answer.messageRes != null || answer.receipt != null || answer.sending) {
        item(key = "inbox-feedback") { DodAnswerFeedback(answer, confirmationError) }
    }

    val pageBlock = dodAnswerBlock(page, answerSupported, ready)
    val listKey = dodHelpListKey(search, chosen)
    val eligibleTickets = questions.filter { dodQuestionBlock(it, pageBlock, answer, page.nowUnix) == null }.map { it.ticket }
    val plain = terms.isEmpty() && (chosen == DodInboxFilter.All || chosen == DodInboxFilter.Open)
    item(key = "inbox-questions") {
        DodQuestionIntro(if (questions.isEmpty() && plain) dodInboxEmpty(page, after) else null, onAsk, eligibleTickets, listKey)
    }
    // Search stays above the list even when the current filter has no matches.
    if (inbox != null) item(key = "inbox-search") { DodCard {
        DodInboxSearch(search, onSearch, DodInboxFilter.entries, filter, onFilter) { it.label }
    } }
    if (questions.isNotEmpty()) {
        if (pageBlock?.lasting == true) item {
            val tone = if (pageBlock == DodAnswerBlock.NoRight) DodTone.Neutral else DodTone.Attention
            DodStatusLine(stringResource(pageBlock.text), tone)
        }
        dodNotifyOnlyText(snapshot.ownerStatus)?.let { text ->
            item { DodStatusLine(stringResource(text), DodTone.Neutral) }
        }
        items(questions, key = { "question:" + it.ticket.ownerEpoch + ":" + it.ticket.revision }) { question ->
            DodQuestionCard(page, question, dodQuestionBlock(question, pageBlock, answer, page.nowUnix), onAsk, listKey, pageBlock?.lasting == true) { choice ->
                onAnswer(question, choice)
            }
        }
    } else if (!plain && unresolved.isEmpty() && receipts.isEmpty()) {
        item { DodCard { Text(stringResource(R.string.dod_inbox_no_matches)) } }
    }

    if (inbox != null) {
        val next = inbox.questionNext
        val partial = !pagingSupported && inbox.questions.size.toUInt() < inbox.pendingTotal
        if (after != null || next != null || partial) item { DodCard {
            if (after != null) TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_first_page)) }
            if (next != null) TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_status_next_page)) }
            if (partial) Text(stringResource(R.string.dod_status_partial_questions))
        } }
    }

    items(unresolved, key = { "unresolved:" + it.requestId }) { pending ->
        DodCard {
            DodHeading(stringResource(R.string.dod_status_unconfirmed))
            Text(stringResource(R.string.dod_question_unconfirmed_text))
            if (receiptRequested == pending.requestId && receiptNotice != null) {
                Text(stringResource(receiptNotice), Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            }
            if (answer.checking == pending) Text(stringResource(R.string.dod_status_loading))
            TextButton(onClick = { onCheck(pending.requestId) }, enabled = page.fresh && !answer.sending && answer.checking == null) {
                val description = stringResource(R.string.dod_status_action_request, pending.requestId)
                Text(
                    stringResource(R.string.dod_status_check_receipt),
                    Modifier.clearAndSetSemantics { contentDescription = description },
                )
            }
            DodTechnicalDetails("unresolved:" + pending.requestId) {
                val small = MaterialTheme.typography.bodySmall
                Text(stringResource(R.string.dod_status_request, pending.requestId), style = small)
                Text(stringResource(R.string.dod_status_finding, pending.ticket.findingId), style = small)
                Text(stringResource(R.string.dod_status_record, pending.ticket.recordDigest), style = small)
            }
        }
    }
    if (inbox == null) return

    if (receipts.isNotEmpty()) item {
        DodNotedSection(R.string.dod_decision_answers_section, R.string.dod_decision_answers_note)
    }
    items(receipts, key = { "receipt:" + it.request.requestId }) { DodAnswerCard(it, page.nowUnix) }

    item { DodCard { DodTechnicalDetails("inbox-counts") {
        val small = MaterialTheme.typography.bodySmall
        Text(
            stringResource(
                R.string.dod_status_inbox_counts,
                inbox.pendingTotal.toString(), inbox.queued.toString(), inbox.inFlight.toString(),
            ),
            style = small,
        )
        if (inbox.skippedUnattributed > 0uL) {
            Text(stringResource(R.string.dod_status_skipped, inbox.skippedUnattributed.toString()), style = small)
        }
    } } }
}

@Composable
internal fun DodQuestionIntro(empty: DodInboxEmpty?, onAsk: ((DodHelpRequest) -> Unit)?, eligibleTickets: List<MobileDodTicket> = emptyList(), listKey: String = "") {
    DodCard {
        DodHeading(stringResource(R.string.dod_question_section))
        if (empty != null) {
            Text(stringResource(empty.title), style = MaterialTheme.typography.bodyMedium)
            empty.text?.let {
                Text(stringResource(it), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (onAsk != null) FilledTonalButton(onClick = { onAsk(DodHelpRequest(null, eligibleTickets, listKey)) }) {
            Icon(Icons.Outlined.QuestionAnswer, null)
            Text(stringResource(R.string.dod_chat_ask), Modifier.padding(start = 8.dp))
        }
    }
}

/** A section title with one sentence below it. Page level, like [DodSectionTitle]. */
@Composable
internal fun DodNotedSection(@StringRes title: Int, @StringRes note: Int) {
    Column(Modifier.fillMaxWidth()) {
        DodSectionTitle(stringResource(title))
        Text(
            stringResource(note), Modifier.padding(horizontal = pageInset),
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun DodAnswerFeedback(answer: DodAnswerStatus, confirmationError: String?) {
    val feedback = Modifier.semantics { liveRegion = LiveRegionMode.Polite }
    DodCard {
        confirmationError?.let { Text(it, feedback) }
        answer.messageRes?.let { Text(stringResource(it), feedback) }
        answer.receipt?.let { receipt ->
            val choice = stringResource(dodAnswerLabel(receipt.request.answer))
            Text(stringResource(R.string.dod_question_your_answer, choice), feedback)
            Text(stringResource(dodDispositionEffect(receipt.disposition)), feedback)
        }
        if (answer.sending) Text(stringResource(R.string.dod_status_saving), feedback)
    }
}

@Composable
private fun DodQuestionCard(
    page: DodPageContext, question: MobileDodQuestion, block: DodAnswerBlock?,
    onAsk: ((DodHelpRequest) -> Unit)?, listKey: String, repeatedPageBlock: Boolean, onAnswer: (MobileDodAnswer) -> Unit,
) {
    val source = dodQuestionSource(page.snapshot, question)
    val finding = (source as? DodQuestionSource.Matched)?.finding
    DodCard(stateDescription = block?.takeIf { repeatedPageBlock }?.let { stringResource(it.text) }) {
        DodHeading(
            dodQuestionTitle(finding?.rule)?.let { stringResource(it) } ?: dodVisibleText(finding?.rule.orEmpty()),
        )
        Text(
            dodQuestionMeaning(finding?.rule)?.let { stringResource(it) } ?: dodVisibleText(finding?.summary.orEmpty()),
        )
        DodFactRow(stringResource(R.string.dod_question_severity), dodVisibleText(dodStatus(question.severity)))
        when (source) {
            is DodQuestionSource.Matched -> DodFactRow(
                stringResource(R.string.dod_question_source),
                dodOriginLine(source.finding.origin, source.finding.attribution),
            )
            is DodQuestionSource.Reported -> {
                DodFactRow(stringResource(R.string.dod_origin_sensor), dodVisibleText(dodSensorName(source.sensor, null)))
                DodFactRow(
                    stringResource(R.string.dod_origin_user),
                    source.uid?.let { stringResource(R.string.dod_origin_user_number, it.toString()) },
                )
            }
        }
        DodFactRow(stringResource(R.string.dod_question_asked), dodWhenText(question.askedUnix, page.nowUnix))
        DodFactRow(stringResource(R.string.dod_question_until), dodUntilText(question.expiresUnix, page.nowUnix))
        if (onAsk != null) FilledTonalButton(onClick = { onAsk(DodHelpRequest(question.ticket, listKey = listKey)) }) {
            Icon(Icons.Outlined.QuestionAnswer, null)
            Text(stringResource(R.string.dod_chat_ask_question), Modifier.padding(start = 8.dp))
        }
        if (!(block != null && repeatedPageBlock)) Text(
            stringResource(block?.text ?: R.string.dod_question_confirm_hint),
            style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        MobileDodAnswer.entries.forEach { answer ->
            TextButton(onClick = { onAnswer(answer) }, enabled = block == null) {
                DodFindingAction(dodAnswerLabel(answer), question.ticket.findingId)
            }
            Text(stringResource(dodAnswerEffect(answer)), style = MaterialTheme.typography.bodySmall)
        }
        DodTechnicalDetails("question:" + question.ticket.ownerEpoch + ":" + question.ticket.revision) {
            val small = MaterialTheme.typography.bodySmall
            if (finding != null) DodOriginBlock(finding.origin, finding.attribution, rule = finding.rule)
            Text(stringResource(R.string.dod_status_finding, question.ticket.findingId), style = small)
            Text(stringResource(R.string.dod_status_record, question.ticket.recordDigest), style = small)
            Text(
                stringResource(R.string.dod_status_sensor_uid, dodVisibleText(question.sensor), dodValue(question.uid)),
                style = small,
            )
            Text(stringResource(R.string.dod_status_cgroup, dodValue(question.cgroupKid)), style = small)
            Text(
                stringResource(R.string.dod_status_asked, dodTime(question.askedUnix), dodTime(question.expiresUnix)),
                style = small,
            )
        }
    }
}
