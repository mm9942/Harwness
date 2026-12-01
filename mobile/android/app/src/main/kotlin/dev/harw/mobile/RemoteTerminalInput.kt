package dev.harw.mobile

internal class RemoteTerminalInputGate<T : Any> {
    class Ticket<T : Any>(val window: T, val epoch: ULong, val lease: ULong)

    private var active: Ticket<T>? = null
    private var acknowledged = false

    fun focus(window: T, epoch: ULong, lease: ULong): Ticket<T> = Ticket(window, epoch, lease).also {
        acknowledged = false
        active = it
    }

    fun displayed(ticket: Ticket<T>): Boolean {
        if (active !== ticket) return false
        acknowledged = true
        return true
    }

    fun permits(ticket: Ticket<T>): Boolean = active === ticket && acknowledged

    fun clear(expected: Ticket<T>? = null) {
        if (expected != null && active !== expected) return
        active = null
        acknowledged = false
    }
}

internal enum class TerminalKey { Escape, Tab, Enter, Backspace, Up, Down, Right, Left, Home, End, Delete, PageUp, PageDown }

internal fun remoteTerminalKey(key: TerminalKey, applicationCursor: Boolean): String {
    val cursor = if (applicationCursor) "\u001bO" else "\u001b["
    return when (key) {
        TerminalKey.Escape -> "\u001b"
        TerminalKey.Tab -> "\t"
        TerminalKey.Enter -> "\r"
        TerminalKey.Backspace -> "\u007f"
        TerminalKey.Up -> "${cursor}A"
        TerminalKey.Down -> "${cursor}B"
        TerminalKey.Right -> "${cursor}C"
        TerminalKey.Left -> "${cursor}D"
        TerminalKey.Home -> "${cursor}H"
        TerminalKey.End -> "${cursor}F"
        TerminalKey.Delete -> "\u001b[3~"
        TerminalKey.PageUp -> "\u001b[5~"
        TerminalKey.PageDown -> "\u001b[6~"
    }
}

internal fun remoteTerminalInput(text: String, ctrl: Boolean = false, alt: Boolean = false): ByteArray? {
    val bound = 16 * 1024
    if (text.isEmpty() || text.length > bound) return null
    val input = if (ctrl) {
        val key = text.singleOrNull()?.uppercaseChar() ?: return null
        if (key !in '@'..'_' && key != '?') return null
        (if (key == '?') 127 else key.code and 31).toChar().toString()
    } else text
    val payload = if (alt) "\u001b$input" else input
    return payload.toByteArray(Charsets.UTF_8).takeIf { it.size <= bound }
}

internal data class TerminalModifiers(
    val ctrl: Boolean = false,
    val alt: Boolean = false,
    val shift: Boolean = false,
)

internal fun terminalTypedText(text: String, keys: TerminalModifiers): ByteArray? {
    val shifted = if (keys.shift && text.length == 1 && text[0] in 'a'..'z') text.uppercase() else text
    return remoteTerminalInput(shifted, keys.ctrl, keys.alt)
}

internal fun terminalSpecialKey(key: TerminalKey, applicationCursor: Boolean, keys: TerminalModifiers): ByteArray? {
    val modifier = 1 + (if (keys.shift) 1 else 0) + (if (keys.alt) 2 else 0) + (if (keys.ctrl) 4 else 0)
    val navigation = when (key) {
        TerminalKey.Up -> "A"
        TerminalKey.Down -> "B"
        TerminalKey.Right -> "C"
        TerminalKey.Left -> "D"
        TerminalKey.Home -> "H"
        TerminalKey.End -> "F"
        else -> null
    }
    val numbered = when (key) {
        TerminalKey.Delete -> 3
        TerminalKey.PageUp -> 5
        TerminalKey.PageDown -> 6
        else -> null
    }
    val code = when {
        modifier > 1 && navigation != null -> "\u001b[1;$modifier$navigation"
        modifier > 1 && numbered != null -> "\u001b[$numbered;$modifier~"
        key == TerminalKey.Tab && keys.shift -> "\u001b[Z"
        key == TerminalKey.Backspace && keys.ctrl -> "\b"
        else -> remoteTerminalKey(key, applicationCursor)
    }
    return remoteTerminalInput(code, alt = keys.alt && (navigation == null && numbered == null))
}
