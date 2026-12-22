package dev.harw.mobile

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
import android.os.PersistableBundle
import androidx.core.app.NotificationCompat
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.UiaStore

internal const val OpenLocalUiaReminderAction = "dev.harw.mobile.OPEN_LOCAL_UIA_REMINDER"

/** Reserved for these reminders. Other jobs of the app use ids outside this range. */
internal val LocalUiaReminderJobIds = 52000..52063

private const val ReminderChannel = "local-uia-reminders-v1"
private const val ReminderTag = "local-uia-reminder-"
private const val ReminderNotificationId = 1207

private const val ProfileField = "profile"
private const val UiaField = "uia"
private const val EntryField = "entry"
private const val DueField = "due"
private const val EpochField = "epoch"

/** What a tapped reminder names. It grants nothing: the room still needs its PIN. */
internal data class LocalUiaReminderVisit(val profile: String, val uiaId: String, val epoch: Long)

/** Only references. The note text and the UIA's name never leave the encrypted book. */
internal data class LocalUiaReminder(
    val profile: String, val uiaId: String, val entryId: String, val dueAtMs: Long, val epoch: Long,
)

internal fun isLocalUiaBookEntryId(id: String): Boolean =
    id.length == 32 && id.all { it in '0'..'9' || it in 'a'..'f' } && id.any { it != '0' }

private fun reminderUiaId(raw: String?): String? =
    raw?.takeIf { it.length in 1..256 && it.all { ch -> ch in '!'..'~' } }

/** Canonical decimal only, so that one value has exactly one spelling. */
private fun reminderNumber(raw: String?, minimum: Long): Long? =
    raw?.toLongOrNull()?.takeIf { it >= minimum && it.toString() == raw }

internal fun localUiaReminderFields(r: LocalUiaReminder): Map<String, String> = mapOf(
    ProfileField to r.profile,
    UiaField to r.uiaId,
    EntryField to r.entryId,
    DueField to r.dueAtMs.toString(),
    EpochField to r.epoch.toString(),
)

internal fun localUiaReminder(value: (String) -> String?): LocalUiaReminder? {
    return LocalUiaReminder(
        profile = LocalUiaProfile.parse(value(ProfileField))?.key ?: return null,
        uiaId = reminderUiaId(value(UiaField)) ?: return null,
        entryId = value(EntryField)?.takeIf(::isLocalUiaBookEntryId) ?: return null,
        dueAtMs = reminderNumber(value(DueField), 1L) ?: return null,
        epoch = reminderNumber(value(EpochField), 0L) ?: return null,
    )
}

internal fun localUiaReminderVisitFields(r: LocalUiaReminder): Map<String, String> = mapOf(
    ProfileField to r.profile,
    UiaField to r.uiaId,
    EpochField to r.epoch.toString(),
)

internal fun localUiaReminderVisit(action: String?, value: (String) -> String?): LocalUiaReminderVisit? {
    if (action != OpenLocalUiaReminderAction) return null
    return LocalUiaReminderVisit(
        profile = LocalUiaProfile.parse(value(ProfileField))?.key ?: return null,
        uiaId = reminderUiaId(value(UiaField)) ?: return null,
        epoch = reminderNumber(value(EpochField), 0L) ?: return null,
    )
}

internal interface LocalUiaReminderBoard {
    /** Only ids from [LocalUiaReminderJobIds]. Null stands for unreadable extras. */
    fun pending(): Map<Int, LocalUiaReminder?>
    fun schedule(jobId: Int, reminder: LocalUiaReminder, delayMs: Long): Boolean
    fun cancel(jobId: Int)
}

/** Entries whose reminder still lies ahead. */
internal fun futureLocalUiaReminders(entries: List<LocalUiaBookEntry>, now: Long): Set<String> =
    entries.filter { entry ->
        entry.kind == LocalUiaBookKind.Note && entry.remindAtMs?.let { it > now } == true
    }.mapTo(mutableSetOf()) { it.id }

/** Entries that no longer have the reminder they had before. Its notification is out of date. */
internal fun endedLocalUiaReminders(before: List<LocalUiaBookEntry>, after: List<LocalUiaBookEntry>): Set<String> {
    val current = after.associate { it.id to it.remindAtMs }
    return before.filter { it.remindAtMs != null && it.remindAtMs != current[it.id] }.mapTo(mutableSetOf()) { it.id }
}

/** Makes the jobs of this UIA match its book. Returns the entries whose future
 * reminder has no job and can therefore only be shown in the room. */
