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
