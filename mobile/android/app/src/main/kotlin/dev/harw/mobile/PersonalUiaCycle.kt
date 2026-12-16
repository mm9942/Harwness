package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.time.Duration
import java.time.Instant
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaCycleStartResult

internal typealias PersonalUiaCycle = PersonalUiaCycleReview<PersonalUiaReceiptEntry, MobilePersonalUiaActivityReference>

/** Only the local ID can be handed back to the same visit. The native proof never enters Android. */
internal class PersonalUiaCycleOffer<A : Any>(
    val id: String,
    val activity: A,
    val document: ByteArray,
    val readTargets: UInt,
    val checks: UInt,
    val tokenBudget: ULong,
    val dueAt: String,
    val expiresAt: String,
    val validUntil: String,
) {
    fun remainingMillis(now: Instant = Instant.now()): Long {
        val deadline = minOf(Instant.parse(validUntil), Instant.parse(expiresAt))
        return Duration.between(now, deadline).toMillis().coerceAtLeast(0)
    }
}

/** Main-thread state for one exact sender in one foreground visit. Never saved by Compose. */
internal class PersonalUiaCycleReview<Receipt : Any, A : Any>(
    private val sender: Receipt,
    text: String,
    private val discard: (String) -> Unit,
    private val now: () -> Instant = { Instant.now() },
) {
    var request by mutableStateOf<String?>(text)
        private set
    var offer by mutableStateOf<PersonalUiaCycleOffer<A>?>(null)
        private set
    var selected by mutableStateOf<A?>(null)
        private set
    var notice by mutableStateOf<Int?>(null)
        private set
    private var operation by mutableStateOf<Job?>(null)
    private var originalActivity: A? = null
    val busy: Boolean get() = operation != null || offer != null
    val available: Boolean get() = request != null && !busy && selected == null

    fun owns(receipt: Receipt?) = sender === receipt

    fun reviewing(activity: A?) = offer != null && originalActivity === activity

    private fun release(value: PersonalUiaCycleOffer<A>) {
        value.document.fill(0)
        discard(value.id)
    }

    fun dismiss(value: PersonalUiaCycleOffer<A>, expired: Boolean = false) {
        if (offer !== value) return
        offer = null
        notice = if (expired) R.string.personal_uia_cycle_expired else null
        release(value)
    }

    fun close() {
        request = null
        operation?.cancel()
        offer?.let { dismiss(it) }
        notice = null
    }

    suspend fun preview(
        previous: A?,
        current: () -> Boolean,
        fetch: suspend () -> PersonalUiaCycleOffer<A>,
    ) {
        if (!available || !current()) return
        val job = currentCoroutineContext().job
        job.ensureActive()
        operation = job
        originalActivity = previous
        notice = R.string.personal_uia_cycle_loading
        var fetched: PersonalUiaCycleOffer<A>? = null
        try {
            val value = fetch()
            fetched = value
            job.ensureActive()
            if (!current() || request == null) return
            if (value.remainingMillis(now()) == 0L) {
                notice = R.string.personal_uia_cycle_expired
                return
            }
            offer = value
            notice = null
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (current() && request != null) notice = R.string.personal_uia_cycle_unavailable
        } finally {
            if (fetched != null && offer !== fetched) release(fetched)
            operation = null
            if (notice == R.string.personal_uia_cycle_loading) notice = null
        }
    }

    /** The only admission path. Saving is mandatory, including on an uncertain or cancelled reply. */
    suspend fun start(
        value: PersonalUiaCycleOffer<A>,
        current: (A?) -> Boolean,
        save: suspend (A, ByteArray) -> Boolean,
        confirm: suspend (String) -> MobilePersonalUiaCycleStartResult,
    ) {
        if (operation != null || offer !== value || request == null) return
        if (!current(originalActivity) || value.remainingMillis(now()) == 0L) {
            dismiss(value, expired = true)
            return
        }
        val job = currentCoroutineContext().job
        job.ensureActive()
        operation = job
        offer = null
        notice = R.string.personal_uia_cycle_saving
        try {
            if (!save(value.activity, value.document)) {
                notice = R.string.personal_uia_cycle_save_failed
                return
            }
            job.ensureActive()
            if (!current(value.activity) || request == null || value.remainingMillis(now()) == 0L) {
                notice = R.string.personal_uia_cycle_expired
                return
            }
            // Consume locally before crossing the bridge. A missing reply can only lead to a status read.
            selected = value.activity
            request = null
            notice = R.string.personal_uia_cycle_starting
            val result = confirm(value.id)
            job.ensureActive()
            if (current(value.activity)) {
                notice = when (result) {
                    MobilePersonalUiaCycleStartResult.ADMITTED -> R.string.personal_uia_cycle_admitted
                    MobilePersonalUiaCycleStartResult.ALREADY_ADMITTED -> R.string.personal_uia_cycle_already
                    MobilePersonalUiaCycleStartResult.OUTCOME_UNKNOWN -> R.string.personal_uia_cycle_unknown
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            notice = if (selected == null) R.string.personal_uia_cycle_save_failed else R.string.personal_uia_cycle_unknown
        } finally {
            release(value)
            operation = null
            if (notice == R.string.personal_uia_cycle_starting) notice = R.string.personal_uia_cycle_unknown
            if (notice == R.string.personal_uia_cycle_saving) notice = null
        }
    }
}
