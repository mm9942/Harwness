package dev.harw.mobile

import android.app.ActivityManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.SystemClock
import android.text.format.Formatter
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferKind
import uniffi.harw_mobile_ffi.MobileTransferState

internal const val CloudTransferJobId = 4202
internal const val CloudTransferNotificationId = 1061
internal const val CloudTransferNoticeId = 1062
internal const val CloudTransferChannelId = "cloud_transfers"
private const val ExtraTransferIds = "transfer_ids"
/** A broadcast has about ten seconds. The work itself goes on without it. */
private const val ReceiverMillis = 8_000L

// ---- pure helpers (JVM-testable) ----

internal enum class CloudTransferCarrier { UserInitiatedJob, ServiceWithJob }

internal fun cloudTransferCarrier(sdk: Int): CloudTransferCarrier =
    if (sdk >= 34) CloudTransferCarrier.UserInitiatedJob else CloudTransferCarrier.ServiceWithJob

/** Whether a job that the system started may still start the foreground service. */
internal fun jobStartsService(sdk: Int, foreground: Boolean): Boolean = sdk < 34 && (sdk < 31 || foreground)

/** A size that is worded only when it is shown, in the language of the app. */
internal data class CloudBytes(val count: Long)

/** A text or, with [quantity], a plural. [name] is private and never part of the public version. */
internal data class CloudTransferText(
    val id: Int = 0, val arguments: List<Any> = emptyList(), val quantity: Int? = null, val name: String? = null,
)

internal enum class CloudTransferAction(val intent: String, val label: Int) {
    Pause("dev.harw.mobile.CLOUD_TRANSFER_PAUSE", R.string.cloud_transfer_pause),
    Continue("dev.harw.mobile.CLOUD_TRANSFER_CONTINUE", R.string.cloud_transfer_continue),
    Cancel("dev.harw.mobile.CLOUD_TRANSFER_CANCEL", R.string.cloud_transfer_cancel),
}

internal data class CloudTransferNotice(
    val title: CloudTransferText,
    /** What a locked screen shows instead of [title]. */
    val publicTitle: CloudTransferText,
    /** Without names. A value that is not known is left out. */
    val details: List<CloudTransferText>,
    val running: Boolean = false,
    /** Null: not known, which is not zero. */
    val percent: Int? = null,
    val actions: List<CloudTransferAction> = emptyList(),
    /** The transfers that [CloudTransferAction.Cancel] ends. Later ones are not among them. */
    val ids: List<String> = emptyList(),
)

private fun transferCount(count: Int) =
    CloudTransferText(R.plurals.cloud_transfer_public_title, listOf(count), quantity = count)

/** Null as soon as one value is not known. */
private fun List<MobileTransfer>.known(value: (MobileTransfer) -> ULong?): Long? =
    fold(0L as Long?) { sum, job -> value(job)?.let { sum?.plus(it.toLong()) } }

private fun waitText(wait: CloudTransferWait): Int = when (wait) {
    CloudTransferWait.Network -> R.string.cloud_transfer_wait_network
    CloudTransferWait.Wifi -> R.string.cloud_transfer_wait_wifi
    CloudTransferWait.Unlock -> R.string.cloud_transfer_wait_unlock
    CloudTransferWait.Background -> R.string.cloud_transfer_wait_background
    CloudTransferWait.Hosts -> R.string.cloud_transfer_hosts
    CloudTransferWait.Storage -> R.string.cloud_transfer_storage
}

/**
 * What the notification says. While a run works this is its progress. Afterwards it is the most
 * important thing left, where only jobs in [started] count as ended by this run. [limited]: no
 * service could be started, so "Continue" offers one.
 */
