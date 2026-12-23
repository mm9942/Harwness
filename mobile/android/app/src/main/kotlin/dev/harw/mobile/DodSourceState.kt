package dev.harw.mobile

import androidx.annotation.StringRes
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodSnapshot

internal const val DodRankNeutral = 0
internal const val DodRankAttention = 1
internal const val DodRankAction = 2

private const val DelayedSeconds = 300L
private const val LongDelaySeconds = 3600L
private const val ClockToleranceSeconds = 60L

/** Order decides between equal ranks. The ids are stored on disk: never reuse one. */
internal enum class DodSourceKind(val id: Int) {
    Stopped(1),
    Unverified(2),
    Waiting(3),
    HealthStale(4),
    LegacyOutdated(5),
    CatchingUp(6),
    Starting(7),
    NotSetUp(8),
    Working(9),
    PastGap(10),
}

/** One thing that is known about the checking of reports. [sinceUnix] is host time, null when it is not known. */
internal data class DodSourceState(val kind: DodSourceKind, val reason: String?, val sinceUnix: Long?, val rank: Int) {
    val key: String get() = "${kind.name}|${reason.orEmpty()}|${sinceUnix ?: ""}"
}

/** Worst first. Empty means that nothing is known, so nothing is claimed.
 * [now] is the host's clock: its last answer plus the time since then. [lastInbox] is the newest
 * inbox of the same visit, for a page that reads none itself. */
internal fun dodSourceStates(
    snapshot: MobileDodSnapshot, now: Long, lastInbox: MobileDodInbox? = null,
): List<DodSourceState> {
    val dispatcher = snapshot.dispatcher
    val states = mutableListOf<DodSourceState>()
    fun add(kind: DodSourceKind, rank: Int, reason: String? = null, since: Long? = null) {
        states += DodSourceState(kind, reason, since, rank)
    }
    fun sorted() = states.sortedWith(compareByDescending<DodSourceState> { it.rank }.thenBy { it.kind })
    val stopped = snapshot.dispatcherStopped()

    if (!snapshot.installed) {
        add(DodSourceKind.NotSetUp, DodRankNeutral)
        // A missing installation already explains a refused source.
        if (stopped && dispatcher?.stop != "source_refused") {
            add(DodSourceKind.Stopped, DodRankAction, dispatcher?.stop, dispatcher?.sinceUnix)
        }
        return sorted()
    }

    when {
        dispatcher == null -> Unit
        stopped -> add(DodSourceKind.Stopped, DodRankAction, dispatcher.stop, dispatcher.sinceUnix)
        dispatcher.state == "waiting_for_source" -> {
            val since = dispatcher.sinceUnix
            when {
                since == null -> add(DodSourceKind.Starting, DodRankNeutral)
                // The host's clock was set back, so the age is not known.
                since > now + ClockToleranceSeconds -> add(DodSourceKind.Waiting, DodRankAttention)
                now - since > LongDelaySeconds -> add(DodSourceKind.Waiting, DodRankAction, since = since)
                now - since > DelayedSeconds -> add(DodSourceKind.Waiting, DodRankAttention, since = since)
                else -> add(DodSourceKind.Waiting, DodRankNeutral, since = since)
            }
        }
        dispatcher.state != "following" -> add(DodSourceKind.Unverified, DodRankAttention, "state")
    }

    val written = snapshot.healthWrittenUnix
    if (snapshot.source != "system") {
        // A refused source is the same cause.
        if (!stopped || dispatcher?.stop != "source_refused") {
            add(DodSourceKind.Unverified, DodRankAttention, "source")
        }
    } else if (snapshot.healthStale == null || written == null || written !in 1L..snapshot.asOfUnix) {
        add(DodSourceKind.Unverified, DodRankAttention, "health_age")
    } else if (snapshot.healthStale == true) {
        val rank = if (now - written > LongDelaySeconds) DodRankAction else DodRankAttention
        add(DodSourceKind.HealthStale, rank, since = written)
    }

    val known = snapshot.inbox ?: lastInbox
    if (dispatcher != null) {
        val gap = dispatcher.gap
        if (gap == null) {
            if (known?.coverageGap == true) add(DodSourceKind.CatchingUp, DodRankAttention)
        } else if (gap.closedUnix == null) {
            add(DodSourceKind.CatchingUp, DodRankAttention, gap.reason, gap.atUnix)
        } else {
            add(DodSourceKind.PastGap, DodRankNeutral, gap.reason, gap.atUnix)
        }
    } else if (known != null) {
        if (!known.sourceCurrent || known.coverageGap) add(DodSourceKind.LegacyOutdated, DodRankAttention)
    } else if (snapshot.ownerStatus == "dispatcher owner unavailable") {
        add(DodSourceKind.NotSetUp, DodRankNeutral, "assessment")
    }

    val following = dispatcher?.state == "following"
    if (following && snapshot.inbox?.sourceCurrent == false && states.none { it.rank >= DodRankAttention }) {
        add(DodSourceKind.Starting, DodRankNeutral)
    }
    val evaluated = following || (dispatcher == null && known != null && known.sourceCurrent && !known.coverageGap)
    if (evaluated && states.all { it.kind == DodSourceKind.PastGap }) add(DodSourceKind.Working, DodRankNeutral)
    return sorted()
}

