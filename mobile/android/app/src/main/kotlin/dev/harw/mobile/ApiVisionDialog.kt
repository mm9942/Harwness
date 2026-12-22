package dev.harw.mobile

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.PersistableBundle
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import kotlin.math.roundToInt
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ApiVisionChoice
import uniffi.harw_mobile_ffi.ApiVisionStatus as ApiVisionNativeStatus

internal const val ApiVisionParallelismPref = "api_vision_parallelism"

/**
 * Standalone descriptions. Does not receive a chat ID, prompt, transcript or draft.
 * [preferred] (route, model) only preselects an entry and grants nothing.
 */
@Composable
internal fun ApiVisionDialog(
    isCurrent: () -> Boolean,
    onClose: () -> Unit,
    onUseLocal: (() -> Unit)? = null,
    fallbackInvite: ConfiguredVisionFallbackInvite? = null,
    preferred: Pair<String, String>? = null,
) {
    // Keep the selection that opened this dialog, not a later rerender's
    // project, route generation, or profile.
    val ownerCurrent = remember { isCurrent }
    if (!ownerCurrent()) return
    val context = LocalContext.current
    val prefs = remember(context) { context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE) }
    val scope = rememberCoroutineScope()
    val evidenceStore = remember(context) { ApiVisionEvidenceStore(context) }
    var routeSet by remember(context) { mutableStateOf<AppApiVisionRouteSet?>(null) }
    val choices = routeSet?.choices
    var choice by remember(context) { mutableStateOf<ApiVisionChoice?>(null) }
    var refs by remember { mutableStateOf<List<Uri>>(emptyList()) }
    var loadFailed by remember { mutableStateOf(false) }
    var checkingRoute by remember { mutableStateOf(false) }
    var routeNotice by remember { mutableStateOf<String?>(null) }
    var parallelism by remember { mutableIntStateOf(apiVisionConfiguredParallelism(prefs.all[ApiVisionParallelismPref])) }
    var started by remember { mutableStateOf(false) }
    var stopped by remember { mutableStateOf(false) }
    var finished by remember { mutableStateOf(false) }
    var usingFallback by remember(fallbackInvite) { mutableStateOf(fallbackInvite != null) }
    var fallbackOfferInvalid by remember { mutableStateOf(false) }
    var job by remember { mutableStateOf<Job?>(null) }
    var batch by remember { mutableStateOf<ApiVisionBatchProgress?>(null) }
    val results = remember { mutableStateMapOf<Int, ApiVisionStatus>() }
    val running = started && !finished && !stopped
    val fallback = if (started && finished && !stopped && !usingFallback && !fallbackOfferInvalid &&
        results.values.any {
            it == ApiVisionStatus.Unavailable || it == ApiVisionStatus.BillingBlocked ||
                it == ApiVisionStatus.ThrottleUnresolved || it is ApiVisionStatus.Refused
        }
    ) {
        routeSet?.let { readApiVisionFallback(prefs, it) }
            ?.takeUnless { sameVisionDestination(it, choice) }
    } else null

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia()) { picked ->
        if (ownerCurrent() && !started && !checkingRoute && picked.isNotEmpty()) {
            refs = appendApiVisionRefs(refs, picked)
        }
    }

    LaunchedEffect(context, fallbackInvite) {
        try {
            val verified = appApiVisionRoutes(context)
            if (!ownerCurrent()) return@LaunchedEffect
            routeSet = verified
            val initial = initialApiVisionChoice(
                verified.choices, verified.profileKey, fallbackInvite,
                fallbackInvite?.let { readLocalVisionApiFallback(prefs, verified) },
                preferred, readApiVisionDefault(prefs, verified),
            )
            choice = initial
            if (fallbackInvite != null) {
                routeNotice = context.getString(
                    if (initial != null) R.string.vision_dialog_api_fallback_reselect
                    else R.string.vision_dialog_api_fallback_changed,
                )
            }
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            loadFailed = true
        }
    }

    fun stop() {
        stopped = true
        job?.cancel()
    }

    fun close() {
        if (running) stop() else job?.cancel()
        onClose()
    }

    fun openFallback(candidate: ApiVisionChoice) {
        val prior = routeSet ?: return
        if (!ownerCurrent() || checkingRoute || running || !finished || stopped || usingFallback || candidate != fallback) return
        checkingRoute = true
        routeNotice = null
        job = scope.launch {
            try {
                val fresh = appApiVisionRoutes(context)
                if (!ownerCurrent()) return@launch
                if (prior.profileKey != fresh.profileKey || candidate != readApiVisionFallback(prefs, fresh)) {
                    fallbackOfferInvalid = true
                    routeNotice = context.getString(R.string.vision_dialog_api_fallback_stale)
                    return@launch
                }
                // Re-open only after the user clicks, without carrying any URI, bitmap, result,
                // network job, or proof of consent from the old batch into the new one.
                routeSet = fresh
                refs = emptyList()
                results.clear()
                batch = null
                started = false
                finished = false
                parallelism = apiVisionConfiguredParallelism(prefs.all[ApiVisionParallelismPref])
                choice = candidate
                usingFallback = true
                routeNotice = context.getString(R.string.vision_dialog_api_fallback_pick_new)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                routeNotice = context.getString(R.string.vision_dialog_api_fallback_unverified)
            } finally {
                checkingRoute = false
            }
        }
    }

    AlertDialog(
        onDismissRequest = ::close,
        title = { Text(stringResource(R.string.vision_dialog_api_title)) },
        text = {
            LazyColumn(
                Modifier.heightIn(max = 460.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                item {
                    Text(stringResource(R.string.vision_dialog_api_intro))
                }
                item {
                    Text(stringResource(R.string.vision_dialog_api_privacy))
                }
                if (loadFailed) {
                    item { Text(stringResource(R.string.vision_dialog_api_routes_failed)) }
                } else if (choices == null) {
                    item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
                } else if (choices.isNullOrEmpty()) {
                    item { Text(stringResource(R.string.vision_dialog_api_routes_empty)) }
                }
                if (onUseLocal != null && !running && !checkingRoute) {
                    item {
                        TextButton(onClick = { if (ownerCurrent()) onUseLocal() }) { Text(stringResource(R.string.vision_dialog_api_use_local)) }
                        Text(
                            stringResource(R.string.vision_dialog_api_use_local_note),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
                if (checkingRoute) item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
                routeNotice?.let { notice -> item { Text(notice, color = MaterialTheme.colorScheme.error) } }
                if (fallback != null) {
                    item {
                        Text(stringResource(R.string.vision_dialog_api_saved_alternative, fallback.routeId, fallback.modelId))
                        Text(fallback.endpoint, style = MaterialTheme.typography.bodySmall)
                        Text(
                            stringResource(R.string.vision_dialog_api_alternative_replaces),
                            style = MaterialTheme.typography.bodySmall,
                        )
                        TextButton(enabled = !checkingRoute, onClick = { openFallback(fallback) }) {
                            Text(stringResource(R.string.vision_dialog_api_alternative_new_selection))
                        }
                    }
                }
                if (!started) {
                    val available = if (usingFallback) choices.orEmpty().filter { it == choice } else choices.orEmpty()
                    if (available.isNotEmpty()) {
                        item {
                            Column(Modifier.selectableGroup()) {
                                Text(
                                    if (usingFallback) stringResource(R.string.vision_dialog_api_chosen_alternative)
                                    else stringResource(R.string.vision_dialog_provider_and_model),
                                    style = MaterialTheme.typography.titleSmall,
                                )
                                for (option in available) {
                                    Row(
                                        Modifier.fillMaxWidth()
                                            .selectable(
                                                selected = choice == option,
                                                enabled = !checkingRoute && !usingFallback,
                                                onClick = { choice = option; routeNotice = null },
                                                role = Role.RadioButton,
                                            ).padding(vertical = 6.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    ) {
                                        RadioButton(selected = choice == option, onClick = null)
                                        Column {
                                            Text("${option.routeId} · ${option.modelId}")
                                            Text(option.endpoint, style = MaterialTheme.typography.bodySmall)
                                            Text(
                                                stringResource(
                                                    if (option.stream) R.string.vision_dialog_api_streaming
                                                    else R.string.vision_dialog_api_synchronous,
                                                ),
                                                style = MaterialTheme.typography.bodySmall,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                    item {
                        Text(stringResource(R.string.vision_dialog_api_parallelism, parallelism))
                        val selected = choice
                        val profile = routeSet?.profileKey
                        val recommended = if (selected != null && profile != null) {
                            evidenceStore.recommendation(profile, selected)
                        } else null
                        if (recommended != null) {
                            Text(
                                pluralStringResource(
                                    R.plurals.vision_dialog_api_recommendation, recommended, recommended,
                                ),
                                style = MaterialTheme.typography.bodySmall,
                            )
                            if (recommended != parallelism) {
                                TextButton(enabled = !checkingRoute, onClick = { parallelism = recommended }) {
                                    Text(stringResource(R.string.vision_dialog_api_use_recommended, recommended))
                                }
                            }
                        }
                        Slider(
                            value = parallelism.toFloat(),
                            enabled = !checkingRoute,
                            onValueChange = { parallelism = it.roundToInt() },
                            onValueChangeFinished = { prefs.edit().putInt(ApiVisionParallelismPref, parallelism).apply() },
                            valueRange = ApiVisionMinParallelism.toFloat()..ApiVisionMaxParallelism.toFloat(),
                            steps = ApiVisionMaxParallelism - ApiVisionMinParallelism - 1,
                        )
                        val workers = apiVisionWorkerCount(parallelism, refs.size)
                        Text(pluralStringResource(R.plurals.vision_dialog_api_workers, workers, workers))
                        TextButton(
                            enabled = !checkingRoute && (!usingFallback || choice != null),
                            onClick = {
                                picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                            },
                        ) { Text(stringResource(R.string.vision_dialog_api_pick_images, refs.size)) }
                    }
                } else {
                    item {
                        choice?.let { Text("${it.routeId} · ${it.modelId} · ${it.endpoint}") }
                        val states = results.values.toList()
                        val completed = states.count { it is ApiVisionStatus.Caption }
                        val failed = states.count {
                            it == ApiVisionStatus.Unreadable || it == ApiVisionStatus.Unavailable ||
                                it == ApiVisionStatus.BillingBlocked || it == ApiVisionStatus.ThrottleUnresolved ||
                                it is ApiVisionStatus.Refused
                        }
                        val skipped = states.count { it == ApiVisionStatus.NotSent }
                        val settled = completed + failed + skipped
                        Text(
                            stringResource(
                                R.string.vision_dialog_api_counts,
                                settled, refs.size, completed, failed, skipped,
                            ),
                        )
                        if (running) {
                            val preparing = states.count { it == ApiVisionStatus.Preparing }
                            val retryQueued = states.count { it is ApiVisionStatus.RetryQueued }
                            val queued = refs.size - states.size
                            Text(stringResource(R.string.vision_dialog_api_queue_counts, queued, preparing, retryQueued))
                        }
                        batch?.let { progress ->
                            Text(
                                if (running) {
                                    stringResource(
                                        R.string.vision_dialog_api_batch_limits_active,
                                        progress.configured, progress.effective, progress.active,
                                    )
                                } else {
                                    stringResource(
                                        R.string.vision_dialog_api_batch_limits,
                                        progress.configured, progress.effective,
                                    )
                                },
                            )
                            when (progress.pause) {
                                ApiVisionPause.Billing ->
                                    Text(stringResource(R.string.vision_dialog_api_pause_billing))
                                ApiVisionPause.RetryWaitExceeded ->
                                    Text(stringResource(R.string.vision_dialog_api_pause_retry_budget))
                                null -> if (running && progress.coolingDown) {
                                    Text(stringResource(R.string.vision_dialog_api_cooling_down))
                                } else Unit
                            }
                        }
                        if (running) {
                            LinearProgressIndicator(
                                progress = { settled.toFloat() / refs.size.coerceAtLeast(1) },
                                modifier = Modifier.fillMaxWidth(),
                            )
                        }
                        if (stopped) Text(stringResource(R.string.vision_dialog_api_stopped_note))
                    }
                }
                itemsIndexed(refs, key = { _, ref -> ref.toString() }) { index, ref ->
                    Column {
                        Text(stringResource(R.string.live_chat_image, index + 1), style = MaterialTheme.typography.titleSmall)
                        if (!started) {
                            TextButton(enabled = !checkingRoute, onClick = {
                                refs = refs.filterNot { it == ref }
                            }) { Text(stringResource(R.string.vision_dialog_api_remove_image, index + 1)) }
                        } else {
                            when (val status = results[index]) {
                                is ApiVisionStatus.Caption -> {
                                    SelectionContainer { Text(status.text) }
                                    TextButton(onClick = { copyVisionCaption(context, index, status.text) }) {
                                        Text(stringResource(R.string.vision_dialog_api_copy_description, index + 1))
                                    }
                                }
                                ApiVisionStatus.Unreadable -> Text(stringResource(R.string.vision_dialog_api_status_unreadable))
                                ApiVisionStatus.Unavailable -> Text(stringResource(R.string.vision_dialog_api_status_unavailable))
                                is ApiVisionStatus.Refused -> Text(stringResource(R.string.image_tool_api_refused, status.message))
                                ApiVisionStatus.BillingBlocked -> Text(stringResource(R.string.vision_dialog_api_status_billing))
                                ApiVisionStatus.NotSent -> Text(stringResource(R.string.vision_dialog_api_status_not_sent))
                                ApiVisionStatus.ThrottleUnresolved -> Text(stringResource(R.string.vision_dialog_api_status_throttled))
                                is ApiVisionStatus.RetryQueued -> Text(
                                    if (stopped) stringResource(R.string.vision_dialog_api_status_retry_stopped)
                                    else stringResource(R.string.vision_dialog_api_status_retry_waiting, status.attempt),
                                )
                                ApiVisionStatus.Preparing -> Text(
                                    stringResource(
                                        if (stopped) R.string.vision_dialog_api_status_stopped
                                        else R.string.vision_dialog_api_status_preparing,
                                    ),
                                )
                                ApiVisionStatus.Sending -> Text(
                                    stringResource(
                                        if (stopped) R.string.vision_dialog_api_status_incomplete
                                        else R.string.vision_dialog_api_status_sending,
                                    ),
                                )
                                null -> Text(
                                    stringResource(
                                        if (stopped) R.string.vision_dialog_api_status_not_started
                                        else R.string.vision_dialog_api_status_waiting,
                                    ),
                                )
                            }
                        }
                    }
                }
            }
        },
        confirmButton = {
            if (!started) {
                TextButton(enabled = !checkingRoute && choice != null && refs.isNotEmpty(), onClick = {
                    val approvedChoice = choice ?: return@TextButton
                    val previouslyShown = routeSet?.takeIf { approvedChoice in it.choices } ?: return@TextButton
                    val approvedRefs = refs.toList()
                    if (!ownerCurrent() || started || checkingRoute ||
                        approvedRefs.isEmpty()
                    ) return@TextButton
                    val approvedParallelism = parallelism
                    checkingRoute = true
                    routeNotice = null
                    job = scope.launch {
                        val approvedRouteSet = try {
                            appApiVisionRoutes(context)
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            routeNotice = context.getString(R.string.vision_dialog_api_route_reverify_failed)
                            return@launch
                        } finally {
                            checkingRoute = false
                        }
                        if (!ownerCurrent()) return@launch
                        routeSet = approvedRouteSet
                        val configuredFallback = if (fallbackInvite != null) {
                            readLocalVisionApiFallback(prefs, approvedRouteSet)
                        } else {
                            readApiVisionFallback(prefs, approvedRouteSet)
                        }
                        if (previouslyShown.profileKey != approvedRouteSet.profileKey ||
                            approvedChoice !in approvedRouteSet.choices ||
                            (usingFallback && approvedChoice != configuredFallback)
                        ) {
                            choice = null
                            routeNotice = if (usingFallback) {
                                context.getString(R.string.vision_dialog_api_alternative_outdated)
                            } else {
                                context.getString(R.string.vision_dialog_api_route_changed)
                            }
                            return@launch
                        }
                        started = true
                        val admissionJob = checkNotNull(currentCoroutineContext()[Job])
                        suspend fun requireCurrentDispatch() {
                            currentCoroutineContext().ensureActive()
                            if (!ownerCurrent()) {
                                // Cancel the entire scheduler, not just this worker:
                                // a lone child cancellation would be treated as a request failure.
                                admissionJob.cancel()
                                throw CancellationException("API image analysis owner changed")
                            }
                        }
                        val evidence = ApiVisionBatchEvidence(approvedParallelism, approvedRefs.size)
                        try {
                            runAdaptiveApiVisionBatch(
                                refs = approvedRefs,
                                parallelism = approvedParallelism,
                                load = { index, uri ->
                                    requireCurrentDispatch()
                                    withContext(Dispatchers.IO) { prepareImage(context, uri, context.getString(R.string.library_screen_image_number, index + 1))?.image }
                                },
                                describe = { image ->
                                    requireCurrentDispatch()
                                    val observation = approvedRouteSet.store.apiVisionObserve(approvedChoice, image)
                                    requireCurrentDispatch()
                                    when (observation.status) {
                                        ApiVisionNativeStatus.CAPTION ->
                                            observation.caption?.let(ApiVisionReply::Caption) ?: ApiVisionReply.Failed
                                        ApiVisionNativeStatus.THROTTLED -> ApiVisionReply.Throttled(observation.retryAfterMs)
                                        ApiVisionNativeStatus.BILLING_BLOCKED -> ApiVisionReply.BillingBlocked
                                        ApiVisionNativeStatus.FAILED ->
                                            observation.detail?.let(ApiVisionReply::Refused) ?: ApiVisionReply.Failed
                                    }
                                },
                                update = { index, status -> if (!stopped && ownerCurrent()) results[index] = status },
                                progress = {
                                    if (!stopped && ownerCurrent()) {
                                        evidence.observe(it)
                                        batch = it
                                    }
                                },
                            )
                            requireCurrentDispatch()
                            if (!stopped) {
                                val captions = results.values.count { it is ApiVisionStatus.Caption }
                                evidenceStore.record(approvedRouteSet.profileKey, approvedChoice, evidence, captions)
                            }
                        } finally {
                            finished = true
                        }
                    }
                }) { Text(pluralStringResource(R.plurals.vision_dialog_api_send, refs.size, refs.size)) }
            } else if (running) {
                TextButton(onClick = ::stop) { Text(stringResource(R.string.overview_stop)) }
            }
        },
        dismissButton = {
            TextButton(onClick = ::close) {
                Text(
                    stringResource(
                        if (running) R.string.vision_dialog_api_close_and_stop else R.string.review_close,
                    ),
                )
            }
        },
    )
}

internal fun copyVisionCaption(context: Context, index: Int, text: String) {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
    val clip = ClipData.newPlainText(context.getString(R.string.vision_dialog_caption_clip_label, index + 1), text)
    clip.description.extras = PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", true) }
    clipboard.setPrimaryClip(clip)
}
