package dev.harw.mobile

import android.app.KeyguardManager
import android.content.Intent
import android.os.Bundle
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle

/** An explicit immutable PendingIntent is the only entry. Never forward a URI
 * or extras into the exported activity's ordinary workspace link handling. */
internal class DodWakeActivity : MainActivity() {
    var wakeLink: String? = null
        private set

    override fun onCreate(savedInstanceState: Bundle?) {
        wakeLink = intent?.dataString
        setIntent(Intent(Intent.ACTION_MAIN))
        super.onCreate(savedInstanceState)
    }
}

@Composable
internal fun DodWakeDestination(
    connection: HarwConnection, authorization: ApprovalAuthorization, link: String?, close: () -> Unit,
) {
    val context = LocalContext.current
    val lock = remember(context) { context.getSystemService(KeyguardManager::class.java) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val phase by lifecycle.currentStateFlow.collectAsState()
    val state by connection.state.collectAsState()
    val registration by connection.dodWake.status.collectAsState()
    val visit = remember(link) { DodWakeVisit.of(connection.state.value) }
    val route = remember(visit) { DodRoute(visit?.scope, inbox = true) }
    val sections = rememberDodSectionState(route)
    var grant by remember(link) { mutableStateOf<DodWakeGrant?>(null) }
    var checked by remember(link) { mutableStateOf(false) }
    fun unlocked() = lifecycle.currentState == Lifecycle.State.RESUMED && lock?.isDeviceLocked == false
    fun current(): Boolean {
        val opened = grant ?: return false
        val live = connection.dodWake.status.value
        return unlocked() && !dodWakeSuppressed && opened.current(dodWakeNow()) &&
            (opened.standing || !live.rotating) && opened.sameConsent(live.grant) &&
            visit != null && visit == DodWakeVisit.of(connection.state.value)
    }
    DisposableEffect(route) { onDispose { authorization.cancel() } }
    LaunchedEffect(route) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (!checked && unlocked() && visit != null) {
                val opened = connection.dodWake.open(link, visit)
                if (unlocked()) {
                    grant = opened
                    checked = true
                }
            }
        }
    }
    Column(
        Modifier.fillMaxSize().dodSwipe(route.visit) { sections.swipe(it) }
            .windowInsetsPadding(WindowInsets.safeDrawing),
    ) {
        HarwHeader(title = stringResource(R.string.workspace_security_center), onBack = close) {}
        val active = DodWakeVisit.of(state)
        if (phase == Lifecycle.State.RESUMED && registration.grant != null && active == visit && current()) {
            DodScreen(connection, state, authorization, route, sections, Modifier.weight(1f), routeCurrent = ::current)
        } else {
            val message = when {
                visit == null || active == null -> R.string.dod_wake_offline
                checked || visit != active -> R.string.dod_alert_expired
                else -> R.string.dod_status_loading
            }
            Text(stringResource(message), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        }
    }
}
