package dev.harw.mobile

import android.content.Context
import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaTranscript
import uniffi.harw_mobile_ffi.MobilePersonalUiaTranscriptConversation
import uniffi.harw_mobile_ffi.MobilePersonalUiaTranscriptMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaTranscriptStep as TranscriptStep

/** The native document limit with room for the sealed envelope. */
internal const val MaxPersonalUiaCopyBytes = 512L * 1024 + 4096

private const val OfflineCopyList = "assistant:offline-copies"
private const val OfflineCopyItem = "copy"
private const val MaxOfflineCopies = 16
private val OfflineCopyWaits = longArrayOf(0L, 3_000L, 10_000L)

/** Every erasure raises this before it waits for the storage, so no older write comes after it. */
private val offlineCopyTicket = AtomicLong()

/** Raised after a copy was switched on or off. */
internal val offlineCopyChanges = MutableStateFlow(0L)

internal class PersonalUiaOfflineOwner(val instanceId: String, val name: String)

/**
 * The sealed copies of one profile and the list of assistants they are switched on for. No entry
 * means off. The list is kept with the waiting messages and leaves with the profile. The copies have
 * their own directory, because they already go when another profile is selected.
 */
internal class PersonalUiaOfflineCopies private constructor(
    private val context: Context,
    private val owner: ChatFileOwner,
    private val profileId: String,
    private val listKey: FollowUpKey,
) {
    companion object {
        /** Null while the profile or this device is not completely known, and after a revocation. */
        fun of(context: Context, state: WorkspaceState): PersonalUiaOfflineCopies? {
            val scope = state.personalUiaReceiptScope() ?: return null
            val owner = ChatFileOwner.of(state)
            val list = FollowUpKey.of(ChatFileSlot(owner, OfflineCopyList)) ?: return null
            return PersonalUiaOfflineCopies(context.applicationContext, owner, scope.visit.id, list)
        }

        /** Taken before the read that a later write depends on. */
        fun ticket(): Long = offlineCopyTicket.get()

        /** For [state] before its profile, device or authorization was lost. Fences writes at once. */
        fun eraseProfile(context: Context, scope: CoroutineScope, state: WorkspaceState) {
            offlineCopyTicket.incrementAndGet()
            val profile = state.profileCatalog.activeId ?: return
            val app = context.applicationContext
            scope.launch(Dispatchers.IO) {
                try {
                    SharedStorageLock.withLock { DeviceStore(app).personalUiaCopies.eraseProfile(profile) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // What is left stays sealed, and the native check refuses it under another binding.
                }
            }
        }
    }

    /** Assistants with a copy, whether or not anything is saved yet. */
    suspend fun list(): List<PersonalUiaOfflineOwner> = onDisk(emptyList()) { store ->
        if (!store.selected()) emptyList()
        else store.enabledCopies().map { PersonalUiaOfflineOwner(it.id, it.text) }
    }

    /** Null means that this could not be read now. */
    suspend fun enabled(instanceId: String): Boolean? = onDisk(null) { store ->
        store.selected() && store.isEnabled(instanceId)
    }

    suspend fun enable(instanceId: String, name: String): Boolean = fenced(false, changed = true) { store ->
        val copy = copyKey(instanceId)
        if (copy == null || name.isBlank() || !store.selected()) return@fenced false
        val enabled = store.enabledCopies()
        val others = enabled.filter { it.id != instanceId }
        if (others.size >= MaxOfflineCopies) return@fenced false
        // Nothing from an earlier consent comes back.
        if (others.size == enabled.size) store.personalUiaCopies.delete(copy)
        store.followUps.save(listKey, FollowUpQueue(others + FollowUp(instanceId, name)))
        true
    }

    /** The copy goes first, so a failure still shows the switch as on. */
    suspend fun disable(instanceId: String): Boolean = fenced(false, changed = true) { store ->
        val copy = copyKey(instanceId) ?: return@fenced false
        store.personalUiaCopies.delete(copy)
        val kept = store.enabledCopies().filter { it.id != instanceId }
        store.followUps.save(listKey, FollowUpQueue(kept))
        true
    }

    /** The plain document. The caller wipes it. A copy that cannot be read is deleted. */
    suspend fun read(instanceId: String): ByteArray? = onDisk(null) { store ->
        val copy = copyKey(instanceId)
        if (copy == null || !store.selected() || !store.isEnabled(instanceId)) return@onDisk null
        val saved = when (val found = store.personalUiaCopies.load(copy)) {
            FollowUpLoad.Missing -> return@onDisk null
            FollowUpLoad.Unreadable -> null
            is FollowUpLoad.Found -> found.queue.items.singleOrNull()
        }
        if (saved == null || saved.id != OfflineCopyItem || saved.images.isNotEmpty()) {
            store.personalUiaCopies.delete(copy)
            return@onDisk null
        }
        saved.text.encodeToByteArray()
    }

    /** False if anything was erased or switched since [ticket], or if it could not be saved. */
    suspend fun write(instanceId: String, document: ByteArray, ticket: Long): Boolean = onDisk(false) { store ->
        val copy = copyKey(instanceId)
        if (copy == null || ticket != offlineCopyTicket.get() || !store.selected() || !store.isEnabled(instanceId)) {
            return@onDisk false
        }
        try {
            val text = document.decodeToString(throwOnInvalidSequence = true)
            store.personalUiaCopies.save(copy, FollowUpQueue(listOf(FollowUp(OfflineCopyItem, text))))
        } catch (error: Exception) {
            // The older copy can hold a message that the host has deleted.
            store.personalUiaCopies.delete(copy)
            throw error
        }
        true
    }

    /** Deletes only the copy. The switch stays on. */
    suspend fun erase(instanceId: String) = fenced(Unit) { store ->
        copyKey(instanceId)?.let(store.personalUiaCopies::delete)
        Unit
    }

    /** After a complete list of the assistants this device may still use. The others lose copy and switch. */
    suspend fun retain(instanceIds: Set<String>) = fenced(Unit) { store ->
        if (!store.selected()) return@fenced
        val (kept, gone) = store.enabledCopies().partition { it.id in instanceIds }
        if (gone.isEmpty()) return@fenced
        gone.forEach { row -> copyKey(row.id)?.let(store.personalUiaCopies::delete) }
        store.followUps.save(listKey, FollowUpQueue(kept))
        offlineCopyChanges.update { it + 1 }
    }

    private fun copyKey(instanceId: String): FollowUpKey? =
        FollowUpKey.of(ChatFileSlot(owner, "${personalFollowUps(instanceId)}:offline-copy"))

    private fun DeviceStore.selected(): Boolean =
        !hasPendingReset() && readSessionProfiles().activeId == profileId

    private fun DeviceStore.isEnabled(instanceId: String): Boolean = enabledCopies().any { it.id == instanceId }

    /** A damaged list switches everything off and leaves no copy behind. */
    private fun DeviceStore.enabledCopies(): List<FollowUp> {
        val rows = when (val saved = followUps.load(listKey)) {
            FollowUpLoad.Missing -> return emptyList()
            FollowUpLoad.Unreadable -> null
            is FollowUpLoad.Found -> saved.queue.items
        }
        if (rows != null && rows.size <= MaxOfflineCopies && rows.all { it.text.isNotBlank() && it.images.isEmpty() }) {
            return rows
        }
        personalUiaCopies.eraseProfile(profileId)
        followUps.delete(listKey)
        return emptyList()
    }

    /** Finishes also when the page is left. */
    private suspend fun <T> fenced(failed: T, changed: Boolean = false, use: (DeviceStore) -> T): T {
        offlineCopyTicket.incrementAndGet()
        return withContext(NonCancellable) {
            val result = onDisk(failed, use)
            if (changed) offlineCopyChanges.update { it + 1 }
            result
        }
    }

    private suspend fun <T> onDisk(failed: T, use: (DeviceStore) -> T): T = withContext(Dispatchers.IO) {
        try {
            SharedStorageLock.withLock { use(DeviceStore(context)) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            failed
        }
    }
}

/** Keeps the copy equal to the newest page in view. Nothing here reads a message from the screen. */
@Composable
internal fun PersonalUiaOfflineCopyEffect(
    connection: HarwConnection,
    access: PersonalUiaAccess?,
    history: PersonalUiaHistoryView?,
    older: Boolean,
    thread: PersonalUiaThread?,
) {
    val context = LocalContext.current.applicationContext
    val changes by offlineCopyChanges.collectAsState()
    LaunchedEffect(connection, access, history, older, thread?.id, changes) {
        if (access == null) return@LaunchedEffect
        val instance = access.conversationOwner() ?: return@LaunchedEffect
        val copies = PersonalUiaOfflineCopies.of(context, connection.state.value) ?: return@LaunchedEffect
        if (copies.enabled(instance) != true) return@LaunchedEffect
        val offered = access.offeredFunctions()
        // A retired visit offers nothing, which proves nothing about the rights.
        if (access.presentation() == null) return@LaunchedEffect
        if (MobilePersonalUiaFunction.TRANSCRIPT !in offered) {
            copies.erase(instance)
            return@LaunchedEffect
        }
        if (history == null || older) return@LaunchedEffect
        for (wait in OfflineCopyWaits) {
            delay(wait)
            if (updateOfflineCopy(copies, instance, access, thread)) return@LaunchedEffect
        }
    }
}

/** False if another attempt can still change the copy. */
private suspend fun updateOfflineCopy(
    copies: PersonalUiaOfflineCopies, instance: String, access: PersonalUiaAccess, thread: PersonalUiaThread?,
): Boolean {
    val ticket = PersonalUiaOfflineCopies.ticket()
    val previous = copies.read(instance)
    val step = try {
        access.updateTranscript(previous, thread?.id, thread?.name)
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        return false
    } finally {
        previous?.fill(0)
    }
    return when (step) {
        null, TranscriptStep.Keep -> true
        TranscriptStep.Later -> false
        TranscriptStep.Erase -> {
            copies.erase(instance)
            true
        }
        is TranscriptStep.Write -> replaceOfflineCopy(copies, instance, step.document, ticket)
    }
}

/** A pause ends the visit, but not this write. */
private suspend fun replaceOfflineCopy(
    copies: PersonalUiaOfflineCopies, instance: String, document: ByteArray, ticket: Long,
): Boolean = withContext(NonCancellable) {
    try {
        copies.write(instance, document, ticket)
    } finally {
        document.fill(0)
    }
}

internal val personalUiaTranscriptSlot = PersonalUiaSlot(management = { PersonalUiaOfflineCopySwitch(it) })

@Composable
private fun PersonalUiaOfflineCopySwitch(props: PersonalUiaSlotProps) {
    val context = LocalContext.current.applicationContext
    val connection = (context as HarwApplication).connection
    val latest by rememberUpdatedState(props)
    val jobs = rememberCoroutineScope()
    val changes by offlineCopyChanges.collectAsState()
    // Null until the saved choice is known.
    var enabled by remember(props.access) { mutableStateOf<Boolean?>(null) }
    var saving by remember(props.access) { mutableStateOf(false) }
    var failed by remember(props.access) { mutableStateOf(false) }
    LaunchedEffect(props.access, changes) {
        val instance = props.access.conversationOwner() ?: return@LaunchedEffect
        enabled = PersonalUiaOfflineCopies.of(context, connection.state.value)?.enabled(instance)
    }

    fun change(next: Boolean) {
        val shown = latest
        if (saving || !shown.current()) return
        val instance = shown.access.conversationOwner() ?: return
        val copies = PersonalUiaOfflineCopies.of(context, connection.state.value) ?: return
        shown.onProtect()
        saving = true
        failed = false
        jobs.launch {
            try {
                val saved = if (next) copies.enable(instance, shown.name) else copies.disable(instance)
                if (saved) enabled = next else failed = true
            } finally {
                saving = false
            }
        }
    }

    val on = enabled
    val canChange = on != null && !saving
    Row(
        Modifier.fillMaxWidth().toggleable(
            on == true, enabled = canChange, role = Role.Switch, onValueChange = ::change,
        ),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.uia_transcript_title))
            Text(stringResource(R.string.uia_transcript_explain), style = MaterialTheme.typography.bodySmall)
        }
        Switch(checked = on == true, onCheckedChange = null, enabled = canChange)
    }
    if (failed) OfflineCopyFailure()
}

