package dev.harw.mobile

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLifecycleOwner
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL

/** Update-Dienst der App (upd.harw.dev): Manifest, SSE-Strom und APK-Download. */
private const val UpdatePrefs = "harw_update"
private const val UpdateChannel = "harw_updates"
private const val UpdateJobId = 7411
internal const val ExtraOpenUpdate = "dev.harw.mobile.OPEN_UPDATE"

internal fun parseUpdate(json: String): UpdateInfo? = runCatching {
    val o = JSONObject(json)
    val url = o.getString("apkUrl")
    val channel = AppReleaseChannel.entries.firstOrNull { it.wire == o.optString("channel", "stable") }
        ?: return@runCatching null
    UpdateInfo(
        o.getInt("versionCode"), o.optString("versionName"), o.optString("notes"),
        url, o.getString("sha256").lowercase(), o.optLong("size"), channel,
    ).takeIf { it.validPackage() }
}.getOrNull()

internal object AppUpdates {
    val pending = MutableStateFlow<UpdateInfo?>(null)
    private val selected = MutableStateFlow(AppReleaseChannel.Stable)
    val channel = selected.asStateFlow()

    fun restoreChannel(context: Context) {
        val stored = prefs(context).getString("channel", null)
        selected.value = AppReleaseChannel.entries.firstOrNull { it.wire == stored } ?: AppReleaseChannel.Stable
    }

    @Synchronized
    fun selectChannel(context: Context, next: AppReleaseChannel) {
        if (selected.value == next) return
        prefs(context).edit().putString("channel", next.wire).apply()
        pending.value = null
        available.value = null
        context.getSystemService(NotificationManager::class.java)?.cancel(UpdateJobId)
        selected.value = next
    }


    /** Neueste bekannte Version, die neuer ist als die installierte (auch nach "Später"); für die Einstellungen. */
    val available = MutableStateFlow<UpdateInfo?>(null)

    fun installedCode(context: Context): Int =
        @Suppress("DEPRECATION") context.packageManager.getPackageInfo(context.packageName, 0).versionCode

    fun installedName(context: Context): String =
        context.packageManager.getPackageInfo(context.packageName, 0).versionName.orEmpty()

    private fun prefs(context: Context) = context.getSharedPreferences(UpdatePrefs, Context.MODE_PRIVATE)

    fun fetchLatest(release: AppReleaseChannel = selected.value): UpdateInfo? = try {
        val c = URL(release.path("latest")).openConnection() as HttpURLConnection
        try {
            c.connectTimeout = 10_000
            c.readTimeout = 15_000
            c.useCaches = false
            c.instanceFollowRedirects = false
            if (c.responseCode != HttpURLConnection.HTTP_OK) throw java.io.IOException("Update feed unavailable")
            c.inputStream.bufferedReader().use { parseUpdate(it.readText())?.takeIf { info -> info.channel == release } }
        } finally {
            c.disconnect()
        }
    } catch (_: Exception) {
        null
    }

    /** Setzt das Angebot, wenn es neuer ist und nicht innerhalb der letzten 24 h auf "Später" gestellt wurde. */
    @Synchronized
    fun consider(context: Context, info: UpdateInfo, force: Boolean = false) {
        if (info.channel != selected.value) return
        val offer = newestUpdate(selected.value, installedCode(context), available.value, info)
        available.value = offer
        pending.value = pendingUpdate(offer, pending.value, offer != null && isSnoozed(context, offer), force)
    }

    private fun isSnoozed(context: Context, info: UpdateInfo): Boolean {
        val p = prefs(context)
        return updateSnoozed(
            info.versionCode, p.getInt("${info.channel.wire}_snooze_code", 0),
            p.getLong("${info.channel.wire}_snooze_at", 0), System.currentTimeMillis(),
        )
    }

    @Synchronized
    fun snooze(context: Context, info: UpdateInfo) {
        if (info != pending.value) return
        val p = prefs(context)
        p.edit().putInt("${info.channel.wire}_snooze_code", info.versionCode)
            .putLong("${info.channel.wire}_snooze_at", System.currentTimeMillis()).apply()
        pending.value = null
        if (p.getInt("${info.channel.wire}_notified_code", 0) == info.versionCode) {
            context.getSystemService(NotificationManager::class.java)?.cancel(UpdateJobId)
        }
    }

