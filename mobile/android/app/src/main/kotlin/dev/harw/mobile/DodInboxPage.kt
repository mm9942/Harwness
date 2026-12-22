package dev.harw.mobile

import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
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
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodTicket

internal enum class DodInboxFilter(val label: Int) {
    All(R.string.dod_inbox_filter_all),
    Open(R.string.dod_inbox_filter_open),
    Unconfirmed(R.string.dod_inbox_filter_unconfirmed),
    Answered(R.string.dod_inbox_filter_answered),
}

/** [ready] is the caller's full check. A page that is only kept adds nothing to it and never answers. */
internal fun LazyListScope.dodInboxPage(
    page: DodPageContext, pagingSupported: Boolean, answerSupported: Boolean, answer: DodAnswerStatus,
    confirmationError: String?, receiptRequested: String?, receiptNotice: Int?, ready: Boolean, after: MobileDodQuestionCursor?,
    onPage: (MobileDodQuestionCursor?) -> Unit, focused: MobileDodTicket?, search: String, onSearch: (String) -> Unit,
    filter: DodInboxFilter, onFilter: (DodInboxFilter) -> Unit, onCheck: (String) -> Unit,
    label: (Int) -> String, onAnswer: (MobileDodQuestion, MobileDodAnswer) -> Unit,
) {
    val inbox = page.snapshot.inbox
    val terms = dodSearchTerms(search)
    fun matches(kind: DodInboxFilter, vararg fields: String?): Boolean =
        (filter == DodInboxFilter.All || filter == kind) && dodTermsMatch(terms, *fields)

    val unresolved = answer.unresolved.filter {
        matches(DodInboxFilter.Unconfirmed, it.requestId, it.ticket.findingId, it.ticket.recordDigest)
    }
    val questions = inbox?.questions.orEmpty().filter {
        matches(DodInboxFilter.Open, it.ticket.findingId, it.ticket.recordDigest, it.severity,
            dodStatusLabel(it.severity)?.let(label), it.sensor, it.uid?.toString(), it.cgroupKid?.toString())
    }.sortedByDescending { it.ticket == focused }
    val receipts = inbox?.recentAnswers.orEmpty().filter {
        matches(DodInboxFilter.Answered, it.request.requestId, it.request.ticket.findingId, it.request.ticket.recordDigest,
            label(dodAnswerLabel(it.request.answer)), label(receiptDescription(it)))
    }
    item { DodCard {
        DodHeading(stringResource(R.string.dod_status_operator_inbox))
        if (inbox == null) Text(stringResource(R.string.dod_status_inbox_missing)) else {
            Text(stringResource(
                R.string.dod_status_inbox_counts,
                inbox.pendingTotal.toString(), inbox.queued.toString(), inbox.inFlight.toString(),
            ))
            DodInboxSearch(search, onSearch, DodInboxFilter.entries, filter, onFilter) { it.label }
            if (!inbox.sourceCurrent) Text(stringResource(R.string.dod_status_source_stale), color = MaterialTheme.colorScheme.error)
            if (inbox.skippedUnattributed > 0uL) Text(stringResource(R.string.dod_status_skipped, inbox.skippedUnattributed.toString()))
            if (inbox.questionGap) Text(stringResource(R.string.dod_status_questions_gap))
            if (after != null) TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_first_page)) }
            val next = inbox.questionNext
            if (next != null) TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_status_next_page)) }
            if (!pagingSupported && inbox.questions.size.toUInt() < inbox.pendingTotal) {
                Text(stringResource(R.string.dod_status_partial_questions))
            }
        }
        if (!answerSupported) Text(stringResource(R.string.dod_status_read_only))
        val feedback = Modifier.semantics { liveRegion = LiveRegionMode.Polite }
        confirmationError?.let { Text(it, feedback) }
        answer.messageRes?.let { Text(stringResource(it), feedback) }
        answer.receipt?.let { Text(stringResource(receiptDescription(it)), feedback) }
        if (answer.sending) Text(stringResource(R.string.dod_status_saving), feedback)
    } }
    if (inbox != null && unresolved.isEmpty() && questions.isEmpty() && receipts.isEmpty() &&
        (terms.isNotEmpty() || filter != DodInboxFilter.All)
    ) item { DodCard { Text(stringResource(R.string.dod_inbox_no_matches)) } }

    items(unresolved, key = { "unresolved:" + it.requestId }) { pending ->
        DodCard {
            Text(stringResource(R.string.dod_status_unconfirmed))
            Text(stringResource(R.string.dod_status_request, pending.requestId), style = MaterialTheme.typography.bodySmall)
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
        }
    }
    if (inbox == null) return
    val canAnswer = page.fresh && ready && answerSupported && inbox.sourceCurrent
    items(questions, key = { "question:" + it.ticket.ownerEpoch + ":" + it.ticket.revision }) { question ->
        DodQuestionCard(question, canAnswer && answer.mayAnswer(question.ticket)) { choice ->
            onAnswer(question, choice)
        }
    }

    if (receipts.isNotEmpty()) item { DodCard { DodHeading(stringResource(R.string.dod_status_recent_receipts)) } }
    items(receipts, key = { "receipt:" + it.request.requestId }) { DodReceiptCard(it) }
}

@Composable
private fun DodQuestionCard(question: MobileDodQuestion, enabled: Boolean, onAnswer: (MobileDodAnswer) -> Unit) {
    DodCard {
        DodHeading(stringResource(R.string.dod_status_question, dodStatus(question.severity)))
        Text(stringResource(R.string.dod_status_sensor_uid, question.sensor, dodValue(question.uid)))
        Text(stringResource(R.string.dod_status_cgroup, dodValue(question.cgroupKid)))
        Text(stringResource(R.string.dod_status_finding, question.ticket.findingId))
        Text(stringResource(R.string.dod_status_record, question.ticket.recordDigest), style = MaterialTheme.typography.bodySmall)
        Text(
            stringResource(R.string.dod_status_asked, dodTime(question.askedUnix), dodTime(question.expiresUnix)),
            style = MaterialTheme.typography.bodySmall,
        )
        Text(
            stringResource(
                R.string.dod_answer_skip_effect,
                stringResource(dodAnswerLabel(MobileDodAnswer.ALLOW_CURRENT)),
                stringResource(dodAnswerLabel(MobileDodAnswer.TREAT_AS_LOW)),
            ),
            style = MaterialTheme.typography.bodyMedium,
        )
        MobileDodAnswer.entries.forEach { answer ->
            TextButton(onClick = { onAnswer(answer) }, enabled = enabled) {
                DodFindingAction(dodAnswerLabel(answer), question.ticket.findingId)
            }
        }
    }
}