@Composable
private fun OfflineCopyFailure() {
    Text(
        stringResource(R.string.uia_transcript_failed),
        Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        color = MaterialTheme.colorScheme.error,
    )
}

/** One opened copy with the time before its check. */
private class OpenedOfflineCopy(
    val instance: String, val content: MobilePersonalUiaTranscript, private val started: Long,
) {
    /** Until the first conversation expires. */
    fun remaining(now: Long): Long =
        content.conversations.minOfOrNull { remainingPersonalUiaGrant(started, it.validForMillis, now) } ?: 0L
}

private suspend fun openOfflineCopies(
    connection: HarwConnection, scope: PersonalUiaReceiptScope, copies: PersonalUiaOfflineCopies,
): List<OpenedOfflineCopy> {
    val opened = mutableListOf<OpenedOfflineCopy>()
    for (row in copies.list()) {
        val started = SystemClock.elapsedRealtime()
        val ticket = PersonalUiaOfflineCopies.ticket()
        val saved = copies.read(row.instanceId) ?: continue
        val content = try {
            connection.openPersonalUiaTranscript(scope, row.instanceId, saved)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // Without the native check nothing is known about the copy.
            continue
        } finally {
            saved.fill(0)
        }
        if (content == null) {
            copies.erase(row.instanceId)
            continue
        }
        content.trimmed?.let { replaceOfflineCopy(copies, row.instanceId, it, ticket) }
        opened += OpenedOfflineCopy(row.instanceId, content, started)
    }
    return opened
}

