package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.isTraversalGroup
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.IntroAdmission
import uniffi.harw_mobile_ffi.checkOnboardingIntro

private const val FIRST_RUN_PREFS = "harw_first_run"
private const val FIRST_RUN_KEY = "done"

internal fun readFirstRunDone(context: Context): Boolean = try {
    context.getSharedPreferences(FIRST_RUN_PREFS, Context.MODE_PRIVATE).getBoolean(FIRST_RUN_KEY, false)
} catch (_: Exception) {
    true
}

internal fun markFirstRunDone(context: Context) {
    try {
        context.getSharedPreferences(FIRST_RUN_PREFS, Context.MODE_PRIVATE).edit().putBoolean(FIRST_RUN_KEY, true).apply()
    } catch (_: Exception) {
        // Ohne Speicher erscheint die Einrichtung beim nächsten Start erneut.
    }
}

/**
 * Erststart-Einrichtung (Kit: GuidedOnboarding): Weg zu Rechner, eigenem Provider oder lokalem Modell.
 * [ready] = die nötigen Prüfungen sind bestanden; [onSetUpWithAssistant] gibt es erst dann.
 */
@Composable
internal fun FirstRunScreen(
    ready: Boolean,
    onContinue: () -> Unit,
    onSetUpWithAssistant: (() -> Unit)?,
    onConnect: () -> Unit,
    onAssistant: () -> Unit,
    onProviders: () -> Unit,
    onLocalModels: () -> Unit,
    onSkip: () -> Unit,
) {
    Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 20.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val appName = stringResource(R.string.app_name)
            Text(
                stringResource(R.string.onboarding_title, appName),
                Modifier.semantics { heading() },
                style = MaterialTheme.typography.headlineSmall,
            )
            // This public, static slot is the only scope of the offline release.
            // Check the exact immutable value at the final Compose write.
            val intro = stringResource(R.string.onboarding_intro)
            val locale = stringResource(R.string.onboarding_intro_locale)
            val pin = BuildConfig.ONBOARDING_RELEASE
            val admission = try {
                checkOnboardingIntro(pin, locale, intro)
            } catch (_: LinkageError) {
                IntroAdmission.UNAVAILABLE
            }
            val allowed = when (admission) {
                IntroAdmission.NOT_INSTALLED -> pin.isEmpty()
                IntroAdmission.UNAVAILABLE -> false
                IntroAdmission.VERIFIED -> pin.isNotEmpty()
            }
            if (allowed) Text(intro, style = MaterialTheme.typography.bodyMedium)
            if (onSetUpWithAssistant != null) FirstRunOption(
                title = stringResource(R.string.system_setup_uia_title),
                detail = stringResource(R.string.system_setup_uia_detail),
            ) {
                Button(onClick = onSetUpWithAssistant, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.system_setup_uia_open), textAlign = TextAlign.Center)
                }
            }
            FirstRunOption(
                title = stringResource(R.string.system_setup_continue_title),
                detail = stringResource(R.string.system_setup_continue_detail),
            ) {
                OutlinedButton(onClick = onContinue, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.system_setup_continue), textAlign = TextAlign.Center)
                }
            }
            FirstRunOption(
                title = stringResource(R.string.onboarding_connect_title),
                detail = stringResource(R.string.onboarding_connect_detail, appName),
            ) {
                Button(onClick = onConnect, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.onboarding_connect_action), textAlign = TextAlign.Center)
                }
            }
            FirstRunOption(
                title = stringResource(R.string.uia_landing_first_run_title),
                detail = stringResource(R.string.uia_landing_first_run_detail),
            ) {
                OutlinedButton(onClick = onAssistant, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.uia_landing_first_run_action), textAlign = TextAlign.Center)
                }
            }
            FirstRunOption(
                title = stringResource(R.string.onboarding_provider_title),
                detail = stringResource(R.string.onboarding_provider_detail),
            ) {
                OutlinedButton(onClick = onProviders, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.onboarding_provider_action), textAlign = TextAlign.Center)
                }
            }
            FirstRunOption(
                title = stringResource(R.string.onboarding_local_title),
                detail = stringResource(R.string.onboarding_local_detail),
            ) {
                OutlinedButton(onClick = onLocalModels, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.onboarding_local_action), textAlign = TextAlign.Center)
                }
            }
            TextButton(onClick = onSkip) {
                Text(
                    stringResource(if (ready) R.string.system_setup_finish else R.string.onboarding_skip_action),
                    textAlign = TextAlign.Center,
                )
            }
        }
    }
}

@Composable
private fun FirstRunOption(title: String, detail: String, action: @Composable () -> Unit) {
    Column(
        Modifier.fillMaxWidth().semantics { isTraversalGroup = true },
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(title, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleSmall)
        Text(detail, style = MaterialTheme.typography.bodySmall)
        action()
    }
}
