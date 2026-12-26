package dev.harw.mobile

import android.app.LocaleManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.SharedPreferences
import android.content.res.Configuration
import android.content.res.Resources
import android.os.Build
import android.os.LocaleList
import androidx.activity.ComponentActivity
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import java.util.Locale

private const val PrefUiLanguage = "app_ui_language"

/** An installation-local display choice, never a system, chat, prompt, or model locale. */
internal enum class HarwUiLanguage(val code: String, val autonym: String) {
    English("en", "English"),
    German("de", "Deutsch"),
    French("fr", "Français"),
    Spanish("es", "Español");

    val resourceLocales: List<Locale>
        get() = when (this) {
            English -> listOf(Locale.ENGLISH)
            else -> listOf(Locale.forLanguageTag(code), Locale.ENGLISH)
        }
}

internal sealed interface HarwUiLanguagePreference {
    data object FollowDevice : HarwUiLanguagePreference
    data class Explicit(val language: HarwUiLanguage) : HarwUiLanguagePreference

    fun resolve(devicePrimary: Locale?): HarwUiLanguage = when (this) {
        FollowDevice -> HarwUiLanguage.entries.firstOrNull { it.code == devicePrimary?.language }
            ?: HarwUiLanguage.English
        is Explicit -> language
    }

    companion object {
        fun restored(value: Any?): HarwUiLanguagePreference =
            HarwUiLanguage.entries.firstOrNull { it.code == value }?.let(::Explicit) ?: FollowDevice
    }
}

internal fun harwUiLanguagePreference(context: Context): HarwUiLanguagePreference =
    HarwUiLanguagePreference.restored(
        context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).all[PrefUiLanguage],
    )

internal fun setHarwUiLanguagePreference(context: Context, choice: HarwUiLanguagePreference) {
    val prefs = context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
    when (choice) {
        HarwUiLanguagePreference.FollowDevice -> if (prefs.contains(PrefUiLanguage)) {
            prefs.edit().remove(PrefUiLanguage).apply()
        }
        is HarwUiLanguagePreference.Explicit -> if (prefs.all[PrefUiLanguage] != choice.language.code) {
            // Persist explicitly even if the current device language happens to be identical.
            prefs.edit().putString(PrefUiLanguage, choice.language.code).apply()
        }
    }
}

internal fun effectiveHarwUiLanguage(context: Context): HarwUiLanguage {
    val system = if (Build.VERSION.SDK_INT >= 33) {
        context.getSystemService(LocaleManager::class.java)?.systemLocales
    } else null
    // Never read context.resources here: that may already carry this Activity's override.
    val locales = system ?: Resources.getSystem().configuration.locales
    val devicePrimary = if (locales.isEmpty) null else locales[0]
    return harwUiLanguagePreference(context).resolve(devicePrimary)
}

/** Services and notification channels follow the same explicit app locale as activities. */
internal fun Context.harwDisplayContext(language: HarwUiLanguage = effectiveHarwUiLanguage(this)): Context {
    val displayLanguage = Configuration().apply {
        fontScale = 0f
        setLocales(LocaleList(*language.resourceLocales.toTypedArray()))
    }
    return createConfigurationContext(displayLanguage)
}

internal const val PrefHideGestures = "hide_gesture_bar"

internal fun hideGestures(context: Context): Boolean =
    context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).getBoolean(PrefHideGestures, true)

internal fun hideHarwNavigation(
    enabled: Boolean, multiWindow: Boolean, bottomGestures: Int, buttonInsets: Int,
): Boolean = enabled && !multiWindow && bottomGestures > 0 && buttonInsets == 0

/** Shared by the main and additional session windows, including on Android 9–12. */
internal abstract class HarwLocaleActivity : ComponentActivity() {
    private var attachedLanguage = HarwUiLanguage.English
    private var changingLanguage = false
    private val languageListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (key == null || key == PrefUiLanguage) applyLanguageChange()
        if (key == null || key == PrefHideGestures) applyGesturePreference()
    }
    private val deviceLanguageListener = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == Intent.ACTION_LOCALE_CHANGED) applyLanguageChange()
        }
    }

    private var priorBarBehavior: Int? = null

    init {
        addOnMultiWindowModeChangedListener { window.decorView.post { applyGesturePreference() } }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) applyGesturePreference()
    }

    private fun applyGesturePreference() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || isDestroyed || isFinishing) return
        val decor = window.decorView
        val insets = ViewCompat.getRootWindowInsets(decor) ?: return
        // Use the stable insets so our own hide() cannot change the navigation mode we detect.
        val buttons = insets.getInsetsIgnoringVisibility(WindowInsetsCompat.Type.tappableElement())
        val bottomGestures = insets.getInsetsIgnoringVisibility(WindowInsetsCompat.Type.mandatorySystemGestures()).bottom
        val hide = hideHarwNavigation(
            hideGestures(this), isInMultiWindowMode, bottomGestures, maxOf(buttons.left, buttons.right, buttons.bottom),
        )
        val controls = WindowCompat.getInsetsController(window, decor)
        val nav = WindowInsetsCompat.Type.navigationBars()
        if (hide) {
            if (priorBarBehavior == null && !insets.isVisible(nav)) return
            if (priorBarBehavior == null) priorBarBehavior = controls.systemBarsBehavior
            controls.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controls.hide(nav)
        } else {
            // Restore only the bar that this activity hid. The terminal owns its own fullscreen mode.
            val previous = priorBarBehavior ?: return
            priorBarBehavior = null
            controls.systemBarsBehavior = previous
            controls.show(nav)
        }
    }

    override fun attachBaseContext(newBase: Context) {
        attachedLanguage = effectiveHarwUiLanguage(newBase)
        // A delta, not a copy of the current device configuration: do not lock font
        // scale, night mode, density, or other non-language configuration.
        super.attachBaseContext(newBase.harwDisplayContext(attachedLanguage))
    }

    override fun onStart() {
        super.onStart()
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(languageListener)
        ContextCompat.registerReceiver(
            this, deviceLanguageListener, IntentFilter(Intent.ACTION_LOCALE_CHANGED),
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        // A stopped second window was not listening while the choice changed.
        applyLanguageChange()
    }

    override fun onStop() {
        getSharedPreferences(UI_PREFS, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(languageListener)
        unregisterReceiver(deviceLanguageListener)
        super.onStop()
    }

    private fun applyLanguageChange() {
        if (!changingLanguage && !isFinishing && !isDestroyed && attachedLanguage != effectiveHarwUiLanguage(this)) {
            changingLanguage = true
            recreate()
        }
    }
}