/**
 * The saved copies while there is no connection to the assistant. This opens no visit and cannot
 * send, mark or change anything there. The caller shows it only without a source.
 */
@Composable
internal fun PersonalUiaOfflineCopyPanel(connection: HarwConnection, unlocked: () -> Boolean, onProtect: () -> Unit) {
    val context = LocalContext.current.applicationContext
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val state by connection.state.collectAsState()
    val scope = state.personalUiaReceiptScope() ?: return
    val changes by offlineCopyChanges.collectAsState()
    val mayShow = unlocked()
    val stillUnlocked by rememberUpdatedState(unlocked)
    val protect by rememberUpdatedState(onProtect)
    val jobs = rememberCoroutineScope()
    var opened by remember(scope, changes) { mutableStateOf(emptyList<OpenedOfflineCopy>()) }
    var instance by remember(scope) { mutableStateOf<String?>(null) }
    var thread by remember(scope, instance) { mutableStateOf<String?>(null) }
    var deleting by remember(scope) { mutableStateOf(false) }
    var failed by remember(scope) { mutableStateOf(false) }
    LaunchedEffect(lifecycle, connection, scope, changes, mayShow) {
        if (!mayShow) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            try {
                while (true) {
                    val copies = PersonalUiaOfflineCopies.of(context, connection.state.value) ?: break
                    val found = openOfflineCopies(connection, scope, copies)
                    if (found.isEmpty() || !stillUnlocked()) break
                    protect()
                    opened = found
                    val now = SystemClock.elapsedRealtime()
                    delay(found.minOf { it.remaining(now) }.coerceAtLeast(1_000L))
                }
            } finally {
                opened = emptyList()
            }
        }
    }
    if (!mayShow) return
    if (failed) OfflineCopyFailure()
    val copy = opened.firstOrNull { it.instance == instance } ?: opened.firstOrNull() ?: return
    val content = copy.content
    val conversation = content.conversations.firstOrNull { it.thread == thread }
        ?: content.conversations.firstOrNull() ?: return
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        if (opened.size > 1) {
            opened.forEach { row ->
                TextButton(enabled = row !== copy, onClick = { instance = row.instance }) {
                    Text(row.content.displayName)
                }
            }
        }
        if (content.conversations.size > 1) {
            content.conversations.forEach { row ->
                TextButton(enabled = row !== conversation, onClick = { thread = row.thread }) { Text(row.title()) }
            }
        }
        OfflineCopyMessages(content.displayName, conversation)
        // Works without a connection, so the owner can always withdraw the consent.
        OutlinedButton(enabled = !deleting, onClick = {
            val copies = PersonalUiaOfflineCopies.of(context, connection.state.value)
            if (!deleting && copies != null) {
                deleting = true
                failed = false
                jobs.launch {
                    try {
                        failed = !copies.disable(copy.instance)
                    } finally {
                        deleting = false
                    }
                }
            }
        }) { Text(stringResource(R.string.uia_transcript_delete)) }
    }
}

