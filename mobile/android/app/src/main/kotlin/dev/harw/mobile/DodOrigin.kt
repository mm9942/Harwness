package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodFindingAttribution
import uniffi.harw_mobile_ffi.MobileDodOrigin

/** A fact the server established. [value] is safe to show as it is. */
internal data class DodOriginFact(val kind: String, val value: String, val derived: Boolean)

/** Facts that are missing for the same reason. A null reason was not given. */
internal data class DodOriginGap(val kinds: List<String>, val reason: String?)

internal data class DodOriginRows(val known: List<DodOriginFact>, val missing: List<DodOriginGap>)

private val dodOriginOrder = listOf(
    "process", "service", "container", "user", "bind_address", "port", "protocol", "remote_address", "path", "host",
    "sensor",
)

/**
 * Makes control and direction characters visible, in the same form the server uses. Everything else
 * stays as it is, a backslash too, so values the server already escaped are not changed again.
 */
internal fun dodVisibleText(value: String): String = buildString {
    var index = 0
    while (index < value.length) {
        val codePoint = value.codePointAt(index)
        val hidden = Character.isISOControl(codePoint) || Character.getType(codePoint) == Character.FORMAT.toInt() ||
            codePoint in 0x2028..0x2029 || codePoint in 0xe0000..0xe007f
        if (hidden) append("\\u{").append(codePoint.toString(16).padStart(4, '0')).append('}')
        else appendCodePoint(codePoint)
        index += Character.charCount(codePoint)
    }
}

/** The command as visible text. A blank one is missing. */
internal fun MobileDodFindingAttribution.visibleCommand(): String? =
    command?.takeUnless(String::isBlank)?.let(::dodVisibleText)

/** Null for a kind this app does not know: the caller then shows the raw value. */
@StringRes
internal fun dodOriginKindLabel(kind: String): Int? = when (kind) {
    "process" -> R.string.dod_origin_process
    "service" -> R.string.dod_origin_service
    "container" -> R.string.dod_origin_container
    "user" -> R.string.dod_origin_user
    "bind_address" -> R.string.dod_origin_bind_address
    "port" -> R.string.dod_origin_port
    "protocol" -> R.string.dod_origin_protocol
    "remote_address" -> R.string.dod_origin_remote_address
    "path" -> R.string.dod_origin_path
    "host" -> R.string.dod_origin_host
    "sensor" -> R.string.dod_origin_sensor
    "unknown" -> R.string.dod_origin_other
    else -> null
}

/**
 * The facts in reading order. Null when the server sent none: the caller then uses the attribution.
 * Only an observed or derived value counts as known, and no fact is filled in from another one.
 */
internal fun dodOriginRows(origin: MobileDodOrigin?): DodOriginRows? {
    val facts = origin?.facts?.takeUnless { it.isEmpty() } ?: return null
    val known = mutableListOf<DodOriginFact>()
    val missing = linkedMapOf<String?, MutableSet<String>>()
    val sorted = facts.sortedBy { fact ->
        dodOriginOrder.indexOf(fact.kind).let { if (it < 0) dodOriginOrder.size else it }
    }
    for (fact in sorted) {
        val value = fact.value?.takeUnless(String::isBlank)
        if (value != null && (fact.certainty == "observed" || fact.certainty == "derived")) {
            known += DodOriginFact(fact.kind, dodVisibleText(value), derived = fact.certainty == "derived")
        } else {
            missing.getOrPut(fact.reason) { linkedSetOf() } += fact.kind
        }
    }
    return DodOriginRows(known, missing.map { (reason, kinds) -> DodOriginGap(kinds.toList(), reason) })
}

/** The few facts that name the source on a card. Empty when none of them is known. */
internal fun dodOriginHeadline(rows: DodOriginRows): List<DodOriginFact> {
    fun first(kind: String) = rows.known.firstOrNull { it.kind == kind }
    val program = first("process") ?: first("service") ?: first("container")
    return listOfNotNull(program, first("user"), first("port"), first("remote_address"), first("path"))
        .ifEmpty { listOfNotNull(first("sensor") ?: first("host")) }
}

