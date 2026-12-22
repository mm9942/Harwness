package dev.harw.mobile

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.LocalAssistantSetup
import uniffi.harw_mobile_ffi.UiaProfile
import uniffi.harw_mobile_ffi.UiaStore

internal data class LocalPersonalUiaChoice(val id: String, val name: String)

internal data class LocalPersonalUiaSource(
    val deviceNodeId: String?,
    val sessionResetEpoch: Long,
    val generation: Long?,
)

/** Reading the app's definitions works before the local host has started. */
internal fun WorkspaceState.localPersonalUiaSource(): LocalPersonalUiaSource? {
    if (!local || !canSetUp || stopping || forgetting || phase == ConnectionPhase.REVOKED) return null
    return LocalPersonalUiaSource(deviceNodeId, sessionResetEpoch, generation)
}

internal fun localPersonalUiaChoices(profiles: List<UiaProfile>): List<LocalPersonalUiaChoice> {
    // Session assignment uses only the exact definition ID. A duplicate cannot
    // identify which definition the user selected, even if the names differ.
    val counts = profiles.groupingBy { it.id }.eachCount()
    return profiles.mapNotNull { profile ->
        if (profile.id.isBlank() || counts[profile.id] != 1) null
        else LocalPersonalUiaChoice(profile.id, profile.name)
    }
}

/** The device setting as the assistant page needs it. readLocalAssistant reports
 * "not set" and "gone" as one state, but the page has a message for each. */
internal sealed interface LocalUiaSetting {
    data class Chosen(val choice: LocalPersonalUiaChoice) : LocalUiaSetting
    data object NotSet : LocalUiaSetting
    data object Missing : LocalUiaSetting
}

internal fun localUiaSetting(setup: LocalAssistantSetup): LocalUiaSetting {
    val id = setup.uiaId
    return when {
        id.isNullOrBlank() -> LocalUiaSetting.NotSet
        !setup.available -> LocalUiaSetting.Missing
        else -> LocalUiaSetting.Chosen(LocalPersonalUiaChoice(id, setup.name))
    }
}

/** A failed read throws. [PersonalUiaDirectoryRows] shows it as a failure, not as an unset choice. */
internal suspend fun readLocalUiaSetting(context: Context): LocalUiaSetting = withContext(Dispatchers.IO) {
    localUiaSetting(UiaStore(context.filesDir.path).use { it.localAssistant() })
}

/** How long a tap waits for a host that shows no progress. */
internal const val LocalUiaOpenLimitMs = 15_000L

internal enum class LocalUiaOpenProblem { NotIncluded, HostFailed, Unavailable, ProfileChanged, VaultBusy }

/**
 * One tap on a phone UIA. [profile] is the only local profile it may open in, null while unknown.
 * [epoch] is set only by a reminder.
 */
internal class LocalUiaOpenRequest(
    val choice: LocalPersonalUiaChoice,
    val previousLocal: Boolean,
    val previousChosen: Boolean,
    val profile: String?,
    val epoch: Long?,
)

internal class LocalUiaOpenStopped(
    val choice: LocalPersonalUiaChoice,
    val problem: LocalUiaOpenProblem,
    val detail: String?,
)

/** What the wait needs to know about the local host. [profile] is null while unknown. */
internal data class LocalUiaOpenHost(
    val online: Boolean,
    val connecting: Boolean,
    val blocked: Boolean,
    val profile: String?,
)

internal fun WorkspaceState.localUiaOpenHost(profile: String?) = LocalUiaOpenHost(
    online = online,
    connecting = hasConnection && !online,
    blocked = !canSetUp || forgetting || phase == ConnectionPhase.REVOKED,
    profile = profile,
)

internal sealed interface LocalUiaOpenStep {
    /** Check again after [ms], or only when the host changes. */
    data class Wait(val ms: Long?) : LocalUiaOpenStep
    data object Open : LocalUiaOpenStep
    data class Stop(val problem: LocalUiaOpenProblem) : LocalUiaOpenStep
}

