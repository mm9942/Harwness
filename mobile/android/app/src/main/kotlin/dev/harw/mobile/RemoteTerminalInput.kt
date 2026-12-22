package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

/** Local presentation authority; the service's attachment has a separate lifetime. */
internal class TerminalPresentationOwner {
    var presenter by mutableStateOf<Any?>(null)
        private set
    var focused = false
        private set

    fun bind(owner: Any) {
        presenter = owner
        focused = false
    }

    fun focus(owner: Any, focused: Boolean): Boolean {
        if (presenter !== owner || this.focused == focused) return false
        this.focused = focused
        return true
    }

    fun release(owner: Any): Boolean {
        if (presenter !== owner) return false
        presenter = null
        focused = false
        return true
    }
}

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

internal const val TerminalImeCompositionLimit = 1024

internal class TerminalImeSessions {
    class Draft {
        var composing = ""

        fun submit(text: String = composing, admit: (String) -> Boolean): Boolean {
            val accepted = admit(text)
            composing = if (accepted || text.length > TerminalImeCompositionLimit) "" else text
            return accepted
        }

        fun handleKey(
            key: TerminalKey,
            rejected: Boolean,
            submit: () -> Boolean,
            delete: (before: Int, after: Int) -> Boolean,
        ): Boolean? {
            if (!rejected && composing.isEmpty()) return null
            return when (key) {
                TerminalKey.Enter -> submit()
                TerminalKey.Backspace -> rejected || delete(1, 0)
                TerminalKey.Delete -> rejected || delete(0, 1)
                else -> null
            }
        }
    }

    private var active: Draft? = null

    fun bind(): Draft = Draft().also {
        retire()
        active = it
    }

    fun owns(draft: Draft): Boolean = active === draft

    fun retire(draft: Draft? = active) {
        if (draft == null || !owns(draft)) return
        draft.composing = ""
        active = null
    }
}

internal class TerminalDeadKey(private val combine: (Int, Int) -> Int) {
    private var pending: Int? = null

    fun accent(value: Int): String {
        val previous = pending
        pending = value.takeUnless { it == previous }
        return previous?.let { String(Character.toChars(it)) }.orEmpty()
    }

    fun character(value: Int): String {
        val accent = pending
        pending = null
        if (accent == null) return String(Character.toChars(value))
        val composed = combine(accent, value)
        if (composed != 0) return String(Character.toChars(composed))
        return String(Character.toChars(accent)) + String(Character.toChars(value))
    }

