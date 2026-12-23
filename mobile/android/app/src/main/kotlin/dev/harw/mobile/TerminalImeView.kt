package dev.harw.mobile

import android.content.Context
import android.graphics.Rect
import android.text.InputType
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager

internal fun TerminalModifiers.with(event: KeyEvent) = TerminalModifiers(
    ctrl = ctrl || event.isCtrlPressed,
    alt = alt || event.isAltPressed,
    shift = shift || event.isShiftPressed,
)

internal data class TerminalHardwareCharacter(val codePoint: Int, val modifiers: TerminalModifiers)

internal fun terminalHardwareCharacter(
    state: Int, latched: TerminalModifiers, unicodeAt: (Int) -> Int,
): TerminalHardwareCharacter {
    val ctrl = latched.ctrl || (state and KeyEvent.META_CTRL_MASK) != 0
    val shift = if (latched.shift) KeyEvent.META_SHIFT_ON else 0
    val layout = (state and (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK).inv()) or shift
    val base = unicodeAt(layout)
    val alternate = if (!ctrl && (state and KeyEvent.META_ALT_RIGHT_ON) != 0) {
        unicodeAt(layout or KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON)
    } else 0
    // Right Alt is AltGr when the keyboard map supplies an alternate glyph.
    val usesAltGr = alternate != 0 && alternate != base
    val alt = latched.alt || (state and KeyEvent.META_ALT_LEFT_ON) != 0 ||
        (!usesAltGr && (state and KeyEvent.META_ALT_MASK) != 0)
    val codePoint = if (usesAltGr) alternate else base
    return TerminalHardwareCharacter(codePoint, TerminalModifiers(ctrl = ctrl, alt = alt))
}

internal data class TerminalHardwareText(val text: String, val modifiers: TerminalModifiers)

