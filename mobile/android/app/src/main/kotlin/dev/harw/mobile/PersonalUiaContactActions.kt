package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileContactChange as ContactChange
import uniffi.harw_mobile_ffi.MobileContactCommand as ContactCommand
import uniffi.harw_mobile_ffi.MobileContactFeedback as ContactFeedback
import uniffi.harw_mobile_ffi.MobileContactKind as ContactKind
import uniffi.harw_mobile_ffi.MobileContactMode as ContactMode
import uniffi.harw_mobile_ffi.MobileContactResult as ContactResult
import uniffi.harw_mobile_ffi.MobileContactRule as ContactRule
import uniffi.harw_mobile_ffi.MobileContactSource as ContactSource

/** A change that applies after one more tap, with its exact effect. */
internal class ContactAsk(val command: ContactCommand, @StringRes val effect: Int)

/** What one button opens. */
private class ContactOpening(val title: Int, val again: ContactCommand?, val ask: ContactAsk?)

/** Below a message that the assistant started. The two changes can only reduce
 * contact. The core finds the message by its selector on the visible page. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun PersonalUiaContactActions(props: PersonalUiaSlotProps, row: PersonalUiaHistoryRow) {
    if (!row.assistantInitiated) return
    val selector = row.noteSelector() ?: return
    val session = rememberContactSession(props)
    var opening by remember(session) { mutableStateOf<ContactOpening?>(null) }
    val enabled = props.idle() && session.active == null
    fun ask(title: Int, wish: ContactFeedback, effect: Int) {
        if (session.open() == null) return
        opening = ContactOpening(title, null, ContactAsk(ContactCommand.Feedback(selector, wish), effect))
    }
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        TextButton(enabled = enabled, onClick = {
            session.open()?.let { window ->
                val explain = ContactCommand.Explain(selector)
                opening = ContactOpening(R.string.uia_contact_why, explain, null)
                session.request(window, explain, null)
            }
        }) { Text(stringResource(R.string.uia_contact_why)) }
        TextButton(enabled = enabled && props.canChange(), onClick = {
            ask(R.string.uia_contact_mute, ContactFeedback.MUTE, R.string.uia_contact_confirm_mute)
        }) { Text(stringResource(R.string.uia_contact_mute)) }
        TextButton(enabled = enabled && props.canChange(), onClick = {
            ask(R.string.uia_contact_less_often, ContactFeedback.LESS_OFTEN, R.string.uia_contact_confirm_less_often)
        }) { Text(stringResource(R.string.uia_contact_less_often)) }
    }
    val window = session.active ?: return
    val shown = opening ?: return
    ContactDialog(props, session, window, shown.title, shown.again, shown.ask)
}

/** Names and addresses are foreign text and stay plain text. */
@Composable
internal fun ContactReason(
    reason: ContactResult.Reason, offered: Boolean, enabled: Boolean, onChange: (ContactChange) -> Unit,
) {
    val topic = reason.topic
    Text(stringResource(R.string.uia_contact_reason_kind, stringResource(reason.contact.contactLabel())))
    Text(topic?.label?.let { stringResource(R.string.uia_contact_reason_topic, it) }
        ?: stringResource(R.string.uia_contact_reason_topic_unavailable))
    if (topic?.muted == true) Text(stringResource(R.string.uia_contact_reason_muted))
    Text(when (val source = reason.source) {
        ContactSource.Unavailable -> stringResource(R.string.uia_contact_source_unavailable)
        is ContactSource.Memory ->
            stringResource(R.string.uia_contact_source_memory, source.label, source.revision.toString())
        is ContactSource.Conversation ->
            stringResource(R.string.uia_contact_source_conversation, personalUiaTimestamp(source.recordedAt))
        is ContactSource.Web ->
            stringResource(R.string.uia_contact_source_web, source.name, source.url, personalUiaTimestamp(source.observedAt))
    })
    Text(stringResource(R.string.uia_contact_reason_rule, stringResource(reason.rule.contactLabel())))
    Text(stringResource(R.string.uia_contact_reason_sent, personalUiaTimestamp(reason.sentAt)))
    if (offered && topic?.canUnmute == true) {
        OutlinedButton(enabled = enabled, onClick = { onChange(ContactChange.Unmute(topic.id)) }) {
            Text(stringResource(R.string.uia_contact_unmute))
        }
    }
}

private fun ContactKind.contactLabel() = when (this) {
    ContactKind.TOPIC_QUESTION -> R.string.uia_contact_kind_topic_question
    ContactKind.FOLLOW_UP -> R.string.uia_contact_kind_follow_up
    ContactKind.CONNECTION -> R.string.uia_contact_kind_connection
    ContactKind.RESEARCH_FINDING -> R.string.uia_contact_kind_research_finding
    ContactKind.SUGGESTION -> R.string.uia_contact_kind_suggestion
    ContactKind.REFLECTION_SUMMARY -> R.string.uia_contact_kind_reflection_summary
}

private fun ContactRule.contactLabel() = when (this) {
    ContactRule.SINGLE_APPROVAL -> R.string.uia_contact_rule_single_approval
    ContactRule.FOLLOW_UPS -> ContactMode.FOLLOW_UPS.contactLabel()
    ContactRule.PERSONAL -> ContactMode.PERSONAL.contactLabel()
    ContactRule.RESEARCH_INITIATIVE -> R.string.uia_contact_rule_research
}
