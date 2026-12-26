package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ClaudeLocal
import uniffi.harw_mobile_ffi.ClaudeLocalStatus
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ProviderStore

/** Id der Provider-Route, die `ClaudeLocal` im App-Home anlegt. */
private const val CLAUDE_ROUTE = "claude"

private fun claudeError(context: Context, error: Exception): String =
    (error as? MobileException)?.message ?: context.getString(R.string.provider_screen_claude_failed)

/**
 * "Claude" im Standalone-Modus: Anmeldung mit dem Claude-Abo auf dem Telefon (Code aus dem Browser
 * einfügen oder Setup-Token), Modellwahl und Abmelden. Das Token liegt im Android-Keystore.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ClaudeDirectCard(providers: ProviderStore, onOpenConnection: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val local = remember { ClaudeLocal(context.filesDir.path, AndroidPlatformKeystore(context.applicationContext)) }
    var status by remember { mutableStateOf<ClaudeLocalStatus?>(null) }
    var busy by remember { mutableStateOf(false) }
    var message by remember { mutableStateOf<String?>(null) }
    var notice by remember { mutableStateOf<String?>(null) }
    var pastedCode by remember { mutableStateOf("") }
    var pastedToken by remember { mutableStateOf("") }
    var models by remember { mutableStateOf<List<String>>(emptyList()) }
    var modelQuery by remember { mutableStateOf("") }
    var confirmSignOut by remember { mutableStateOf(false) }

    suspend fun reload() {
        status = withContext(Dispatchers.IO) { local.status() }
    }

    LaunchedEffect(Unit) {
        try {
            reload()
        } catch (e: Exception) {
            message = claudeError(context, e)
        }
    }

    fun launchOp(block: suspend () -> Unit) {
        if (busy) return
        busy = true
        message = null
        notice = null
        scope.launch {
            try {
                block()
                reload()
            } catch (e: Exception) {
                message = claudeError(context, e)
            }
            busy = false
        }
    }

    val linked = status?.linked == true
    Surface(tonalElevation = 2.dp, shape = MaterialTheme.shapes.medium, modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.provider_screen_claude_title), style = MaterialTheme.typography.titleMedium)
            Text(
                stringResource(R.string.provider_screen_claude_intro),
                style = MaterialTheme.typography.bodyMedium,
            )
            message?.let { StatusMessage(it, error = true) }
            notice?.let { StatusMessage(it) }

            val current = status
            if (current != null && linked) {
                Text(stringResource(R.string.provider_screen_claude_connected), style = MaterialTheme.typography.bodyMedium)
                if (current.active && current.model.isNotEmpty()) {
                    Text(stringResource(R.string.provider_screen_active_model, current.model), color = MaterialTheme.colorScheme.primary)
                } else {
                    Text(stringResource(R.string.provider_screen_no_model_active), style = MaterialTheme.typography.labelMedium)
                }
            } else if (current != null) {
                Text(stringResource(R.string.provider_screen_not_signed_in), style = MaterialTheme.typography.bodyMedium)
            }

            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(
                    enabled = !busy && status != null,
                    onClick = {
                        launchOp {
                            val url = withContext(Dispatchers.IO) { local.beginSignIn() }
                            if (openInBrowser(context, url)) {
                                notice = context.getString(R.string.provider_screen_claude_browser_code)
                            } else {
                                message = context.getString(R.string.provider_screen_claude_no_browser)
                            }
                        }
                    },
                ) {
                    Text(stringResource(if (linked) {
                        R.string.provider_screen_sign_in_again
                    } else {
                        R.string.provider_screen_claude_sign_in
                    }))
                }
                if (linked) {
                    OutlinedButton(
                        enabled = !busy,
                        onClick = {
                            launchOp {
                                models = withContext(Dispatchers.IO) { local.listModels() }
                                modelQuery = ""
                                if (models.isEmpty()) {
                                    notice = context.getString(R.string.provider_screen_no_models)
                                }
                            }
                        },
                    ) { Text(stringResource(R.string.provider_screen_load_models)) }
                    TextButton(enabled = !busy, onClick = { confirmSignOut = true }) { Text(stringResource(R.string.provider_screen_sign_out)) }
                }
            }

            if (status?.signInPending == true) {
                OutlinedTextField(
                    value = pastedCode,
                    onValueChange = { pastedCode = it.trim().take(4096) },
                    label = { Text(stringResource(R.string.provider_screen_claude_code_label)) },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    modifier = Modifier.fillMaxWidth(),
                )
                Button(
                    enabled = !busy && pastedCode.isNotEmpty(),
                    onClick = {
                        val code = pastedCode
                        launchOp {
                            withContext(Dispatchers.IO) { local.completeSignIn(code) }
                            pastedCode = ""
                            notice = context.getString(R.string.provider_screen_claude_connected_pick)
                        }
                    },
                ) { Text(stringResource(R.string.provider_screen_claude_complete)) }
            }

            if (!linked) {
                OutlinedTextField(
                    value = pastedToken,
                    onValueChange = { pastedToken = it.trim().take(8192) },
                    label = { Text(stringResource(R.string.provider_screen_claude_token_label)) },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedButton(
                    enabled = !busy && pastedToken.isNotEmpty(),
                    onClick = {
                        val token = pastedToken
                        launchOp {
                            withContext(Dispatchers.IO) { local.linkToken(token) }
                            pastedToken = ""
                            notice = context.getString(R.string.provider_screen_claude_connected_pick)
                        }
                    },
                ) { Text(stringResource(R.string.provider_screen_claude_save_token)) }
            }

            if (linked) {
                SubscriptionModelPicker(
                    models = models,
                    query = modelQuery,
                    onQueryChange = { modelQuery = it },
                    activeModel = if (status?.active == true) status?.model else null,
                    enabled = !busy,
                    onPick = { id ->
                        launchOp {
                            withContext(Dispatchers.IO) { providers.activateDeviceRoute(CLAUDE_ROUTE, id) }
                            notice = context.getString(R.string.provider_screen_model_is_active, id)
                        }
                    },
                )
            }
            TextButton(onClick = onOpenConnection) { Text(stringResource(R.string.provider_screen_connect_computer_instead)) }
        }
    }

    if (confirmSignOut) {
        AlertDialog(
            onDismissRequest = { confirmSignOut = false },
            title = { Text(stringResource(R.string.provider_screen_claude_sign_out_title)) },
            text = { Text(stringResource(R.string.provider_screen_claude_sign_out_body)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmSignOut = false
                        launchOp {
                            withContext(Dispatchers.IO) { local.unlink() }
                            models = emptyList()
                            notice = context.getString(R.string.provider_screen_signed_out_here)
                        }
                    },
                ) { Text(stringResource(R.string.provider_screen_sign_out)) }
            },
            dismissButton = { TextButton(onClick = { confirmSignOut = false }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}