    fun clear(): Boolean {
        val hadAccent = pending != null
        pending = null
        return hadAccent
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

private const val MaxTerminalInputBytes = 16 * 1024

internal fun remoteTerminalInput(text: String, ctrl: Boolean = false, alt: Boolean = false): ByteArray? {
    if (text.isEmpty() || text.length > MaxTerminalInputBytes) return null
    val input = if (ctrl) {
        val key = text.singleOrNull()?.uppercaseChar() ?: return null
        // Space and @ both become NUL with Ctrl.
        if (key !in '@'..'_' && key != '?' && key != ' ') return null
        (if (key == '?') 127 else key.code and 31).toChar().toString()
    } else text
    val payload = if (alt) "\u001b$input" else input
    return payload.toByteArray(Charsets.UTF_8).takeIf { it.size <= MaxTerminalInputBytes }
}

internal data class TerminalModifiers(
    val ctrl: Boolean = false,
    val alt: Boolean = false,
    val shift: Boolean = false,
)

internal enum class TerminalModifier { Ctrl, Alt, Shift }

internal enum class TerminalModifierState { Off, Once, Locked }

internal const val TerminalModifierLockMillis = 500L

/** Accessory modifiers: one tap arms the next key, a second quick tap locks until the next tap. */
internal data class TerminalModifierLatch(
    val ctrl: TerminalModifierState = TerminalModifierState.Off,
    val alt: TerminalModifierState = TerminalModifierState.Off,
    val shift: TerminalModifierState = TerminalModifierState.Off,
    private val lastTap: TerminalModifier? = null,
    private val lastTapAt: Long = 0L,
) {
    val keys: TerminalModifiers
        get() = TerminalModifiers(
            ctrl = ctrl != TerminalModifierState.Off,
            alt = alt != TerminalModifierState.Off,
            shift = shift != TerminalModifierState.Off,
        )

    fun state(modifier: TerminalModifier): TerminalModifierState = when (modifier) {
        TerminalModifier.Ctrl -> ctrl
        TerminalModifier.Alt -> alt
        TerminalModifier.Shift -> shift
    }

    fun tapped(modifier: TerminalModifier, now: Long): TerminalModifierLatch {
        val next = when (state(modifier)) {
            TerminalModifierState.Off -> TerminalModifierState.Once
            TerminalModifierState.Once ->
                if (lastTap == modifier && now - lastTapAt in 0L..TerminalModifierLockMillis) {
                    TerminalModifierState.Locked
                } else TerminalModifierState.Off
            TerminalModifierState.Locked -> TerminalModifierState.Off
        }
        return changed(modifier, next).copy(lastTap = modifier, lastTapAt = now)
    }

    fun locked(modifier: TerminalModifier): TerminalModifierLatch =
        changed(modifier, TerminalModifierState.Locked).copy(lastTap = null)

    /** After an accepted key: a pending modifier is used up, a locked one stays. */
    fun consumed(): TerminalModifierLatch =
        copy(ctrl = ctrl.consumed(), alt = alt.consumed(), shift = shift.consumed(), lastTap = null)

    private fun changed(modifier: TerminalModifier, next: TerminalModifierState) = when (modifier) {
        TerminalModifier.Ctrl -> copy(ctrl = next)
        TerminalModifier.Alt -> copy(alt = next)
        TerminalModifier.Shift -> copy(shift = next)
    }

    private fun TerminalModifierState.consumed() =
        if (this == TerminalModifierState.Once) TerminalModifierState.Off else this
}

/** Accessory keys that repeat while held. */
internal val TerminalKey.repeats: Boolean
    get() = when (this) {
        TerminalKey.Up, TerminalKey.Down, TerminalKey.Left, TerminalKey.Right,
        TerminalKey.Backspace, TerminalKey.Delete, TerminalKey.PageUp, TerminalKey.PageDown -> true
        TerminalKey.Escape, TerminalKey.Tab, TerminalKey.Enter, TerminalKey.Home, TerminalKey.End -> false
    }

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

internal fun terminalImeEnter(
    composing: String,
    keys: TerminalModifiers,
    held: TerminalModifiers = TerminalModifiers(),
): ByteArray? {
    if (composing.isEmpty()) return terminalSpecialKey(TerminalKey.Enter, applicationCursor = false, keys = keys)
    val text = terminalTypedText(composing, keys) ?: return null
    try {
        // Composition consumes the accessory modifiers before Return. Only locked ones remain.
        val enter = terminalSpecialKey(TerminalKey.Enter, applicationCursor = false, keys = held) ?: return null
        if (text.size + enter.size > MaxTerminalInputBytes) return null
        return text.copyOf(text.size + enter.size).also { enter.copyInto(it, text.size) }
    } finally {
        text.fill(0)
    }
}

private const val MaxImeDelete = 32

/** One already received IME edit, in terminal key order. */
internal fun terminalImeDeletion(
    before: Int,
    after: Int,
    keys: TerminalModifiers,
    held: TerminalModifiers = TerminalModifiers(),
): ByteArray? {
    val backspaces = before.coerceIn(0, MaxImeDelete)
    val deletes = after.coerceIn(0, MaxImeDelete)
    if (backspaces == 0 && deletes == 0) return null
    val first = if (backspaces > 0) TerminalKey.Backspace else TerminalKey.Delete
    val prefix = terminalSpecialKey(first, applicationCursor = false, keys = keys) ?: return null
    if (backspaces + deletes == 1) return prefix
    // The first key of the edit consumes the accessory modifiers. Only locked ones remain.
    val remainingBackspaces = if (backspaces > 0) backspaces - 1 else 0
    val remainingDeletes = if (backspaces > 0) deletes else deletes - 1
    val backspace = terminalSpecialKey(TerminalKey.Backspace, applicationCursor = false, keys = held) ?: return null
    val delete = terminalSpecialKey(TerminalKey.Delete, applicationCursor = false, keys = held) ?: return null
    val edit = prefix.copyOf(prefix.size + backspace.size * remainingBackspaces + delete.size * remainingDeletes)
    var end = prefix.size
    fun append(key: ByteArray) {
        key.copyInto(edit, end)
        end += key.size
    }
    repeat(remainingBackspaces) { append(backspace) }
    repeat(remainingDeletes) { append(delete) }
    prefix.fill(0)
    return edit
}