internal fun cloudTransferNotice(
    status: CloudTransferStatus, started: Set<String> = emptySet(), limited: Boolean = false,
): CloudTransferNotice? {
    fun notice(
        jobs: List<MobileTransfer>, details: List<CloudTransferText>, vararg actions: CloudTransferAction,
    ): CloudTransferNotice {
        val name = jobs.singleOrNull()?.name
        val title = if (jobs.isEmpty()) CloudTransferText(R.string.cloud_transfer_channel) else transferCount(jobs.size)
        return CloudTransferNotice(
            title = if (name == null) title else CloudTransferText(name = name), publicTitle = title,
            details = details, actions = if (jobs.isEmpty()) emptyList() else actions.toList(), ids = jobs.map { it.id },
        )
    }

    val active = status.active()
    if (status.running) {
        if (active.isEmpty()) return null
        val total = active.known { it.bytesTotal }
        val done = active.known { it.bytesDone }
        val actions = if (limited) arrayOf(CloudTransferAction.Pause, CloudTransferAction.Continue, CloudTransferAction.Cancel)
            else arrayOf(CloudTransferAction.Pause, CloudTransferAction.Cancel)
        val shown = notice(active, progressDetails(status, active, done, total), *actions)
        return shown.copy(
            title = if (shown.title.name != null) shown.title
                else CloudTransferText(R.plurals.cloud_transfer_active, listOf(active.size), quantity = active.size),
            running = true,
            percent = if (done != null && total != null) downloadPercent(done, total) else null,
        )
    }

    val wait = status.wait
    if (wait != null && (active.isNotEmpty() || !status.loaded)) {
        val details = listOf(CloudTransferText(waitText(wait)))
        return when (wait) {
            CloudTransferWait.Unlock, CloudTransferWait.Network, CloudTransferWait.Wifi ->
                notice(active, details, CloudTransferAction.Cancel)
            CloudTransferWait.Background, CloudTransferWait.Hosts, CloudTransferWait.Storage ->
                notice(active, details, CloudTransferAction.Continue, CloudTransferAction.Cancel)
        }
    }

    val ended = status.transfers.filter { it.id in started }
    val failed = ended.filter { it.state is MobileTransferState.Failed }
    val gone = failed.filter { (it.state as? MobileTransferState.Failed)?.reason == MobileTransferFailure.PLACE_GONE }
    if (gone.isNotEmpty()) return notice(gone, listOf(CloudTransferText(R.string.cloud_transfer_place_gone)))
    if (failed.isNotEmpty()) return notice(failed, listOf(CloudTransferText(R.string.cloud_transfer_failed)))
    val removed = buildList {
        if (status.keyLost > 0) {
            add(CloudTransferText(R.plurals.cloud_transfer_key_lost, listOf(status.keyLost), quantity = status.keyLost))
        }
        if (status.mayExist > 0) {
            add(CloudTransferText(R.plurals.cloud_transfer_may_exist, listOf(status.mayExist), quantity = status.mayExist))
        }
    }
    if (removed.isNotEmpty()) return notice(emptyList(), removed)
    val paused = ended.filter { it.state == MobileTransferState.Paused }
    if (paused.isNotEmpty()) {
        return notice(
            paused, listOf(CloudTransferText(R.string.cloud_transfer_paused)),
            CloudTransferAction.Continue, CloudTransferAction.Cancel,
        )
    }
    val finished = ended.filter { it.state == MobileTransferState.Done }
    if (finished.isEmpty()) return null
    return notice(
        finished,
        listOf(CloudTransferText(R.plurals.cloud_transfer_done, listOf(finished.size), quantity = finished.size)),
    )
}

private fun progressDetails(
    status: CloudTransferStatus, active: List<MobileTransfer>, done: Long?, total: Long?,
): List<CloudTransferText> {
    fun all(state: MobileTransferState) = active.all { it.state == state }
    val only = when {
        status.wait != null -> waitText(status.wait)
        all(MobileTransferState.WaitingUnlock) -> R.string.cloud_transfer_wait_unlock
        all(MobileTransferState.WaitingNetwork) -> R.string.cloud_transfer_wait_network
        all(MobileTransferState.Checking) -> R.string.cloud_transfer_checking
        all(MobileTransferState.Saving) -> R.string.cloud_transfer_saving
        else -> null
    }
    if (only != null) return listOf(CloudTransferText(only))
    return buildList {
        val files = active.known { it.filesTotal }
        val loaded = active.known { it.filesDone }
        val skipped = active.known { it.filesSkipped }
        if (files != null && loaded != null && skipped != null) {
            add(CloudTransferText(R.string.cloud_transfer_files, listOf(loaded + skipped, files)))
        }
        // Only a job that moves bytes right now has a speed.
        val speed = active.filter { it.state == MobileTransferState.Running }.takeIf { it.isNotEmpty() }
            ?.known { it.bytesPerSecond }
        if (speed != null) add(CloudTransferText(R.string.cloud_transfer_speed, listOf(CloudBytes(speed))))
        if (done != null && total != null) {
            add(CloudTransferText(R.string.cloud_transfer_remaining, listOf(CloudBytes((total - done).coerceAtLeast(0L)))))
        }
    }
}