internal fun reconcileLocalUiaReminders(
    board: LocalUiaReminderBoard, profile: String, uiaId: String, epoch: Long,
    entries: List<LocalUiaBookEntry>, now: Long, epochOf: (String) -> Long,
): Set<String> {
    val wanted = entries.mapNotNull { entry ->
        entry.remindAtMs?.takeIf { entry.kind == LocalUiaBookKind.Note }
            ?.let { LocalUiaReminder(profile, uiaId, entry.id, it, epoch) }
    }.associateBy { it.entryId }
    val used = mutableSetOf<Int>()
    val kept = mutableSetOf<String>()
    for ((jobId, job) in board.pending()) {
        val keep = when {
            job == null -> false
            job.epoch != (if (job.profile == profile) epoch else epochOf(job.profile)) -> false
            job.profile != profile || job.uiaId != uiaId -> true
            else -> wanted[job.entryId] == job && kept.add(job.entryId)
        }
        if (keep) used += jobId else board.cancel(jobId)
    }
    // An overdue entry gets no new job. It would notify again on every opening
    // of the room, which shows the entry anyway.
    val missing = wanted.values.filter { it.entryId !in kept && it.dueAtMs > now }.sortedBy { it.dueAtMs }
    val roomOnly = mutableSetOf<String>()
    for (reminder in missing) {
        val jobId = LocalUiaReminderJobIds.firstOrNull { it !in used }
        val fields = localUiaReminderFields(reminder)
        // The job could not read back an id outside the accepted form.
        val readable = localUiaReminder { key -> fields[key] } == reminder
        if (jobId != null && readable && board.schedule(jobId, reminder, reminder.dueAtMs - now)) used += jobId
        else roomOnly += reminder.entryId
    }
    return roomOnly
}

internal enum class LocalUiaReminderRun { Delivered, Rescheduled, Dropped, Retry }

/** Serializes a running job against a reconcile, which may just be cancelling it. */
private val guard = Any()

internal fun runLocalUiaReminder(
    jobId: Int, reminder: LocalUiaReminder?, board: LocalUiaReminderBoard, now: () -> Long,
    epochOf: (String) -> Long, exists: (String) -> Boolean?, post: (LocalUiaReminder) -> Unit,
): LocalUiaReminderRun {
    if (reminder == null || reminder.epoch != epochOf(reminder.profile)) return LocalUiaReminderRun.Dropped
    when (exists(reminder.uiaId)) {
        true -> Unit
        false -> return LocalUiaReminderRun.Dropped
        null -> return LocalUiaReminderRun.Retry // Unknown is not the same as deleted.
    }
    return synchronized(guard) {
        val time = now()
        when {
            // Cancelled or changed since it started. A running job is still pending.
            board.pending()[jobId] != reminder -> LocalUiaReminderRun.Dropped
            // A clock change can start the job too early.
            time < reminder.dueAtMs ->
                if (board.schedule(jobId, reminder, reminder.dueAtMs - time)) LocalUiaReminderRun.Rescheduled
                else LocalUiaReminderRun.Retry
            else -> {
                post(reminder)
                LocalUiaReminderRun.Delivered
            }
        }
    }
}

private class AndroidLocalUiaReminderBoard(private val context: Context) : LocalUiaReminderBoard {
    private val scheduler = context.getSystemService(JobScheduler::class.java)

    override fun pending(): Map<Int, LocalUiaReminder?> =
        scheduler.allPendingJobs.filter { it.id in LocalUiaReminderJobIds }.associate { job ->
            val extras = job.extras
            job.id to localUiaReminder { key -> extras.getString(key) }
        }

    override fun schedule(jobId: Int, reminder: LocalUiaReminder, delayMs: Long): Boolean {
        if (jobId !in LocalUiaReminderJobIds) return false
        val extras = PersistableBundle()
        for ((key, value) in localUiaReminderFields(reminder)) extras.putString(key, value)
        return try {
            scheduler.schedule(
                JobInfo.Builder(jobId, ComponentName(context, LocalUiaReminderJob::class.java))
                    .setMinimumLatency(delayMs.coerceAtLeast(0L))
                    .setPersisted(true)
                    .setExtras(extras)
                    .build(),
            ) == JobScheduler.RESULT_SUCCESS
        } catch (_: Exception) {
            false
        }
    }

    override fun cancel(jobId: Int) {
        if (jobId in LocalUiaReminderJobIds) scheduler.cancel(jobId)
    }
}

