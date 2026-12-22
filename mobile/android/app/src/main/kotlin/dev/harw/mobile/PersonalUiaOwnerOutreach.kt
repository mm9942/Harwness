package dev.harw.mobile

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import java.time.Instant
import uniffi.harw_mobile_ffi.MobileOutreachContact
import uniffi.harw_mobile_ffi.MobileOutreachChange as Change
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

private val wallTime = Regex("([01][0-9]|2[0-3]):[0-5][0-9]")
internal fun parseQuietMinute(value: String): Int? {
    if (!wallTime.matches(value)) return null
    return value.substring(0, 2).toInt() * 60 + value.substring(3).toInt()
}

internal fun quietMinuteLabel(value: Int): String =
    (value / 60).toString().padStart(2, '0') + ":" + (value % 60).toString().padStart(2, '0')

internal fun extendsQuietWindow(oldFrom: Int, oldUntil: Int, from: Int?, until: Int?): Boolean {
    if (from == null || until == null || listOf(oldFrom, oldUntil, from, until).any { it !in 0..1439 }) return false
    fun length(start: Int, end: Int) = (end - start + 1440) % 1440
    val previous = length(oldFrom, oldUntil)
    val next = length(from, until)
    return previous > 0 && next > previous && length(from, oldFrom) + previous <= next
}

internal fun validOwnerPause(hours: Int, checked: String, current: String?): Boolean = runCatching {
    val end = Instant.parse(checked).plusSeconds(hours.toLong() * 3600)
    hours in 1..24 && (current == null || end.isAfter(Instant.parse(current)))
}.getOrDefault(false)

@Composable
private fun quietSummary(contact: MobileOutreachContact): String {
    val from = quietMinuteLabel(contact.fromMinute.toInt())
    val until = quietMinuteLabel(contact.untilMinute.toInt())
    val label = stringResource(R.string.outreach_contact, contact.reference)
    val expiry = stringResource(R.string.uia_schedule_until, personalUiaTimestamp(contact.expiresAt))
    return "$label · ${contact.timeZone}\n$from – $until\n$expiry"
}