@get:StringRes
internal val DodSourceState.title: Int
    get() = when (kind) {
        DodSourceKind.Stopped -> R.string.dod_notice_stopped_title
        DodSourceKind.Unverified -> when (reason) {
            "health_age" -> R.string.dod_notice_health_age_title
            "state" -> R.string.dod_notice_state_title
            else -> R.string.dod_notice_unverified_title
        }
        DodSourceKind.Waiting ->
            if (rank >= DodRankAttention) R.string.dod_notice_waiting_title else R.string.dod_notice_starting_title
        DodSourceKind.HealthStale -> R.string.dod_notice_health_title
        DodSourceKind.LegacyOutdated -> R.string.dod_notice_legacy_title
        // A past gap is only ever shown as its own sentence, never as a headline.
        DodSourceKind.CatchingUp, DodSourceKind.PastGap -> R.string.dod_notice_catching_title
        DodSourceKind.Starting -> R.string.dod_notice_starting_title
        DodSourceKind.NotSetUp ->
            if (reason == "assessment") R.string.dod_notice_assessment_title else R.string.dod_notice_setup_title
        DodSourceKind.Working -> R.string.dod_notice_working_title
    }

@get:StringRes
internal val DodSourceState.meaning: Int?
    get() = when (kind) {
        DodSourceKind.Stopped -> R.string.dod_notice_stopped_meaning
        DodSourceKind.Unverified -> R.string.dod_notice_unverified_meaning
        DodSourceKind.Waiting -> R.string.dod_notice_waiting_meaning.takeIf { rank >= DodRankAttention }
        DodSourceKind.HealthStale -> R.string.dod_notice_health_meaning
        DodSourceKind.CatchingUp -> R.string.dod_notice_catching_meaning
        DodSourceKind.NotSetUp -> R.string.dod_notice_assessment_meaning.takeIf { reason == "assessment" }
        DodSourceKind.LegacyOutdated, DodSourceKind.Starting, DodSourceKind.Working, DodSourceKind.PastGap -> null
    }

@get:StringRes
internal val DodSourceState.advice: Int?
    get() = when (kind) {
        DodSourceKind.Stopped ->
            if (reason == "state_not_durable") R.string.dod_notice_stopped_storage_advice
            else R.string.dod_notice_stopped_advice
        DodSourceKind.Unverified, DodSourceKind.HealthStale -> R.string.dod_notice_check_advice
        DodSourceKind.Waiting -> R.string.dod_notice_check_advice.takeIf { rank >= DodRankAttention }
        DodSourceKind.LegacyOutdated -> R.string.dod_notice_legacy_advice
        DodSourceKind.CatchingUp -> R.string.dod_notice_catching_advice
        DodSourceKind.NotSetUp -> R.string.dod_notice_setup_advice.takeIf { reason != "assessment" }
        DodSourceKind.Starting, DodSourceKind.Working, DodSourceKind.PastGap -> null
    }

/** Takes the formatted time. Only for a known [DodSourceState.sinceUnix]. */
@get:StringRes
internal val DodSourceState.sinceLabel: Int?
    get() = when (kind) {
        DodSourceKind.Stopped -> R.string.dod_notice_since_at_least
        DodSourceKind.Waiting -> R.string.dod_notice_since_check
        DodSourceKind.HealthStale -> R.string.dod_notice_since_report
        DodSourceKind.CatchingUp -> R.string.dod_notice_since_gap
        else -> null
    }

internal val DodSourceState.tone: DodTone
    get() = when {
        rank >= DodRankAction -> DodTone.Action
        rank == DodRankAttention -> DodTone.Attention
        kind == DodSourceKind.Working -> DodTone.Good
        else -> DodTone.Neutral
    }

/** The existing category, so its switch in the settings also decides about this alert. */
internal val DodSourceState.notification: DodNotificationKind
    get() = if (kind == DodSourceKind.HealthStale) DodNotificationKind.Coverage else DodNotificationKind.Dispatch