/** Bytes still to download and to upload; null where a job does not tell. A copy passes through the phone. */
internal fun cloudTransferBytes(transfers: List<MobileTransfer>): Pair<Long?, Long?> {
    fun left(vararg kinds: MobileTransferKind): Long? = transfers
        .filter { it.kind == null || it.kind == MobileTransferKind.COPY || it.kind in kinds }
        .known { job ->
            val total = job.bytesTotal
            val done = job.bytesDone
            if (job.kind == null || total == null || done == null) null else if (total > done) total - done else 0uL
        }
    return left(MobileTransferKind.DOWNLOAD) to left(MobileTransferKind.UPLOAD)
}

// ---- start and stop ----

internal object CloudTransferRunner {
    /** The service was started and did not end yet. It then shows the notification. */
    @Volatile
    var serviceActive = false
        private set

    /** False: the system does not allow it from the background. A network job then stays scheduled below API 34. */
    fun start(context: Context, wifiOnly: Boolean, transfers: List<MobileTransfer>): Boolean {
        val scheduled = schedule(context, wifiOnly, transfers)
        return when (cloudTransferCarrier(Build.VERSION.SDK_INT)) {
            CloudTransferCarrier.UserInitiatedJob -> scheduled
            // The job starts the work again when the network returns, also after a restart.
            CloudTransferCarrier.ServiceWithJob -> startService(context)
        }
    }

    private fun schedule(context: Context, wifiOnly: Boolean, transfers: List<MobileTransfer>): Boolean = try {
        val (download, upload) = cloudTransferBytes(transfers)
        val job = JobInfo.Builder(CloudTransferJobId, ComponentName(context, CloudTransferJob::class.java))
            .setRequiredNetworkType(if (wifiOnly) JobInfo.NETWORK_TYPE_UNMETERED else JobInfo.NETWORK_TYPE_ANY)
            .setEstimatedNetworkBytes(
                download ?: JobInfo.NETWORK_BYTES_UNKNOWN.toLong(), upload ?: JobInfo.NETWORK_BYTES_UNKNOWN.toLong(),
            )
            .setPersisted(true)
        if (Build.VERSION.SDK_INT >= 34) job.setUserInitiated(true)
        checkNotNull(context.getSystemService(JobScheduler::class.java)).schedule(job.build()) == JobScheduler.RESULT_SUCCESS
    } catch (_: Exception) {
        false
    }

    fun startService(context: Context): Boolean = try {
        ContextCompat.startForegroundService(context, Intent(context, CloudTransferService::class.java))
        serviceActive = true
        true
    } catch (_: Exception) {
        false
    }

    fun serviceEnded() {
        serviceActive = false
    }

    /** Call after the run was cancelled. */
    fun cancel(context: Context) {
        context.getSystemService(JobScheduler::class.java)?.cancel(CloudTransferJobId)
        // The service ends with the run. Stopping it before its first command would crash the app.
        context.getSystemService(NotificationManager::class.java)?.run {
            cancel(CloudTransferNotificationId)
            cancel(CloudTransferNoticeId)
        }
    }
}

// ---- notification ----

internal object CloudTransferNotices {
    private fun manager(context: Context): NotificationManager {
        val manager = checkNotNull(context.getSystemService(NotificationManager::class.java))
        manager.createNotificationChannel(
            NotificationChannel(
                CloudTransferChannelId, context.harwDisplayContext().getString(R.string.cloud_transfer_channel),
                NotificationManager.IMPORTANCE_LOW,
            ),
        )
        return manager
    }

    /** The notification that stays after a run. Null removes it. */
    fun finish(context: Context, notice: CloudTransferNotice?) {
        val manager = manager(context)
        if (notice == null) manager.cancel(CloudTransferNoticeId) else post(manager, CloudTransferNoticeId, build(context, notice))
    }

