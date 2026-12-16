package dev.harw.mobile

import android.content.Context
import android.graphics.Typeface
import android.os.SystemClock
import android.util.TypedValue
import android.view.ActionMode
import android.view.Gravity
import android.view.Menu
import android.view.MenuItem
import android.view.MotionEvent
import android.view.inputmethod.InputMethodManager
import android.widget.TextView

/** A read-only snapshot. Android owns selection handles and the text action menu. */
internal class TerminalSelectableText(
    context: Context,
    rowHeight: Int,
    fontSize: Float,
    private val allowed: () -> Boolean,
) : TextView(context) {
    var onClose: () -> Unit = {}
    private var selectionMode: ActionMode? = null

    init {
        setTextIsSelectable(true)
        setHorizontallyScrolling(true)
        setTextSize(TypedValue.COMPLEX_UNIT_SP, fontSize)
        typeface = Typeface.MONOSPACE
        includeFontPadding = false
        textDirection = TEXT_DIRECTION_LTR
        gravity = Gravity.TOP or Gravity.START
        setPadding(0, 0, 0, 0)
        setLineHeight(rowHeight)
        // The Compose terminal behind this view paints the exact styled cells.
        setBackgroundColor(android.graphics.Color.TRANSPARENT)
        setTextColor(android.graphics.Color.TRANSPARENT)
        highlightColor = 0x665ac7f5
        customSelectionActionModeCallback = object : ActionMode.Callback {
            override fun onCreateActionMode(mode: ActionMode, menu: Menu): Boolean {
                if (!allowed()) return false
                selectionMode = mode
                return true
            }

            override fun onPrepareActionMode(mode: ActionMode, menu: Menu): Boolean = false

            override fun onActionItemClicked(mode: ActionMode, item: MenuItem): Boolean {
                if (allowed()) return false
                mode.finish()
                return true
            }

            override fun onDestroyActionMode(mode: ActionMode) {
                selectionMode = null
                post { onClose() }
            }
        }
    }

    fun startSelection(x: Float, y: Float) {
        if (!allowed() || !isAttachedToWindow || !requestFocus()) {
            onClose()
            return
        }
        context.getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(windowToken, 0)
        val time = SystemClock.uptimeMillis()
        sendTouch(time, MotionEvent.ACTION_DOWN, x, y)
        performLongClick(x, y)
        sendTouch(time, MotionEvent.ACTION_UP, x, y)
    }

    private fun sendTouch(time: Long, action: Int, x: Float, y: Float) {
        val event = MotionEvent.obtain(time, SystemClock.uptimeMillis(), action, x, y, 0)
        try { onTouchEvent(event) } finally { event.recycle() }
    }

    override fun onTextContextMenuItem(id: Int): Boolean =
        if (allowed()) super.onTextContextMenuItem(id) else {
            selectionMode?.finish()
            false
        }

    fun release() {
        onClose = {}
        selectionMode?.finish()
        text = ""
    }
}