    /** SSE: bleibt offen, bis die Coroutine endet; Verbindungsabbrüche werden mit Pause wiederholt. */
    suspend fun listen(context: Context, release: AppReleaseChannel) {
        withContext(Dispatchers.IO) {
            var wait = 3_000L
            while (isActive && selected.value == release) {
                var conn: HttpURLConnection? = null
                try {
                    conn = URI.create(release.path("events")).toURL().openConnection() as HttpURLConnection
                    conn.connectTimeout = 10_000
                    conn.readTimeout = 70_000
                    conn.setRequestProperty("Accept", "text/event-stream")
                    conn.useCaches = false
                    conn.instanceFollowRedirects = false
                    if (conn.responseCode != HttpURLConnection.HTTP_OK) throw java.io.IOException("Update stream unavailable")
                    conn.inputStream.bufferedReader().useLines { lines ->
                        wait = 3_000L
                        consumeUpdateEvents(lines, { isActive && selected.value == release }) { raw ->
                            parseUpdate(raw)?.takeIf { it.channel == release }?.let { consider(context, it) }
                        }
                    }
                } catch (_: Exception) {
                } finally {
                    conn?.disconnect()
                }
                if (!isActive) break
                delay(wait)
                wait = (wait * 2).coerceAtMost(60_000L)
            }
        }
    }

    fun schedule(context: Context) {
        val scheduler = context.getSystemService(JobScheduler::class.java)
        if (scheduler.getPendingJob(UpdateJobId) != null) return
        scheduler.schedule(
            JobInfo.Builder(UpdateJobId, ComponentName(context, UpdateCheckJob::class.java))
                .setPeriodic(30 * 60_000L)
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                .setPersisted(true)
                .build(),
        )
    }

    /** Benachrichtigung, wenn die App nicht offen ist; pro Version nur einmal. */
    @Synchronized
    fun notify(context: Context, info: UpdateInfo) {
        // A job or push may be the first to observe a release while this app is open.
        // Update the visible offer even when Android notifications are disabled.
        if (info.channel != selected.value) return
        consider(context, info)
        if (info != available.value || isSnoozed(context, info)) return
        val p = prefs(context)
        if (p.getInt("${info.channel.wire}_notified_code", 0) >= info.versionCode) return
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        val display = context.harwDisplayContext()
        nm.createNotificationChannel(
            NotificationChannel(UpdateChannel, display.getString(R.string.consent_update_channel), NotificationManager.IMPORTANCE_DEFAULT),
        )
        if (!nm.areNotificationsEnabled() ||
            nm.getNotificationChannel(UpdateChannel)?.importance == NotificationManager.IMPORTANCE_NONE
        ) return
        // Model download notifications also open MainActivity. Extras do not identify a PendingIntent.
        val open = PendingIntent.getActivity(
            context, UpdateJobId,
            Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                .putExtra(ExtraOpenUpdate, true),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val n = Notification.Builder(context, UpdateChannel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(display.getString(R.string.consent_update_notification_title, info.versionName))
            .setContentText(display.getString(R.string.consent_update_notification_text))
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        try {
            nm.notify(UpdateJobId, n)
            p.edit().putInt("${info.channel.wire}_notified_code", info.versionCode).apply()
        } catch (_: SecurityException) {
        }
    }

    private val downloadLock = Mutex()

    /** Der Installer darf nur das weiterhin ausgewählte und geprüfte Paket öffnen. */
    fun current(info: UpdateInfo): Boolean =
        info.channel == selected.value && info == pending.value && info == available.value

    suspend fun download(
        context: Context,
        info: UpdateInfo,
        onProgress: (Float) -> Unit,
    ): File? = withContext(Dispatchers.IO) {
        downloadLock.withLock {
            var connection: HttpURLConnection? = null
            try {
                verifiedUpdatePackage(
                    File(context.cacheDir, "updates"),
                    info,
                    active = { isActive && current(info) },
                    progress = onProgress,
                    installed = installedCode(context),
                ) {
                    val request = URL(info.apkUrl).openConnection() as HttpURLConnection
                    connection = request
                    request.connectTimeout = 15_000
                    request.readTimeout = 30_000
                    request.instanceFollowRedirects = false
                    if (request.responseCode != HttpURLConnection.HTTP_OK) {
                        throw java.io.IOException("Update download rejected")
                    }
                    request.inputStream
                }
            } catch (_: java.io.IOException) {
                null
            } catch (_: SecurityException) {
                null
            } finally {
                connection?.disconnect()
            }
        }
    }

    /** true, wenn der Installer geöffnet wurde; false, wenn zuerst die Berechtigung "Unbekannte Apps" nötig ist. */
    fun install(context: Context, apk: File): Boolean {
        if (!context.packageManager.canRequestPackageInstalls()) {
            context.startActivity(
                Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:${context.packageName}"))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            )
            return false
        }
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.updates", apk)
        context.startActivity(
            Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK),
        )
        return true
    }
}

/** Periodische Prüfung im Hintergrund; meldet neue Versionen per Benachrichtigung. */
internal class UpdateCheckJob : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        Thread {
            val info = AppUpdates.fetchLatest()
            if (info != null && info.versionCode > AppUpdates.installedCode(this)) AppUpdates.notify(this, info)
            jobFinished(params, false)
        }.start()
        return true
    }