/** The pending tap. It survives a rotation in the window model, but not the process. */
internal class LocalUiaOpening {
    var pending by mutableStateOf<LocalUiaOpenRequest?>(null)
        private set
    var stopped by mutableStateOf<LocalUiaOpenStopped?>(null)
        private set

    /** True only right after a tap. The page forgets its own state while the room covers it. */
    var autoOpen by mutableStateOf(false)

    var reminder by mutableStateOf<LocalUiaReminderVisit?>(null)

    // The host was seen starting or online since the tap. An old FAILED phase is no answer to it.
    private var started = false
    private var waitingOnline: Boolean? = null
    private var waitingSince = 0L

    // Two taps on the same reminder give equal visits. The later one replaces the earlier one.
    fun takeReminder(expected: LocalUiaReminderVisit): Boolean {
        if (reminder != expected) return false
        reminder = null
        return true
    }

    fun begin(
        choice: LocalPersonalUiaChoice,
        included: Boolean,
        previousLocal: Boolean,
        previousChosen: Boolean,
        profile: String?,
        epoch: Long? = null,
    ): LocalUiaOpenRequest? {
        if (pending != null) return null
        if (!included) {
            stopped = LocalUiaOpenStopped(choice, LocalUiaOpenProblem.NotIncluded, null)
            return null
        }
        stopped = null
        started = false
        waitingOnline = null
        return LocalUiaOpenRequest(choice, previousLocal, previousChosen, profile, epoch).also { pending = it }
    }

    fun next(request: LocalUiaOpenRequest, host: LocalUiaOpenHost, now: Long): LocalUiaOpenStep {
        if (pending !== request) return LocalUiaOpenStep.Wait(null)
        if (host.online) started = true
        if (host.online && host.profile != null) {
            return if (request.profile == null || request.profile == host.profile) LocalUiaOpenStep.Open
            else LocalUiaOpenStep.Stop(LocalUiaOpenProblem.ProfileChanged)
        }
        if (host.blocked) return LocalUiaOpenStep.Stop(LocalUiaOpenProblem.HostFailed)
        if (host.connecting) {
            started = true
            waitingOnline = null
            return LocalUiaOpenStep.Wait(null)
        }
        if (!host.online && started) return LocalUiaOpenStep.Stop(LocalUiaOpenProblem.HostFailed)
        if (waitingOnline != host.online) {
            waitingOnline = host.online
            waitingSince = now
        }
        val rest = waitingSince + LocalUiaOpenLimitMs - now
        return when {
            rest > 0L -> LocalUiaOpenStep.Wait(rest)
            // Online without a profile: this phone has no engine for the private assistant.
            host.online -> LocalUiaOpenStep.Stop(LocalUiaOpenProblem.Unavailable)
            else -> LocalUiaOpenStep.Stop(LocalUiaOpenProblem.HostFailed)
        }
    }

    /** True once, for the caller that may open the room. */
    fun take(request: LocalUiaOpenRequest): Boolean {
        if (pending !== request) return false
        pending = null
        stopped = null
        return true
    }

    fun stop(request: LocalUiaOpenRequest, problem: LocalUiaOpenProblem, detail: String?): Boolean {
        if (pending !== request) return false
        pending = null
        stopped = LocalUiaOpenStopped(request.choice, problem, detail)
        return true
    }

    /** Leaves [reminder] alone: its own navigation comes through here too. */
    fun cancel(): LocalUiaOpenRequest? {
        val previous = pending
        pending = null
        stopped = null
        autoOpen = false
        return previous
    }
}

/** The UIA a reminder may open. Null for a reset vault, an unreadable list or a deleted UIA. */
internal fun localUiaReminderChoice(
    visit: LocalUiaReminderVisit,
    listed: List<LocalPersonalUiaChoice>?,
    epoch: Long,
): LocalPersonalUiaChoice? = if (visit.epoch != epoch) null else listed?.singleOrNull { it.id == visit.uiaId }
