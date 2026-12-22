package dev.harw.mobile

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance

// Keep text accents legible on each background; solid actions use the reference pink.
private val HarwLightAccent = Color(0xFF9B3059)
private val HarwActionPink = Color(0xFFFF80C2)
private val HarwActionInk = Color(0xFF2B0920)
private val HarwDarkAccent = HarwActionPink

// One meaning per colour, always together with an icon and words:
// red (error) = act now; amber (attention) = worth a look, or still catching up;
// green (tertiary) = working; neutral surfaces = information, past events, not available.
private val HarwLightAttention = Color(0xFFFFE7B8)
private val HarwLightOnAttention = Color(0xFF4A3200)
private val HarwDarkAttention = Color(0xFF3A2C10)
private val HarwDarkOnAttention = Color(0xFFFFDFA3)

private val HarwLight = lightColorScheme(
    primary = HarwLightAccent,
    onPrimary = Color.White,
    primaryContainer = Color(0xFFF9DFE9),
    onPrimaryContainer = Color(0xFF542037),
    secondary = Color(0xFF835167),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFF4E2EA),
    onSecondaryContainer = Color(0xFF4A2839),
    // Tertiary is reserved for healthy connection indicators.
    tertiary = Color(0xFF2E6655),
    onTertiary = Color.White,
    tertiaryContainer = Color(0xFFD5ECE2),
    onTertiaryContainer = Color(0xFF123D30),
    background = Color(0xFFF7F6F7),
    onBackground = Color(0xFF232226),
    surface = Color(0xFFF7F6F7),
    onSurface = Color(0xFF232226),
    surfaceVariant = Color(0xFFE9E6EA),
    onSurfaceVariant = Color(0xFF544D55),
    surfaceContainerLowest = Color.White,
    surfaceContainerLow = Color(0xFFF2F0F2),
    surfaceContainer = Color(0xFFECE9ED),
    surfaceContainerHigh = Color(0xFFE6E2E7),
    surfaceContainerHighest = Color(0xFFE0DCE1),
    surfaceTint = HarwLightAccent,
    inverseSurface = Color(0xFF313034),
    inverseOnSurface = Color(0xFFF3F0F3),
    inversePrimary = HarwDarkAccent,
    outline = Color(0xFF8B7180),
    outlineVariant = Color(0xFFD9CDD3),
)

private val HarwDark = darkColorScheme(
    primary = HarwDarkAccent,
    onPrimary = HarwActionInk,
    primaryContainer = Color(0xFF421E36),
    onPrimaryContainer = Color(0xFFFFDBEF),
    secondary = Color(0xFFD7A5B9),
    onSecondary = Color(0xFF432634),
    secondaryContainer = Color(0xFF382639),
    onSecondaryContainer = Color(0xFFFFDEE9),
    // Keep connection health distinct from brand accents.
    tertiary = Color(0xFFA8DDC1),
    onTertiary = Color(0xFF10372D),
    tertiaryContainer = Color(0xFF172D25),
    onTertiaryContainer = Color(0xFFC4F0E0),
    background = Color(0xFF0E0D11),
    onBackground = Color(0xFFFFF5F9),
    surface = Color(0xFF0E0D11),
    onSurface = Color(0xFFFFF5F9),
    surfaceVariant = Color(0xFF29202D),
    onSurfaceVariant = Color(0xFFC6B7C5),
    surfaceContainerLowest = Color(0xFF0A090D),
    surfaceContainerLow = Color(0xFF151218),
    surfaceContainer = Color(0xFF19161E),
    surfaceContainerHigh = Color(0xFF221B27),
    surfaceContainerHighest = Color(0xFF2E2532),
    surfaceTint = HarwDarkAccent,
    inverseSurface = Color(0xFFE6E2E7),
    inverseOnSurface = Color(0xFF313034),
    inversePrimary = HarwLightAccent,
    outline = Color(0xFFA88D9C),
    outlineVariant = Color(0xFF463746),
)

/** Opaque action fill: floating controls must cover the list underneath. */
internal fun ColorScheme.harwAccentButtonContainer(enabled: Boolean): Color =
    if (enabled) HarwActionPink else surfaceContainerHighest

internal fun ColorScheme.harwAccentButtonContent(enabled: Boolean): Color =
    if (enabled) HarwActionInk else onSurfaceVariant

/** Amber: worth a look, or still catching up. Never used for "act now". */
internal val ColorScheme.harwAttentionContainer: Color
    get() = if (surface.luminance() > 0.5f) HarwLightAttention else HarwDarkAttention

internal val ColorScheme.harwOnAttentionContainer: Color
    get() = if (surface.luminance() > 0.5f) HarwLightOnAttention else HarwDarkOnAttention

/**
 * Maps the theme preference from SettingsHub PREF_THEME to a dark-mode override.
 * Values: "system" (or anything else) -> null (follow the system), "light" -> false, "dark" -> true.
 */
internal fun themeDarkOverride(pref: String): Boolean? = when (pref) {
    "light" -> false
    "dark" -> true
    else -> null
}

@Composable
internal fun HarwTheme(dark: Boolean? = null, content: @Composable () -> Unit) {
    MaterialTheme(colorScheme = if (dark ?: isSystemInDarkTheme()) HarwDark else HarwLight, content = content)
}