internal object LocalUiaReminders {
    suspend fun reconcile(
        context: Context, profile: String, uiaId: String, epoch: Long, entries: List<LocalUiaBookEntry>,
    ): Set<String> {
        val app = context.applicationContext
        return withContext(Dispatchers.IO) {
            try {
                synchronized(guard) {
                    reconcileLocalUiaReminders(
                        AndroidLocalUiaReminderBoard(app), profile, uiaId, epoch, entries,
                        System.currentTimeMillis(),
                    ) { LocalUiaVaultReset.epoch(app, it) }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                futureLocalUiaReminders(entries, System.currentTimeMillis())
            }
        }
    }

    /** Removes the notification of an entry whose reminder is done, changed or deleted. */
    fun withdraw(context: Context, entryId: String) {
        context.getSystemService(NotificationManager::class.java)
            ?.cancel(ReminderTag + entryId, ReminderNotificationId)
    }
}

/** Runs without the vault: it knows only references and shows only fixed text. */
internal class LocalUiaReminderJob : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        Thread {
            val result = try {
                deliver(params)
            } catch (_: Exception) {
                LocalUiaReminderRun.Retry
            }
            jobFinished(params, result == LocalUiaReminderRun.Retry)
        }.start()
        return true
    }

    override fun onStopJob(params: JobParameters) = true

    private fun deliver(params: JobParameters): LocalUiaReminderRun {
        val extras = params.extras
        return runLocalUiaReminder(
            jobId = params.jobId,
            reminder = localUiaReminder { key -> extras.getString(key) },
            board = AndroidLocalUiaReminderBoard(applicationContext),
            now = { System.currentTimeMillis() },
            epochOf = { LocalUiaVaultReset.epoch(applicationContext, it) },
            exists = { uiaExists(it) },
            post = { postLocalUiaReminder(applicationContext, it) },
        )
    }

    /** Null if the list cannot be read. */
    private fun uiaExists(uiaId: String): Boolean? = try {
        UiaStore(filesDir.path).use { store ->
            localPersonalUiaChoices(store.listUias()).any { it.id == uiaId }
        }
    } catch (_: Exception) {
        null
    } catch (_: LinkageError) {
        null
    }
}

internal fun installLocalUiaReminderChannel(context: Context, manager: NotificationManager) {
    manager.createNotificationChannel(
        NotificationChannel(
            ReminderChannel, context.harwDisplayContext().getString(R.string.local_uia_book_channel),
            NotificationManager.IMPORTANCE_DEFAULT,
        ),
    )
}

internal fun localUiaRemindersAvailable(manager: NotificationManager) =
    manager.areNotificationsEnabled() && manager.getNotificationChannel(ReminderChannel)?.importance?.let {
        it != NotificationManager.IMPORTANCE_NONE
    } == true

private fun postLocalUiaReminder(context: Context, reminder: LocalUiaReminder) {
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    installLocalUiaReminderChannel(context, manager)
    // The room shows a due reminder in any case.
    if (!localUiaRemindersAvailable(manager)) return
    val open = Intent(context, MainActivity::class.java)
        .setAction(OpenLocalUiaReminderAction)
        // Extras do not identify a PendingIntent, the data does.
        .setData(Uri.parse("harw-reminder://local/${reminder.entryId}"))
        .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
    for ((key, value) in localUiaReminderVisitFields(reminder)) open.putExtra(key, value)
    val tap = PendingIntent.getActivity(
        context, ReminderNotificationId, open,
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val display = context.harwDisplayContext()
    val notice = NotificationCompat.Builder(context, ReminderChannel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(display.getString(R.string.local_uia_book_notice_title))
        .setContentText(display.getString(R.string.local_uia_book_notice_text))
        .setContentIntent(tap)
        .setAutoCancel(true)
        .setOnlyAlertOnce(true)
        .setCategory(NotificationCompat.CATEGORY_REMINDER)
        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
        .build()
    try {
        manager.notify(ReminderTag + reminder.entryId, ReminderNotificationId, notice)
    } catch (_: SecurityException) {
    }
}

internal object LocalUiaReminderLinks {
    /** The activity is exported, so this may be any foreign intent. */
    fun read(intent: Intent): LocalUiaReminderVisit? = try {
        localUiaReminderVisit(intent.action) { key -> intent.getStringExtra(key) }
    } catch (_: RuntimeException) {
        null
    }
}
