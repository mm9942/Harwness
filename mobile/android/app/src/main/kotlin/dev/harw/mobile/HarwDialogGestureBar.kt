package dev.harw.mobile

import android.app.Activity
import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.view.View
import android.view.ViewTreeObserver
import android.view.Window
import android.view.accessibility.AccessibilityManager
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.material3.AlertDialog
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/** A Compose dialog that follows the app's gesture bar preference in its own window. */
@Composable
internal fun HarwDialog(
    onDismissRequest: () -> Unit,
    properties: DialogProperties = DialogProperties(),
    content: @Composable () -> Unit,
) {
    Dialog(onDismissRequest = onDismissRequest, properties = properties) {
        HarwDialogGestureBar()
        content()
    }
}

/** Material alert dialog with the app's gesture bar preference. */
@Composable
internal fun HarwAlertDialog(
    onDismissRequest: () -> Unit,
    confirmButton: @Composable () -> Unit,
    modifier: Modifier = Modifier,
    dismissButton: (@Composable () -> Unit)? = null,
    icon: (@Composable () -> Unit)? = null,
    title: (@Composable () -> Unit)? = null,
    text: (@Composable () -> Unit)? = null,
    properties: DialogProperties = DialogProperties(),
) {
    AlertDialog(
        onDismissRequest = onDismissRequest,
        confirmButton = {
            HarwDialogGestureBar()
            confirmButton()
        },
        modifier = modifier,
        dismissButton = dismissButton,
        icon = icon,
        title = title,
        text = text,
        properties = properties,
    )
}

/**
 * Call once inside a dialog's content. Material dialogs can call it from an
 * existing slot. In-window content and popups have no dialog Window to update.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun HarwDialogGestureBar() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
    val activity = LocalActivity.current ?: return
    val view = LocalView.current
    val window = remember(view) {
        generateSequence(view) { it.parent as? View }
            .filterIsInstance<DialogWindowProvider>()
            .firstOrNull()
            ?.window
    } ?: return
    if (window === activity.window) return

    val configuration = LocalConfiguration.current
    val multiWindow = remember(activity, configuration) { activity.isInMultiWindowMode }
    val imeVisible = WindowInsets.isImeVisible
    val bars = remember(activity, view, window) { DialogGestureBar(activity, view, window) }
    DisposableEffect(bars) {
        bars.start()
        onDispose { bars.close() }
    }
    SideEffect { bars.update(multiWindow = multiWindow, imeVisible = imeVisible) }
}

internal fun hideHarwDialogNavigation(
    enabled: Boolean,
    multiWindow: Boolean,
    bottomGestures: Int,
    buttonInsets: Int,
    touchExploration: Boolean,
    imeVisible: Boolean,
): Boolean = !touchExploration && !imeVisible &&
    hideHarwNavigation(enabled, multiWindow, bottomGestures, buttonInsets)

internal enum class DialogGestureBarAction { None, Hide, Restore }

internal fun dialogGestureBarAction(
    allowed: Boolean,
    focused: Boolean,
    visible: Boolean,
    owned: Boolean,
    gainedFocus: Boolean,
): DialogGestureBarAction = when {
    !allowed && owned -> DialogGestureBarAction.Restore
    allowed && focused && ((!owned && visible) || (owned && gainedFocus)) ->
        DialogGestureBarAction.Hide
    else -> DialogGestureBarAction.None
}

private class DialogGestureBar(
    private val activity: Activity,
    private val view: View,
    private val window: Window,
) : View.OnAttachStateChangeListener {
    private val prefs = activity.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
    private val accessibility = activity.getSystemService(AccessibilityManager::class.java)
    private var observer: ViewTreeObserver? = null
    private var previousBehavior: Int? = null
    private var multiWindow = activity.isInMultiWindowMode
    private var imeVisible = false
    private val navigation = WindowInsetsCompat.Type.navigationBars()

    private val preferenceListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (key == null || key == PrefHideGestures) apply()
    }
    private val touchExplorationListener = AccessibilityManager.TouchExplorationStateChangeListener { apply() }
    private val focusListener = ViewTreeObserver.OnWindowFocusChangeListener { focused ->
        if (focused) apply(gainedFocus = true)
    }
    // A window can gain focus before its first insets. Retry the initial hide
    // when they arrive, without hiding again on layouts caused by a user swipe.
    private val layoutListener = ViewTreeObserver.OnGlobalLayoutListener { apply() }

    fun start() {
        prefs.registerOnSharedPreferenceChangeListener(preferenceListener)
        accessibility?.addTouchExplorationStateChangeListener(touchExplorationListener)
        view.addOnAttachStateChangeListener(this)
        if (view.isAttachedToWindow) onViewAttachedToWindow(view)
    }

    fun close() {
        prefs.unregisterOnSharedPreferenceChangeListener(preferenceListener)
        accessibility?.removeTouchExplorationStateChangeListener(touchExplorationListener)
        view.removeOnAttachStateChangeListener(this)
        onViewDetachedFromWindow(view)
    }

    override fun onViewAttachedToWindow(view: View) {
        observer = view.viewTreeObserver.also {
            it.addOnWindowFocusChangeListener(focusListener)
            it.addOnGlobalLayoutListener(layoutListener)
        }
    }

    override fun onViewDetachedFromWindow(view: View) {
        observer?.takeIf { it.isAlive }?.let {
            it.removeOnWindowFocusChangeListener(focusListener)
            it.removeOnGlobalLayoutListener(layoutListener)
        }
        observer = null
        restore()
    }

    fun update(multiWindow: Boolean, imeVisible: Boolean) {
        this.multiWindow = multiWindow
        this.imeVisible = imeVisible
        apply()
    }

    private fun apply(gainedFocus: Boolean = false) {
        if (!view.isAttachedToWindow || activity.isFinishing || activity.isDestroyed) return
        val insets = ViewCompat.getRootWindowInsets(view)
        val buttons = insets?.getInsetsIgnoringVisibility(WindowInsetsCompat.Type.tappableElement())
        val bottomGestures =
            insets?.getInsetsIgnoringVisibility(WindowInsetsCompat.Type.mandatorySystemGestures())?.bottom ?: 0
        val allowed = hideHarwDialogNavigation(
            enabled = hideGestures(activity),
            multiWindow = multiWindow || activity.isInMultiWindowMode,
            bottomGestures = bottomGestures,
            buttonInsets = buttons?.run { maxOf(left, right, bottom) } ?: 0,
            touchExploration = accessibility?.isTouchExplorationEnabled == true,
            imeVisible = imeVisible || insets?.isVisible(WindowInsetsCompat.Type.ime()) == true,
        )
        when (dialogGestureBarAction(
            allowed = allowed,
            focused = view.hasWindowFocus(),
            visible = insets?.isVisible(navigation) == true,
            owned = previousBehavior != null,
            gainedFocus = gainedFocus,
        )) {
            DialogGestureBarAction.None -> Unit
            DialogGestureBarAction.Hide -> {
                val controls = WindowCompat.getInsetsController(window, window.decorView)
                if (previousBehavior == null) previousBehavior = controls.systemBarsBehavior
                controls.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                controls.hide(navigation)
            }
            DialogGestureBarAction.Restore -> restore()
        }
    }

    private fun restore() {
        val behavior = previousBehavior ?: return
        previousBehavior = null
        val controls = WindowCompat.getInsetsController(window, window.decorView)
        controls.systemBarsBehavior = behavior
        controls.show(navigation)
    }
}