/** What a search can find. A missing fact adds nothing. */
internal fun dodOriginSearchValues(
    origin: MobileDodOrigin?, attribution: MobileDodFindingAttribution?,
): List<String> = dodOriginRows(origin)?.known?.map { it.value }
    ?: listOfNotNull(attribution?.visibleCommand(), attribution?.uid?.toString())

@Composable
private fun dodOriginLabel(kind: String): String =
    dodOriginKindLabel(kind)?.let { stringResource(it) } ?: dodVisibleText(kind)

/** The isolate marks keep right-to-left text in a value from reordering the text around it. */
@Composable
private fun dodOriginItem(kind: String, value: String): String =
    stringResource(R.string.dod_origin_item, dodOriginLabel(kind), "\u2068$value\u2069")

/** One line for a card. */
@Composable
internal fun dodOriginLine(origin: MobileDodOrigin?, fallbackAttribution: MobileDodFindingAttribution?): String {
    val rows = dodOriginRows(origin)
    if (rows != null) {
        val headline = dodOriginHeadline(rows)
        if (headline.isEmpty()) return stringResource(R.string.dod_origin_line_unknown)
        return headline.map { dodOriginItem(it.kind, it.value) }.joinToString(" · ")
    }
    val command = fallbackAttribution?.visibleCommand()?.let { dodOriginItem("process", it) }
    // A uid of zero is root, not a missing value.
    val user = fallbackAttribution?.uid?.let {
        dodOriginItem("user", stringResource(R.string.dod_origin_user_number, it.toString()))
    }
    val parts = listOfNotNull(command, user)
    return if (parts.isEmpty()) stringResource(R.string.dod_origin_line_not_reported) else parts.joinToString(" · ")
}

/** Goes inside a [DodCard] and brings no outer margin. [rule] is the raw rule id. */
@Composable
internal fun DodOriginBlock(
    origin: MobileDodOrigin?, fallbackAttribution: MobileDodFindingAttribution?,
    modifier: Modifier = Modifier, rule: String? = null,
) {
    val rows = dodOriginRows(origin)
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(
            stringResource(R.string.dod_origin_title), Modifier.semantics { heading() },
            style = MaterialTheme.typography.titleSmall,
        )
        if (rows != null) DodOriginKnown(rows.known) else if (fallbackAttribution != null) {
            DodFactRow(stringResource(R.string.dod_origin_process), fallbackAttribution.visibleCommand())
            DodFactRow(
                stringResource(R.string.dod_origin_user),
                fallbackAttribution.uid?.let { stringResource(R.string.dod_origin_user_number, it.toString()) },
            )
        }
        if (rule != null) {
            val title = dodRuleTitle(rule)?.let { stringResource(it) }
            val raw = dodVisibleText(rule)
            DodFactRow(stringResource(R.string.dod_origin_rule), title ?: raw, raw.takeIf { title != null })
        }
        // Without facts the server may be older or may have left them out, so the text names no cause.
        if (rows == null) Text(stringResource(R.string.dod_origin_no_more), style = MaterialTheme.typography.bodySmall)
        rows?.missing?.forEach { gap ->
            val reason = gap.reason
            val sentence = dodReasonText(reason)?.let { stringResource(it) }
                ?: reason?.let(::dodVisibleText) ?: stringResource(R.string.dod_look_reason_other)
            val labels = gap.kinds.map { dodOriginLabel(it) }.joinToString(", ")
            Text(
                stringResource(R.string.dod_origin_missing, labels, sentence),
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}

@Composable
private fun DodOriginKnown(known: List<DodOriginFact>) {
    known.forEach { fact ->
        val certainty = stringResource(if (fact.derived) R.string.dod_origin_derived else R.string.dod_origin_observed)
        // Only the notation is explained. No other address is interpreted.
        val everyAddress = fact.kind == "bind_address" && (fact.value == "0.0.0.0" || fact.value == "::")
        val note = if (everyAddress) {
            certainty + "\n" + stringResource(R.string.dod_origin_all_addresses)
        } else certainty
        DodFactRow(dodOriginLabel(fact.kind), fact.value, note)
    }
    if (known.any { it.kind == "port" } && known.any { it.kind == "user" }) {
        Text(stringResource(R.string.dod_origin_port_owner), style = MaterialTheme.typography.bodySmall)
    }
}