    fun progress(context: Context, status: CloudTransferStatus, limited: Boolean): Notification {
        manager(context)
        val general = CloudTransferText(R.string.cloud_transfer_channel)
        // A job that was just started by the system has not read the list yet.
        return build(
            context,
            cloudTransferNotice(status.copy(running = true, wait = null), limited = limited)
                ?: CloudTransferNotice(title = general, publicTitle = general, details = emptyList(), running = true),
        )
    }

    /** Shows each change of the progress, at most once a second, until it is cancelled. */
    suspend fun follow(context: Context, transfers: CloudTransfers, limited: Boolean, show: (Notification) -> Unit) {
        var last = 0L
        transfers.status.map { if (it.running) cloudTransferNotice(it, limited = limited) else null }
            .distinctUntilChanged()
            .collectLatest { notice ->
                if (notice == null) return@collectLatest
                while (!shouldNotify(last, SystemClock.elapsedRealtime(), force = false)) delay(100)
                last = SystemClock.elapsedRealtime()
                try {
                    show(build(context, notice))
                } catch (_: SecurityException) {
                    // no notification permission: the transfer goes on
                }
            }
    }

    fun update(context: Context, notification: Notification) = post(manager(context), CloudTransferNotificationId, notification)

    private fun post(manager: NotificationManager, id: Int, notification: Notification) {
        try {
            manager.notify(id, notification)
        } catch (_: SecurityException) {
            // no notification permission: the state is still visible in the app
        }
    }