    override fun onStopJob(params: JobParameters) = true
}

/** Hält die Verbindung zum Update-Strom, solange die App sichtbar ist, und zeigt das Update-Fenster. */
@Composable
internal fun UpdateHost(refresh: Long) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val release by AppUpdates.channel.collectAsState()
    // A previous blocking SSE read must never hold up a resume or notification tap.
    LaunchedEffect(lifecycle, release, refresh) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            var wait = 0L
            while (isActive && AppUpdates.channel.value == release) {
                val latest = withContext(Dispatchers.IO) { AppUpdates.fetchLatest(release) }
                if (latest != null) AppUpdates.consider(context, latest)
                wait = nextUpdateCheckDelay(wait, latest != null)
                delay(wait)
            }
        }
    }
    LaunchedEffect(lifecycle, release) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            AppUpdates.listen(context, release)
        }
    }
    val info by AppUpdates.pending.collectAsState()
    val offer = info?.takeIf { it.channel == release } ?: return
    androidx.compose.runtime.key(offer) { UpdateDialog(context, offer) }
}

@Composable
private fun UpdateDialog(context: Context, offer: UpdateInfo) {
    val scope = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var showNotes by remember(offer.versionCode) { mutableStateOf(false) }
    var progress by remember(offer.versionCode) { mutableFloatStateOf(-1f) }
    var message by remember(offer.versionCode) { mutableStateOf<String?>(null) }
    val busy = progress >= 0f
    // The messages quote the button by its own label.
    val installLabel = stringResource(R.string.consent_update_install)
    val downloadFailed = stringResource(R.string.consent_update_download_failed)
    val verified = stringResource(R.string.consent_update_verified, installLabel)
    val permissionNeeded = stringResource(R.string.consent_update_permission_needed, installLabel)
    val installerMissing = stringResource(R.string.consent_update_installer_missing)
    val installBlocked = stringResource(R.string.consent_update_blocked)
    AlertDialog(
        onDismissRequest = { if (!busy) AppUpdates.snooze(context, offer) },
        title = { Text(stringResource(R.string.consent_update_title)) },
        text = {
            Column(Modifier.fillMaxWidth(), verticalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.consent_update_version, offer.versionName, AppUpdates.installedName(context)))
                if (offer.size > 0) {
                    Text(stringResource(R.string.consent_update_size, offer.size / 1_000_000), style = MaterialTheme.typography.labelMedium)
                }
                if (offer.notes.isNotBlank()) {
                    TextButton(onClick = { showNotes = !showNotes }) {
                        Text(stringResource(if (showNotes) R.string.consent_update_notes_hide else R.string.consent_update_notes_show))
                    }
                    if (showNotes) {
                        Column(Modifier.heightIn(max = 260.dp).verticalScroll(rememberScrollState())) {
                            Text(offer.notes, style = MaterialTheme.typography.bodyMedium)
                        }
                    }
                }
                if (busy) {
                    LinearProgressIndicator(progress = { progress }, modifier = Modifier.fillMaxWidth().padding(top = 4.dp))
                    val percent = (progress * 100).toInt()
                    Text(
                        if (offer.size > 0) stringResource(R.string.consent_update_progress_sized, percent, offer.size / 1_000_000)
                        else stringResource(R.string.consent_update_progress, percent),
                        style = MaterialTheme.typography.labelMedium,
                    )
                }
                message?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
            }
        },
        confirmButton = {
            TextButton(
                enabled = !busy,
                onClick = {
                    if (progress >= 0f || !AppUpdates.current(offer)) return@TextButton
                    message = null
                    progress = 0f
                    scope.launch {
                        val file = AppUpdates.download(context, offer) { progress = it }
                        progress = -1f
                        if (!AppUpdates.current(offer)) return@launch
                        if (file == null) {
                            message = downloadFailed
                            return@launch
                        }
                        if (!lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) {
                            message = verified
                            return@launch
                        }
                        message = try {
                            synchronized(AppUpdates) {
                                if (!AppUpdates.current(offer)) return@launch
                                if (AppUpdates.install(context, file)) null
                                else permissionNeeded
                            }
                        } catch (_: android.content.ActivityNotFoundException) {
                            installerMissing
                        } catch (_: SecurityException) {
                            installBlocked
                        }
                    }
                },
            ) { Text(installLabel) }
        },
        dismissButton = {
            TextButton(enabled = !busy, onClick = { AppUpdates.snooze(context, offer) }) { Text(stringResource(R.string.consent_update_later)) }
        },
    )
}
