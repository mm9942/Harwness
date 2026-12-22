package dev.harw.mobile

import uniffi.harw_mobile_ffi.FinishedCategory
import uniffi.harw_mobile_ffi.MobileAgent
import uniffi.harw_mobile_ffi.MobileAgentState
import uniffi.harw_mobile_ffi.MobileJob
import java.time.OffsetDateTime
import java.time.format.DateTimeParseException
import kotlin.math.max
import kotlin.math.min

// Mirrors the terminal states of `job_outcome` in mobile/rust/src/mission.rs.
private val TERMINAL_JOB_STATES = setOf(
    "completed", "complete", "done", "succeeded", "success", "ok",
    "failed", "error", "timed_out", "timeout", "dead",
    "cancelled", "canceled", "aborted", "stopped",
)

internal fun missionCardHeightDp(sideDp: Float, availableHeightDp: Float, panelDp: Float, stripDp: Float, imeVisible: Boolean): Float =
    // Owner decision 2026-11-22: two thirds of a square, the cards were too tall.
    (sideDp * 2f / 3f).let { target -> if (!imeVisible) target else min(target, max(72f, availableHeightDp - panelDp - stripDp - 190f)) }

internal fun missionHeaderMaxHeightDp(availableHeightDp: Float): Float = max(0f, availableHeightDp - 184f)

/** Converts a monotonic tick into the wall-time domain of a freshly observed agent start. */
internal data class MissionClockAnchor(val wallMs: Long, val elapsedMs: Long) {
    fun wallAt(nowElapsedMs: Long): Long = wallMs + (nowElapsedMs - elapsedMs).coerceAtLeast(0)
}

/** The single-line live preview favors the newest reasoning, including after a line break. */
internal fun reasoningPreview(reasoning: String): String =
    reasoning.trimEnd().substringAfterLast('\n').trim()

internal fun formatElapsed(startedMs: Long, nowMs: Long): String {
    val elapsedMs = nowMs - startedMs
    if (elapsedMs <= 0L) return "0s"
    val seconds = elapsedMs / 1000L
    return when {
        seconds < 60L -> "${seconds}s"
        seconds < 3600L -> "${seconds / 60L}m${(seconds % 60L).toString().padStart(2, '0')}s"
        else -> "${seconds / 3600L}h${((seconds % 3600L) / 60L).toString().padStart(2, '0')}m"
    }
}

internal fun rolePrefix(role: String, width: Int = 12): String =
    if (role.length > width) role.take(width - 1) + "…" else role.padEnd(width)

internal fun finishedSummary(categories: List<FinishedCategory>): String =
    categories.joinToString(" · ") { category ->
        buildString {
            append(category.label)
            append(" ×")
            append(category.total)
            if (category.ok > 0u) append(" ✓").append(category.ok)
            if (category.failed > 0u) append(" ✗").append(category.failed)
            if (category.cancelled > 0u) append(" ⊘").append(category.cancelled)
        }
    }

internal fun agentStateLabelResource(state: MobileAgentState): Int =
    when (state) {
        MobileAgentState.RUNNING -> R.string.session_work_agent_thinking
        MobileAgentState.WAITING -> R.string.session_work_agent_waiting
        MobileAgentState.DONE -> R.string.session_work_agent_done
        MobileAgentState.FAILED -> R.string.session_work_agent_failed
    }

/** Null for an unknown state code, which the caller shows as it is. */
internal fun jobStateLabelResource(state: String): Int? =
    when (state.lowercase()) {
        "queued" -> R.string.session_work_job_queued
        "running" -> R.string.session_work_job_running
        "suspended" -> R.string.session_work_job_suspended
        "blocked" -> R.string.session_work_job_blocked
        "completed", "complete", "done", "succeeded", "success", "ok" -> R.string.session_work_job_done
        "failed", "error" -> R.string.session_work_job_failed
        "timed_out", "timeout" -> R.string.session_work_job_timed_out
        "cancelled", "canceled" -> R.string.session_work_job_cancelled
        else -> null
    }

private fun agentActive(agent: MobileAgent): Boolean =
    agent.state == MobileAgentState.RUNNING || agent.state == MobileAgentState.WAITING

internal fun activeAgents(agents: List<MobileAgent>): Int = agents.count(::agentActive)

private fun jobActive(job: MobileJob): Boolean = job.state.lowercase() !in TERMINAL_JOB_STATES

internal fun activeJobs(jobs: List<MobileJob>): Int = jobs.count(::jobActive)

/** Compact card only. Keep the full session job list and the independent finished tally. */
internal fun missionJobRows(agents: List<MobileAgent>, jobs: List<MobileJob>): List<MobileJob> {
    // The host uses the child session ID as workId for orchestration jobs.
    // Keep an unmatched or transitioning job visible until the child row covers its state.
    val children = agents.filter { it.parent != null }.associateBy { it.id }
    val listed = jobs.filterNot { job ->
        job.kind == "agent" && children[job.workId]?.let(::agentActive) == jobActive(job)
    }
    val (active, finished) = listed.partition(::jobActive)
    // The live frame has no host end time. Prefer later snapshot rows on equal receipt times.
    return active + finished.asReversed().sortedByDescending { it.updatedMs }.take(3)
}

internal enum class SessionFreshness { Live, Stale, Offline }

internal fun sessionFreshness(online: Boolean, workspaceGeneration: Long?, windowGeneration: Long?): SessionFreshness =
    when {
        !online -> SessionFreshness.Offline
        workspaceGeneration != null && windowGeneration == workspaceGeneration -> SessionFreshness.Live
        else -> SessionFreshness.Stale
    }

internal fun approvalRemainingMs(timeoutAt: String, nowMs: Long): Long? {
    if (timeoutAt.isBlank()) return null
    val expiresMs = try {
        OffsetDateTime.parse(timeoutAt.trim()).toInstant().toEpochMilli()
    } catch (_: DateTimeParseException) {
        return null
    }
    return expiresMs - nowMs
}

internal fun formatRemaining(remainingMs: Long): String =
    if (remainingMs <= 0L) "expired" else formatElapsed(0L, remainingMs)

internal fun missionSummary(agents: String?, jobs: String?, idle: String): String =
    listOfNotNull(agents, jobs).joinToString(" · ").ifEmpty { idle }
