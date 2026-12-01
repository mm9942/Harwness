package dev.harw.mobile

import android.content.Context
import android.text.InputType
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

/** Input endpoint for the PTY viewport, not a local editable command line. */
internal class TerminalImeView(context: Context) : View(context) {
    var onCommit: (String) -> Unit = {}
    var onBackspace: () -> Unit = {}
    var onEnter: () -> Unit = {}
    var onHardwareKey: (KeyEvent) -> Boolean = { false }
    init {
        isFocusableInTouchMode = true
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    override fun onCheckIsTextEditor(): Boolean = true

    fun openKeyboard() {
        if (!isAttachedToWindow || !requestFocus()) return
        val imm = context.getSystemService(InputMethodManager::class.java)
        post {
            if (isAttachedToWindow && hasFocus()) imm?.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    override fun onDetachedFromWindow() {
        onCommit = {}
        onBackspace = {}
        onEnter = {}
        onHardwareKey = { false }
        super.onDetachedFromWindow()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        onHardwareKey(event) || super.onKeyDown(keyCode, event)

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
            EditorInfo.IME_FLAG_NO_EXTRACT_UI
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        return object : BaseInputConnection(this, true) {
            private var pending = ""

            override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
                pending = text.toString().take(INPUT_LIMIT)
                return true
            }

            override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
                if (!isAttachedToWindow || !hasFocus()) return false
                pending = ""
                if (text.isNotEmpty()) onCommit(text.toString())
                return true
            }

            override fun finishComposingText(): Boolean {
                pending = ""
                return true
            }

            override fun closeConnection() {
                pending = ""
                super.closeConnection()
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                if (!isAttachedToWindow || !hasFocus()) return false
                if (pending.isNotEmpty()) {
                    // Android has not committed this segment to the PTY yet.
                    val count = pending.codePointCount(0, pending.length)
                    val removed = beforeLength.coerceIn(0, count)
                    pending = pending.substring(0, pending.offsetByCodePoints(0, count - removed))
                } else {
                    repeat(beforeLength.coerceIn(0, MAX_DELETE)) { onBackspace() }
                    repeat(afterLength.coerceIn(0, MAX_DELETE)) {
                        onHardwareKey(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_FORWARD_DEL))
                    }
                }
                return true
            }

            override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean =
                deleteSurroundingText(beforeLength, afterLength)

            override fun performEditorAction(actionCode: Int): Boolean {
                if (!isAttachedToWindow || !hasFocus()) return false
                val composing = pending
                pending = ""
                if (composing.isNotEmpty()) onCommit(composing)
                onEnter()
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean =
                if (event.action == KeyEvent.ACTION_DOWN && isAttachedToWindow && hasFocus() && onHardwareKey(event)) true
                else super.sendKeyEvent(event)
        }
    }

    private companion object {
        const val INPUT_LIMIT = 1024
        const val MAX_DELETE = 32
    }
}
