package dev.harw.mobile

internal const val UpdateBase = "https://upd.harw.dev"

internal enum class AppReleaseChannel(val wire: String) {
    Stable("stable"), Beta("beta");

    fun path(endpoint: String): String = "$UpdateBase/v1/$endpoint?channel=$wire"
}

internal data class UpdateInfo(
    val versionCode: Int,
    val versionName: String,
    val notes: String,
    val apkUrl: String,
    val sha256: String,
    val size: Long,
    val channel: AppReleaseChannel = AppReleaseChannel.Stable,
)

/** GET and SSE can finish out of order. Published version codes increase within a channel. */
internal fun newestUpdate(
    release: AppReleaseChannel,
    installed: Int,
    current: UpdateInfo?,
    received: UpdateInfo,
): UpdateInfo? = listOfNotNull(received, current)
    .filter { it.channel == release && it.versionCode > installed }
    .maxByOrNull { it.versionCode }

internal fun updateSnoozed(code: Int, deferredCode: Int, deferredAt: Long, now: Long): Boolean =
    code == deferredCode && deferredAt > 0L && now >= deferredAt && now - deferredAt < 24 * 3600_000L

/** A network may serve the manifest while blocking the long-lived event stream. */
internal fun nextUpdateCheckDelay(previous: Long, succeeded: Boolean): Long = when {
    succeeded -> 30 * 60_000L
    previous <= 0L || previous > 5 * 60_000L -> 30_000L
    else -> (previous * 2).coerceAtMost(5 * 60_000L)
}

internal fun pendingUpdate(
    offer: UpdateInfo?,
    pending: UpdateInfo?,
    snoozed: Boolean,
    manual: Boolean,
): UpdateInfo? = offer?.takeIf { manual || !snoozed || it == pending }

internal fun consumeUpdateEvents(lines: Sequence<String>, active: () -> Boolean, onUpdate: (String) -> Unit) {
    var event = ""
    for (line in lines) {
        // Check heartbeats too. They can otherwise keep a stopped Activity's reader alive indefinitely.
        if (!active()) return
        when {
            line.startsWith("event:") -> event = line.removePrefix("event:").trim()
            line.startsWith("data:") && event == "update" -> onUpdate(line.removePrefix("data:").trim())
            line.isEmpty() -> event = ""
        }
    }
}