    private fun build(context: Context, notice: CloudTransferNotice): Notification {
        val display = context.harwDisplayContext()
        val details = notice.details.joinToString(" · ") { display.words(it) }
        fun base(title: CloudTransferText) = NotificationCompat.Builder(context, CloudTransferChannelId)
            .setSmallIcon(R.drawable.harw_mark)
            .setContentTitle(display.words(title))
            .setContentText(details)
            .setStyle(NotificationCompat.BigTextStyle().bigText(details))
        val builder = base(notice.title)
            .setOnlyAlertOnce(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(base(notice.publicTitle).build())
            .setContentIntent(openApp(context))
            .setOngoing(notice.running)
            .setAutoCancel(!notice.running)
        if (notice.running) builder.setProgress(100, notice.percent ?: 0, notice.percent == null)
        for (action in notice.actions) {
            builder.addAction(0, display.getString(action.label), actionIntent(context, action, notice.ids))
        }
        return builder.build()
    }

    private fun Context.words(text: CloudTransferText): String {
        text.name?.let { return it }
        val arguments = text.arguments.map { if (it is CloudBytes) Formatter.formatShortFileSize(this, it.count) else it }
            .toTypedArray()
        return if (text.quantity == null) getString(text.id, *arguments)
        else resources.getQuantityString(text.id, text.quantity, *arguments)
    }

    private fun openApp(context: Context): PendingIntent = PendingIntent.getActivity(
        context, 0,
        Intent(context, MainActivity::class.java).setAction(OpenCloudTransfersAction).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    private fun actionIntent(context: Context, action: CloudTransferAction, ids: List<String>): PendingIntent =
        PendingIntent.getBroadcast(
            context, action.ordinal,
            Intent(context, CloudTransferReceiver::class.java).setAction(action.intent)
                .putExtra(ExtraTransferIds, ids.toTypedArray()),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
}

private fun Context.cloudTransfers(): CloudTransfers =
    (applicationContext as HarwApplication).connection.cloudTransfers

/** Returns on Main when no run is active, and none has begun in the meantime. */
private suspend fun CloudTransfers.awaitIdle() {
    while (working.value) working.first { !it }
}

// ---- API 34+: user-initiated job; below: the network job behind the service ----

internal class CloudTransferJob : JobService() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var work: Job? = null

    override fun onStartJob(params: JobParameters): Boolean {
        val transfers = cloudTransfers()
        val userInitiated = Build.VERSION.SDK_INT >= 34
        if (Build.VERSION.SDK_INT >= 34) {
            setNotification(
                params, CloudTransferNotificationId, CloudTransferNotices.progress(this, transfers.status.value, limited = false),
                JOB_END_NOTIFICATION_POLICY_REMOVE,
            )
        }
        val service = !userInitiated && (CloudTransferRunner.serviceActive ||
            (jobStartsService(Build.VERSION.SDK_INT, inForeground()) && CloudTransferRunner.startService(this)))
        transfers.hold(this)
        work?.cancel()
        work = scope.launch {
            val progress = if (service) null else launch {
                CloudTransferNotices.follow(this@CloudTransferJob, transfers, limited = !userInitiated) { notification ->
                    if (Build.VERSION.SDK_INT >= 34) {
                        setNotification(params, CloudTransferNotificationId, notification, JOB_END_NOTIFICATION_POLICY_REMOVE)
                    } else if (!CloudTransferRunner.serviceActive) {
                        CloudTransferNotices.update(this@CloudTransferJob, notification)
                    }
                }
            }
            transfers.awaitIdle()
            progress?.cancel()
            transfers.letGo(this@CloudTransferJob)
            removeOwnNotification()
            jobFinished(params, transfers.retryLater())
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        // Nothing may be shown for this job from here on.
        work?.cancel()
        work = null
        val transfers = cloudTransfers()
        val left = transfers.workLeft()
        transfers.letGo(this)
        removeOwnNotification()
        val byUser = Build.VERSION.SDK_INT >= 31 && params.stopReason == JobParameters.STOP_REASON_USER
        return left && !byUser
    }

    override fun onDestroy() {
        scope.cancel()
        cloudTransfers().letGo(this)
        super.onDestroy()
    }

    /** From API 34 on the system does this. The notification of a service belongs to the service. */
    private fun removeOwnNotification() {
        if (Build.VERSION.SDK_INT >= 34 || CloudTransferRunner.serviceActive) return
        getSystemService(NotificationManager::class.java)?.cancel(CloudTransferNotificationId)
    }

    private fun inForeground(): Boolean {
        val process = ActivityManager.RunningAppProcessInfo()
        ActivityManager.getMyMemoryState(process)
        return process.importance == ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND
    }
}

// ---- API 28-33: foreground service dataSync ----

internal class CloudTransferService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var work: Job? = null
    private var latest = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latest = startId
        val transfers = cloudTransfers()
        // Every start command obliges to this, whatever its intent says.
        try {
            val type = if (Build.VERSION.SDK_INT >= 29) ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC else 0
            ServiceCompat.startForeground(
                this, CloudTransferNotificationId,
                CloudTransferNotices.progress(this, transfers.status.value, limited = false), type,
            )
        } catch (_: Exception) {
            stopSelf()
            return START_NOT_STICKY
        }
        transfers.hold(this)
        if (work?.isActive != true) {
            work = scope.launch {
                val progress = launch {
                    CloudTransferNotices.follow(this@CloudTransferService, transfers, limited = false) {
                        CloudTransferNotices.update(this@CloudTransferService, it)
                    }
                }
                transfers.awaitIdle()
                progress.cancel()
                transfers.letGo(this@CloudTransferService)
                ServiceCompat.stopForeground(this@CloudTransferService, ServiceCompat.STOP_FOREGROUND_REMOVE)
                // A start command that is still on its way keeps the service alive.
                stopSelf(latest)
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        CloudTransferRunner.serviceEnded()
        scope.cancel()
        cloudTransfers().letGo(this)
        super.onDestroy()
    }
}

// ---- notification actions ----

internal class CloudTransferReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val action = CloudTransferAction.entries.firstOrNull { it.intent == intent.action } ?: return
        val ids = intent.getStringArrayExtra(ExtraTransferIds).orEmpty().toList()
        val app = context.applicationContext
        val transfers = app.cloudTransfers()
        app.getSystemService(NotificationManager::class.java)?.cancel(CloudTransferNoticeId)
        val pending = goAsync()
        CoroutineScope(Dispatchers.Main.immediate).launch {
            try {
                withTimeoutOrNull(ReceiverMillis) {
                    when (action) {
                        CloudTransferAction.Pause -> transfers.pauseAll()
                        CloudTransferAction.Cancel -> transfers.cancelAll(ids)
                        CloudTransferAction.Continue -> {
                            // The tap allows the service that a job could not start.
                            if (cloudTransferCarrier(Build.VERSION.SDK_INT) == CloudTransferCarrier.ServiceWithJob &&
                                transfers.working.value
                            ) CloudTransferRunner.startService(app)
                            transfers.continueAll()
                        }
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                // The list still shows what did not change.
            } finally {
                pending.finish()
            }
        }
    }
}
