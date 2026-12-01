package dev.harw.mobile

/** A confirmation retains the exact catalog and source on which the user reviewed it. */
internal class OperatorCommandApprovals<C : Any> {
    class Approval<C : Any>(val source: Any, val catalog: C, val profileId: String)

    private var pending: Approval<C>? = null

    fun offer(source: Any, catalog: C, profileId: String): Approval<C> =
        Approval(source, catalog, profileId).also { pending = it }

    fun consume(approval: Approval<C>, source: Any, catalog: C): String? {
        if (pending !== approval || approval.source !== source || approval.catalog !== catalog) return null
        clear()
        return approval.profileId
    }

    fun clear() { pending = null }
}

internal fun visibleOperatorCommandArgument(value: String): String = buildString {
    var index = 0
    while (index < value.length) {
        val codePoint = value.codePointAt(index)
        when {
            codePoint == '"'.code || codePoint == '\\'.code -> append('\\').appendCodePoint(codePoint)
            Character.isISOControl(codePoint) || isOperatorCommandFormat(codePoint) ->
                append("\\u{").append(codePoint.toString(16)).append('}')
            else -> appendCodePoint(codePoint)
        }
        index += Character.charCount(codePoint)
    }
}

private fun isOperatorCommandFormat(codePoint: Int): Boolean =
    Character.getType(codePoint) == Character.FORMAT.toInt() ||
        codePoint in 0x2028..0x2029 || codePoint in 0xe0000..0xe007f

/** The command port passes sanitized display text here only after an explicit share action. */
internal fun operatorCommandReviewDraft(
    node: String, profile: String, stdout: String, stderr: String,
    stdoutTruncated: Boolean, stderrTruncated: Boolean,
): String = buildString {
    append("Untrusted operator command output\nSource: ").append(node)
    append("\nProfile: ").append(profile).append('\n')
    appendReviewChannel("stdout", stdout, stdoutTruncated)
    appendReviewChannel("stderr", stderr, stderrTruncated)
}

private fun StringBuilder.appendReviewChannel(channel: String, text: String, sourceTruncated: Boolean) {
    if (text.isEmpty() && !sourceTruncated) return
    val prefix = "│ "
    val literal = StringBuilder()
    var budget = 3 * 1024
    var index = 0
    var startOfLine = true
    while (index < text.length) {
        val codePoint = text.codePointAt(index)
        if (isOperatorCommandFormat(codePoint)) {
            index += Character.charCount(codePoint)
            continue
        }
        val chars = String(Character.toChars(codePoint))
        val cost = chars.toByteArray(Charsets.UTF_8).size + if (startOfLine) 4 else 0
        if (cost > budget) break
        if (startOfLine) literal.append(prefix)
        literal.append(chars)
        budget -= cost
        index += Character.charCount(codePoint)
        startOfLine = codePoint == '\n'.code
    }
    append('\n').append(channel)
    if (sourceTruncated || index < text.length) append(" (truncated)")
    append('\n').append(literal)
}