/** Input endpoint for the PTY viewport, not a local editable command line. */
internal class TerminalImeView(
    context: Context,
    private val ownsWriter: () -> Boolean,
) : View(context) {
    private val sessions = TerminalImeSessions()
    private val deadKey = TerminalDeadKey(KeyCharacterMap::getDeadChar)
    private var hardwareDevice: Int? = null
    private var initialFocusPending = true
    private var rebindAfterWindowLoss = false
    private var keyboardRequest: (() -> Boolean)? = null
    private var composingKeyHandler: ((Int) -> Boolean?)? = null
    private val showKeyboard = Runnable {
        val current = keyboardRequest ?: return@Runnable
        if (!isAttachedToWindow || !current()) {
            keyboardRequest = null
            return@Runnable
        }
        if (!hasWindowFocus()) return@Runnable
        keyboardRequest = null
        if (hasFocus()) {
            context.getSystemService(InputMethodManager::class.java)
                ?.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    var onCommit: (String) -> Boolean = { false }
    var onDelete: (before: Int, after: Int) -> Boolean = { _, _ -> false }
    var onEnter: (composing: String) -> Boolean = { false }
    var onCompositionRejected: () -> Unit = {}
    var onHardwareKey: (KeyEvent) -> Boolean = { false }
    init {
        isFocusableInTouchMode = true
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    override fun onCheckIsTextEditor(): Boolean = true

    fun openKeyboard(current: () -> Boolean): Boolean {
        if (!isAttachedToWindow || !current()) return false
        initialFocusPending = false
        keyboardRequest = current
        return showKeyboardWhenFocused()
    }

    private fun showKeyboardWhenFocused(): Boolean {
        val current = keyboardRequest ?: return false
        // A dismissed dialog may still own window focus until Android hands it back.
        if (!hasWindowFocus()) return true
        if (!current() || !requestFocus()) {
            cancelKeyboardRequest()
            return false
        }
        removeCallbacks(showKeyboard)
        if (post(showKeyboard)) return true
        cancelKeyboardRequest()
        return false
    }

    private fun cancelKeyboardRequest() {
        keyboardRequest = null
        removeCallbacks(showKeyboard)
    }

    private fun focusNewWriter() {
        // Take editor focus for hardware keys without requesting the soft keyboard.
        if (initialFocusPending && isAttachedToWindow && hasWindowFocus() && ownsWriter() && requestFocus()) {
            initialFocusPending = false
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        focusNewWriter()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (hasWindowFocus) {
            if (rebindAfterWindowLoss && hasFocus() && ownsWriter()) {
                context.getSystemService(InputMethodManager::class.java)?.restartInput(this)
            }
            rebindAfterWindowLoss = false
            focusNewWriter()
            showKeyboardWhenFocused()
        } else {
            // A dialog can take window focus while the editor retains View
            // focus. Its old IME callbacks must remain invalid after return.
            rebindAfterWindowLoss = hasFocus()
            retireEditor()
            deadKey.clear()
        }
    }

    fun closeKeyboard() {
        initialFocusPending = false
        cancelKeyboardRequest()
        retireEditor()
        deadKey.clear()
        if (!hasFocus()) return
        context.getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(windowToken, 0)
        clearFocus()
    }

    override fun onFocusChanged(gainFocus: Boolean, direction: Int, previouslyFocusedRect: Rect?) {
        if (!gainFocus) {
            retireEditor()
            deadKey.clear()
            if (hasWindowFocus()) cancelKeyboardRequest()
        }
        super.onFocusChanged(gainFocus, direction, previouslyFocusedRect)
    }

    private fun retireEditor() {
        composingKeyHandler = null
        sessions.retire()
    }

    override fun onDetachedFromWindow() {
        closeKeyboard()
        onCommit = { false }
        onDelete = { _, _ -> false }
        onEnter = { false }
        onCompositionRejected = {}
        onHardwareKey = { false }
        super.onDetachedFromWindow()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (!hasWindowFocus() || !hasFocus() || !ownsWriter()) return super.onKeyDown(keyCode, event)
        // A rejected draft submission must not fall through to a bare hardware Return.
        if (composingKeyHandler?.invoke(keyCode) != null) return true
        return onHardwareKey(event) || super.onKeyDown(keyCode, event)
    }

    fun cancelHardwareAccent(deviceId: Int): Boolean = deadKey.clear() && hardwareDevice == deviceId

    /** Null leaves a key unhandled. An empty value is a handled dead key awaiting its base. */
    fun hardwareText(event: KeyEvent, latched: TerminalModifiers): TerminalHardwareText? {
        if (hardwareDevice != event.deviceId) {
            deadKey.clear()
            hardwareDevice = event.deviceId
        }
        val (unicode, keys) = terminalHardwareCharacter(
            KeyEvent.normalizeMetaState(event.metaState), latched, event::getUnicodeChar,
        )
        val canCompose = !keys.ctrl && !keys.alt
        if (!canCompose) deadKey.clear()
        if ((unicode and KeyCharacterMap.COMBINING_ACCENT) != 0) {
            val accent = unicode and KeyCharacterMap.COMBINING_ACCENT_MASK
            if (!canCompose || accent == 0 || !Character.isValidCodePoint(accent)) return null
            return TerminalHardwareText(deadKey.accent(accent), keys)
        }
        if (unicode == 0 || !Character.isValidCodePoint(unicode)) return null
        return TerminalHardwareText(deadKey.character(unicode), keys)
    }

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
            EditorInfo.IME_FLAG_NO_EXTRACT_UI
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        val draft = sessions.bind()
        val connection = object : BaseInputConnection(this, true) {
            private var compositionRejected = false

            private fun isCurrent(): Boolean =
                sessions.owns(draft) && isAttachedToWindow && hasFocus() && hasWindowFocus() && ownsWriter()

            private fun rejectComposition(): Boolean {
                draft.composing = ""
                compositionRejected = true
                onCompositionRejected()
                return true
            }

            override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
                if (!isCurrent()) return false
                deadKey.clear()
                // A shortened composition must never become a command when Enter follows.
                if (text.length > TerminalImeCompositionLimit) return rejectComposition()
                compositionRejected = false
                draft.composing = text.toString()
                return true
            }

            override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
                if (!isCurrent()) return false
                deadKey.clear()
                if (compositionRejected) {
                    if (text.isEmpty()) return true
                    if (text.length > TerminalImeCompositionLimit) return rejectComposition()
                    compositionRejected = false
                }
                val accepted = draft.submit(text.toString()) { it.isEmpty() || onCommit(it) }
                compositionRejected = !accepted && text.length > TerminalImeCompositionLimit
                return accepted
            }

            override fun finishComposingText(): Boolean {
                if (!isCurrent()) return false
                if (compositionRejected) return true
                return draft.composing.isEmpty() || draft.submit(admit = onCommit)
            }

            override fun closeConnection() {
                if (sessions.owns(draft)) retireEditor()
                super.closeConnection()
            }

            private fun deleteSurrounding(beforeLength: Int, afterLength: Int, inCodePoints: Boolean): Boolean {
                if (!isCurrent()) return false
                if (compositionRejected) return true
                val pending = draft.composing
                if (pending.isNotEmpty()) {
                    // This local draft ends at the cursor. No part of it has reached the PTY.
                    val end = if (inCodePoints) {
                        codePointDeletionStart(pending, beforeLength) ?: return true
                    } else {
                        val boundary = pending.length - beforeLength.coerceIn(0, pending.length)
                        if (boundary in 1 until pending.length &&
                            Character.isSurrogatePair(pending[boundary - 1], pending[boundary])
                        ) return true
                        boundary
                    }
                    draft.composing = pending.substring(0, end)
                } else {
                    return onDelete(beforeLength, afterLength)
                }
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean =
                deleteSurrounding(beforeLength, afterLength, inCodePoints = false)

            override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean =
                deleteSurrounding(beforeLength, afterLength, inCodePoints = true)

            private fun submitComposition(): Boolean {
                deadKey.clear()
                if (compositionRejected) {
                    onCompositionRejected()
                    return true
                }
                return draft.submit(admit = onEnter)
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                if (!isCurrent()) return false
                return submitComposition()
            }

            fun handleComposingKey(keyCode: Int): Boolean? {
                if (!isCurrent()) return null
                val key = when (keyCode) {
                    KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> TerminalKey.Enter
                    KeyEvent.KEYCODE_DEL -> TerminalKey.Backspace
                    KeyEvent.KEYCODE_FORWARD_DEL -> TerminalKey.Delete
                    else -> return null
                }
                return draft.handleKey(key, compositionRejected, ::submitComposition, ::deleteSurroundingTextInCodePoints)
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (!isCurrent()) return false
                when (event.keyCode) {
                    KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER,
                    KeyEvent.KEYCODE_DEL, KeyEvent.KEYCODE_FORWARD_DEL ->
                        if (event.action != KeyEvent.ACTION_DOWN) return true
                }
                // The editor owns this key even when the PTY queue rejected the draft.
                if (event.action == KeyEvent.ACTION_DOWN && handleComposingKey(event.keyCode) != null) return true
                return (event.action == KeyEvent.ACTION_DOWN && onHardwareKey(event)) || super.sendKeyEvent(event)
            }
        }
        composingKeyHandler = connection::handleComposingKey
        return connection
    }

    private companion object {
        fun codePointDeletionStart(text: String, count: Int): Int? {
            var start = text.length
            var remaining = count
            while (start > 0 && remaining > 0) {
                start--
                val trailing = text[start]
                if (Character.isSurrogate(trailing)) {
                    if (start == 0 || !Character.isSurrogatePair(text[start - 1], trailing)) return null
                    start--
                }
                remaining--
            }
            return start
        }
    }
}