@Composable
private fun QuietEditor(contact: MobileOutreachContact, index: UInt, actions: OwnerActions, back: () -> Unit) {
    val oldFrom = contact.fromMinute.toInt()
    val oldUntil = contact.untilMinute.toInt()
    var start by remember { mutableStateOf(quietMinuteLabel(oldFrom)) }
    var end by remember { mutableStateOf(quietMinuteLabel(oldUntil)) }
    val from = parseQuietMinute(start)
    val until = parseQuietMinute(end)
    val valid = extendsQuietWindow(oldFrom, oldUntil, from, until)
    fun changed() = actions.changed(start != quietMinuteLabel(oldFrom) || end != quietMinuteLabel(oldUntil))
    Text(quietSummary(contact))
    Text(stringResource(R.string.outreach_quiet_rule))
    OutlinedTextField(
        value = start, onValueChange = { start = it; changed() },
        label = { Text(stringResource(R.string.outreach_from)) }, modifier = Modifier.fillMaxWidth(),
        singleLine = true, isError = from == null, keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    OutlinedTextField(
        value = end, onValueChange = { end = it; changed() },
        label = { Text(stringResource(R.string.outreach_until)) }, modifier = Modifier.fillMaxWidth(),
        singleLine = true, isError = until == null, keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    OutlinedButton(enabled = valid && actions.canChange, onClick = {
        if (from != null && until != null && valid) {
            actions.load(Command.PreviewQuiet(index, from.toUShort(), until.toUShort()))
        }
    }) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = back) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
internal fun OutreachView(result: Outcome.Outreach, actions: OwnerActions) {
    var editing by remember { mutableStateOf<Int?>(null) }
    var pausing by remember { mutableStateOf(false) }
    val index = editing
    val paused = result.pausedUntil
    Text(stringResource(R.string.outreach_policy, result.policyRevision.toString()))
    Text(stringResource(if (result.enabled) R.string.outreach_on else R.string.outreach_off))
    if (paused != null) Text(stringResource(R.string.outreach_paused, personalUiaTimestamp(paused)))
    if (index != null) {
        QuietEditor(result.contacts[index], index.toUInt(), actions) {
            editing = null
            actions.changed(false)
        }
        return
    }
    if (pausing) {
        var hours by remember { mutableStateOf("") }
        val count = hours.toIntOrNull()?.takeIf { validOwnerPause(it, result.checkedAt, paused) }
        Text(stringResource(R.string.outreach_pause_hint, personalUiaTimestamp(result.checkedAt)))
        OutlinedTextField(
            value = hours, onValueChange = { hours = it; actions.changed(it.isNotEmpty()) },
            modifier = Modifier.fillMaxWidth(), singleLine = true, isError = hours.isNotEmpty() && count == null,
            label = { Text(stringResource(R.string.outreach_hours)) },
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = androidx.compose.ui.text.input.KeyboardType.Number),
        )
        OutlinedButton(enabled = count != null && actions.canChange, onClick = {
            if (count != null) actions.load(Command.PreviewPause(count.toUShort()))
        }) { Text(stringResource(R.string.owner_preview)) }
        TextButton(onClick = {
            pausing = false
            actions.changed(false)
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }
    if (!result.writable) Text(stringResource(R.string.uia_notes_read))
    if (result.canWatch) {
        Text(stringResource(R.string.outreach_watch_hint))
        if (result.watching) {
            val unread = result.unread
            Text(if (unread == null) stringResource(R.string.uia_inbox_unknown)
                else stringResource(R.string.uia_inbox_unread, unread.toString()))
        }
        OutlinedButton(enabled = actions.canChange, onClick = { actions.load(Command.PreviewWatch) }) {
            Text(stringResource(if (result.watching) R.string.outreach_watch_off else R.string.outreach_watch_on))
        }
    }
    if (!result.enabled) {
        Text(stringResource(R.string.uia_contact_enable_hint))
        return
    }
    if (result.writable) {
        OutlinedButton(enabled = actions.canChange, onClick = { pausing = true }) {
            Text(stringResource(R.string.outreach_pause))
        }
        OutlinedButton(enabled = actions.canChange, onClick = { actions.load(Command.PreviewStop) }) {
            Text(stringResource(R.string.outreach_stop))
        }
    }
    if (result.contacts.isEmpty()) Text(stringResource(R.string.outreach_empty))
    result.contacts.forEachIndexed { position, contact ->
        HorizontalDivider()
        Text(quietSummary(contact))
        if (result.writable) {
            OutlinedButton(enabled = actions.canChange, onClick = { editing = position }) {
                Text(stringResource(R.string.outreach_extend))
            }
            OutlinedButton(enabled = actions.canChange, onClick = {
                actions.load(Command.PreviewWithdraw(position.toUInt()))
            }) { Text(stringResource(R.string.outreach_withdraw)) }
        }
    }
}

@Composable
internal fun OutreachPreview(result: Outcome.OutreachReview, actions: OwnerActions) {
    val revision = stringResource(R.string.outreach_policy, result.policyRevision.toString())
    val description = when (val change = result.change) {
        is Change.Watch -> stringResource(if (change.enabled) R.string.outreach_watch_on else R.string.outreach_watch_off) +
            "\n" + stringResource(R.string.outreach_watch_hint)
        is Change.QuietHours -> quietSummary(change.contact) + "\n" +
            stringResource(R.string.outreach_new_hours, quietMinuteLabel(change.fromMinute.toInt()),
                quietMinuteLabel(change.untilMinute.toInt()))
        is Change.Pause -> stringResource(R.string.outreach_paused, personalUiaTimestamp(change.until))
        is Change.Withdraw -> stringResource(R.string.outreach_withdraw) + "\n" + quietSummary(change.contact)
        Change.Stop -> stringResource(R.string.outreach_stop_confirm)
    }
    val summary = "$revision\n$description"
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmOutreach, summary)
    }) { Text(stringResource(R.string.owner_review)) }
}
