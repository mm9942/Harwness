package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileDodContainment
import uniffi.harw_mobile_ffi.MobileDodSnapshot

/** An unchanged page can stay composed across busy refreshes and sleep.
 * The host is the only source of publication time. Recalculate on resume. */
@Composable
internal fun MobileDodSnapshot.agedHealth(requestedAt: Long): MobileDodSnapshot {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val sample = healthWrittenUnix
    val asOf = asOfUnix
    if (source != "system" || !installed || health != "readable" ||
        sample == null || sample !in 1L..asOf || healthStale == null
    ) return copy(healthStale = null)
    if (healthStale == true) return this
    var current by remember(lifecycle, sample, asOf, requestedAt) {
        mutableStateOf(lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED) &&
            dodHealthRemaining(asOf, sample, SystemClock.elapsedRealtime() - requestedAt) > 0L)
    }
    LaunchedEffect(lifecycle, sample, asOf, requestedAt) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val remaining = dodHealthRemaining(asOf, sample, SystemClock.elapsedRealtime() - requestedAt)
            current = remaining > 0L
            if (current) {
                try { delay(remaining) } finally { current = false }
            }
        }
    }
    return if (current) this else copy(healthStale = true)
}

/** Include transit time in the 30-second budget. Sample time comes from the
 * authenticated host. The phone's wall clock never extends that budget. */
internal fun dodSampleRemaining(
    asOf: Long, sample: Long?, elapsedMillis: Long, maxAge: Long = 30L, plannedEnd: Long? = null,
): Long {
    if (sample == null || sample !in 0L..asOf || elapsedMillis < 0L || maxAge !in 0L..30L) return 0L
    val age = asOf - sample
    if (age > maxAge || (plannedEnd != null && plannedEnd <= asOf)) return 0L
    val freshness = (maxAge - age) * 1_000L + 1L
    val limit = plannedEnd?.let { minOf(31L, it - asOf) * 1_000L } ?: freshness
    return (minOf(freshness, limit) - elapsedMillis).coerceAtLeast(0L)
}

@Composable
internal fun currentSample(
    asOf: Long, sample: Long?, requestedAt: Long, maxAge: Long = 30L, plannedEnd: Long? = null,
): Boolean {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var fresh by remember(lifecycle, asOf, sample, requestedAt, maxAge, plannedEnd) { mutableStateOf(false) }
    LaunchedEffect(lifecycle, asOf, sample, requestedAt, maxAge, plannedEnd) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val remaining = dodSampleRemaining(asOf, sample, SystemClock.elapsedRealtime() - requestedAt, maxAge, plannedEnd)
            if (remaining > 0) {
                fresh = true
                try { delay(remaining) } finally { fresh = false }
            }
        }
    }
    return fresh
}

@Composable
private fun observed(value: Boolean?) = stringResource(when (value) {
    true -> R.string.dod_live_yes
    false -> R.string.dod_live_no
    null -> R.string.dod_status_unknown
})

@Composable
internal fun DodLiveContainment(sample: MobileDodContainment?, asOf: Long, requestedAt: Long) {
    if (sample == null) {
        Text(stringResource(R.string.dod_live_unknown), style = MaterialTheme.typography.bodySmall)
        return
    }
    val freezer = currentSample(asOf, sample.observedUnix, requestedAt)
    val network = currentSample(asOf, sample.networkObservedUnix, requestedAt)
    Text(stringResource(R.string.dod_live_title), style = MaterialTheme.typography.titleSmall)
    if (!freezer) {
        Text(stringResource(R.string.dod_live_expired), color = MaterialTheme.colorScheme.onSurfaceVariant)
        return
    }
    Text(stringResource(R.string.dod_live_target, sample.targetDigest), style = MaterialTheme.typography.bodySmall)
    Text(stringResource(R.string.dod_live_freeze, observed(sample.freezeRequested), observed(sample.kernelFrozen)))
    Text(stringResource(R.string.dod_live_warden, observed(sample.wardenMarkerPresent)))
    val checked = sample.wardenHoldCheckedUnix
    val deadline = sample.wardenThawAtUnix
    if (sample.wardenMarkerPresent == true && sample.freezeRequested == true && checked != null &&
        checked <= sample.observedUnix && deadline != null && currentSample(asOf, checked, requestedAt, 10L, deadline)
    ) {
        Text(stringResource(R.string.dod_timed_hold, dodTime(checked), dodTime(deadline)))
    }
    Text(dodTime(sample.observedUnix), style = MaterialTheme.typography.bodySmall)
    if (network && sample.networkGeneration != null) {
        Text(stringResource(R.string.dod_live_network, observed(sample.networkIngress), observed(sample.networkEgress)))
        Text(stringResource(R.string.dod_live_generation,
            sample.networkGeneration.toString(), dodTime(sample.networkObservedUnix)), style = MaterialTheme.typography.bodySmall)
    } else {
        Text(stringResource(R.string.dod_live_network_unknown))
    }
    Text(stringResource(R.string.dod_live_limit), style = MaterialTheme.typography.bodySmall)
}
