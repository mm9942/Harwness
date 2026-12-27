package dev.harw.mobile

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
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
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ChatgptLocal
import uniffi.harw_mobile_ffi.ChatgptLocalStatus
import uniffi.harw_mobile_ffi.ChatgptProviderCredential
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ProviderStore

/** Id der Provider-Route, die `ChatgptLocal.link` im App-Home anlegt. */
private const val CHATGPT_ROUTE = "chatgpt"
private const val CHATGPT_MODEL_LIMIT = 40

private fun chatgptHostId(context: Context): String {
    val prefs = context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
    prefs.getString("chatgpt_local_host", null)?.let { return it }
    val created = "urn:uuid:" + UUID.randomUUID()
    prefs.edit().putString("chatgpt_local_host", created).apply()
    return created
}

private fun chatgptError(context: Context, error: Exception): String = when (error) {
    is SiwcFailure -> context.getString(R.string.provider_screen_chatgpt_failed)
    is MobileException.Denied -> context.getString(R.string.provider_screen_chatgpt_denied)
    is MobileException -> error.message ?: context.getString(R.string.provider_screen_chatgpt_failed)
    else -> context.getString(R.string.provider_screen_chatgpt_failed)
}

/**
 * "ChatGPT direkt" im Standalone-Modus: Anmeldung mit dem ChatGPT-Abo auf dem Telefon,
 * Modellwahl und Abmelden. Die Zugangsdaten liegen im Android-Keystore (Slot `chatgpt-direct`).
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ChatgptDirectCard(providers: ProviderStore) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val local = remember { ChatgptLocal(context.filesDir.path, AndroidPlatformKeystore(context.applicationContext)) }
    var status by remember { mutableStateOf<ChatgptLocalStatus?>(null) }
    var busy by remember { mutableStateOf(false) }
    var phase by remember { mutableStateOf<String?>(null) }
    var message by remember { mutableStateOf<String?>(null) }
    var notice by remember { mutableStateOf<String?>(null) }
    var models by remember { mutableStateOf<List<String>>(emptyList()) }
    var modelQuery by remember { mutableStateOf("") }
    var confirmSignOut by remember { mutableStateOf(false) }
    var signInJob by remember { mutableStateOf<Job?>(null) }

    suspend fun reload() {
        status = withContext(Dispatchers.IO) { local.status() }
    }

    LaunchedEffect(Unit) {
        try {
            reload()
        } catch (e: Exception) {
            message = chatgptError(context, e)
        }
    }

    fun signIn(newAccount: Boolean) {
        if (busy) return
        busy = true
        message = null
        notice = null
        signInJob = scope.launch {
            try {
                val current = status
                val returning = if (newAccount || current?.linked != true) null else current
                val tokens = signInWithChatgpt(
                    hostId = chatgptHostId(context),
                    returningClient = returning?.clientId,
                    expectedSubject = returning?.subject,
                    openBrowser = { url ->
                        try {
                            context.startActivity(
                                Intent(Intent.ACTION_VIEW, Uri.parse(url))
                                    .addCategory(Intent.CATEGORY_BROWSABLE)
                                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                            )
                            phase = context.getString(R.string.provider_screen_browser_opened)
                        } catch (_: ActivityNotFoundException) {
                            throw SiwcFailure("No web browser is available to sign in to ChatGPT.")
                        }
                    },
                    onVerifying = { phase = context.getString(R.string.provider_screen_chatgpt_verifying) },
                    failureText = { id, _ -> context.getString(id) },
                )
                phase = context.getString(R.string.provider_screen_connecting_account)
                status = withContext(Dispatchers.IO) {
                    local.link(
                        ChatgptProviderCredential(
                            tokens.clientId, tokens.accessToken, tokens.refreshToken, tokens.idToken,
                            tokens.scope, tokens.expiresAt, tokens.earliestRefreshAt,
                            tokens.identity.subject, tokens.identity.email,
                        ),
                    )
                }
                notice = context.getString(R.string.provider_screen_chatgpt_connected_pick)
            } catch (e: CancellationException) {
                notice = context.getString(R.string.provider_screen_sign_in_cancelled)
                throw e
            } catch (e: Exception) {
                message = if (e is SiwcFailure && e.message?.contains("No web browser") == true) {
                    context.getString(R.string.provider_screen_chatgpt_no_browser)
                } else {
                    chatgptError(context, e)
                }
            } finally {
                phase = null
                busy = false
                signInJob = null
            }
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
                message = chatgptError(context, e)
            }
            busy = false
        }
    }

    val linked = status?.linked == true
    Surface(tonalElevation = 2.dp, shape = MaterialTheme.shapes.medium, modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.provider_screen_chatgpt_direct), style = MaterialTheme.typography.titleMedium)
            Text(
                stringResource(R.string.provider_screen_chatgpt_intro),
                style = MaterialTheme.typography.bodyMedium,
            )
            message?.let { StatusMessage(it, error = true) }
            notice?.let { StatusMessage(it) }
            phase?.let { StatusMessage(it) }

            val current = status
            if (current != null && linked) {
                val account = current.email ?: stringResource(R.string.provider_screen_chatgpt_account)
                Text(
                    stringResource(
                        if (current.needsReauth) {
                            R.string.provider_screen_chatgpt_needs_reauth
                        } else {
                            R.string.provider_screen_connected_account
                        },
                        account,
                    ),
                    style = MaterialTheme.typography.bodyMedium,
                )
                if (current.active && current.model.isNotEmpty()) {
                    Text(stringResource(R.string.provider_screen_active_model, current.model), color = MaterialTheme.colorScheme.primary)
                } else {
                    Text(stringResource(R.string.provider_screen_no_model_active), style = MaterialTheme.typography.labelMedium)
                }
            } else if (current != null) {
                Text(stringResource(R.string.provider_screen_not_signed_in), style = MaterialTheme.typography.bodyMedium)
            }

            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (signInJob != null) {
                    OutlinedButton(onClick = { signInJob?.cancel() }) { Text(stringResource(R.string.common_cancel)) }
                } else {
                    Button(enabled = !busy && status != null, onClick = { signIn(newAccount = false) }) {
                        Text(stringResource(when {
                            !linked -> R.string.provider_screen_chatgpt_sign_in
                            status?.needsReauth == true -> R.string.provider_screen_chatgpt_retry
                            else -> R.string.provider_screen_sign_in_again
                        }))
                    }
                    if (linked) {
                        OutlinedButton(enabled = !busy, onClick = { signIn(newAccount = true) }) { Text(stringResource(R.string.provider_screen_chatgpt_other_account)) }
                        OutlinedButton(
                            enabled = !busy && status?.needsReauth != true,
                            onClick = {
                                launchOp {
                                    models = withContext(Dispatchers.IO) { local.listModels() }
                                    modelQuery = ""
                                    if (models.isEmpty()) {
                                        notice = context.getString(R.string.provider_screen_chatgpt_no_models)
                                    }
                                }
                            },
                        ) { Text(stringResource(R.string.provider_screen_load_models)) }
                        TextButton(enabled = !busy, onClick = { confirmSignOut = true }) { Text(stringResource(R.string.provider_screen_sign_out)) }
                    }
                }
            }

            if (linked && status?.needsReauth != true) {
                OutlinedTextField(
                    value = modelQuery,
                    onValueChange = { modelQuery = it.trim().take(256) },
                    label = {
                        Text(stringResource(if (models.isEmpty()) {
                            R.string.provider_screen_model_id
                        } else {
                            R.string.provider_screen_model_search_or_id
                        }))
                    },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                val shown = models.filter { it.contains(modelQuery, ignoreCase = true) }
                if (models.isNotEmpty()) {
                    Text(
                        pluralStringResource(
                            R.plurals.provider_screen_models_shown,
                            models.size,
                            shown.size,
                            models.size,
                        ),
                        style = MaterialTheme.typography.labelMedium,
                    )
                }
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    shown.take(CHATGPT_MODEL_LIMIT).forEach { id ->
                        FilterChip(
                            selected = status?.active == true && status?.model == id,
                            enabled = !busy,
                            onClick = {
                                launchOp {
                                    withContext(Dispatchers.IO) { providers.activateDeviceRoute(CHATGPT_ROUTE, id) }
                                    notice = context.getString(R.string.provider_screen_model_is_active, id)
                                }
                            },
                            label = { Text(id) },
                        )
                    }
                }
                if (modelQuery.isNotEmpty() && modelQuery !in models) {
                    OutlinedButton(
                        enabled = !busy,
                        onClick = {
                            val id = modelQuery
                            launchOp {
                                withContext(Dispatchers.IO) { providers.activateDeviceRoute(CHATGPT_ROUTE, id) }
                                notice = context.getString(R.string.provider_screen_model_is_active, id)
                            }
                        },
                    ) { Text(stringResource(R.string.provider_screen_use_model, modelQuery)) }
                }
            }
        }
    }

    if (confirmSignOut) {
        AlertDialog(
            onDismissRequest = { confirmSignOut = false },
            title = { Text(stringResource(R.string.provider_screen_chatgpt_sign_out_title)) },
            text = {
                Text(stringResource(R.string.provider_screen_chatgpt_sign_out_body))
            },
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
