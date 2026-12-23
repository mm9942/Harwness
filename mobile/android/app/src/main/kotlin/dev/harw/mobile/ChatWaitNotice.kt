package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import kotlinx.coroutines.delay

/** Countdown of a provider rate-limit wait, shown at the running indicator. */
@Composable
internal fun ChatWaitNotice(untilMillis: Long?, modifier: Modifier = Modifier) {
    if (untilMillis == null) return
    // Wall clock: the core stamps the end in Unix milliseconds.
    var now by remember(untilMillis) { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(untilMillis) {
        while (true) {
            now = System.currentTimeMillis()
            val left = untilMillis - now
            if (left <= 0) break
            delay((left - 1) % 1000 + 1)
        }
    }
    val seconds = chatWaitSeconds(untilMillis, now)
    Text(
        if (seconds == 0) {
            stringResource(R.string.session_rate_limited_due)
        } else {
            stringResource(R.string.session_rate_limited_retry, seconds)
        },
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = modifier,
    )
}

/** Seconds left, rounded up; zero once the retry is due. */
internal fun chatWaitSeconds(untilMillis: Long, nowMillis: Long): Int {
    val left = (untilMillis - nowMillis).coerceAtLeast(0)
    return (left / 1000 + if (left % 1000 > 0) 1 else 0).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
}