@Composable
private fun MobilePersonalUiaTranscriptConversation.title(): String =
    if (thread == null) stringResource(R.string.uia_threads_main)
    else name ?: stringResource(R.string.uia_threads_unnamed)

@Composable
private fun OfflineCopyMessages(name: String, conversation: MobilePersonalUiaTranscriptConversation) {
    Text(
        stringResource(R.string.uia_transcript_stale),
        style = MaterialTheme.typography.titleMedium,
        color = MaterialTheme.colorScheme.error,
    )
    Text(stringResource(R.string.uia_transcript_confirmed, personalUiaTimestamp(conversation.confirmedAt)))
    Text(stringResource(R.string.uia_transcript_note), style = MaterialTheme.typography.bodySmall)
    Text(
        stringResource(R.string.uia_threads_header, name, conversation.title()),
        style = MaterialTheme.typography.titleSmall,
    )
    conversation.messages.forEach { OfflineCopyMessage(name, it) }
}

@Composable
private fun OfflineCopyMessage(name: String, message: MobilePersonalUiaTranscriptMessage) {
    Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, tonalElevation = 1.dp) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            val label = when (message.role) {
                MobilePersonalUiaMessageRole.USER -> stringResource(R.string.personal_uia_history_you)
                MobilePersonalUiaMessageRole.ASSISTANT -> name
            }
            Text(label, style = MaterialTheme.typography.labelLarge)
            message.recordedAt?.let {
                Text(personalUiaTimestamp(it), style = MaterialTheme.typography.labelSmall)
            }
            if (message.assistantInitiated) {
                Text(stringResource(R.string.personal_uia_history_outreach), style = MaterialTheme.typography.labelSmall)
            }
            PersonalUiaMessageText(message.role, message.text)
            if (message.truncated) {
                Text(stringResource(R.string.personal_uia_history_excerpt), style = MaterialTheme.typography.labelSmall)
            }
        }
    }
}
