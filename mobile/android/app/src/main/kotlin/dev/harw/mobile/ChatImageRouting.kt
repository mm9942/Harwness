package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.MobileImageInput
import uniffi.harw_mobile_ffi.PromptImageProgress
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

/** Exact transcript text of harw-core (`REJECTED_IMAGES_NOTICE`). Compare whole texts only. */
internal const val RejectedImagesNotice =
    "The provider rejected this message with its images. These images are not sent again with later messages."

/** Exact transcript text of harw-core (`REJECTED_TOOL_IMAGES_NOTICE`). It says nothing about the images of the prompt. */
internal const val RejectedToolImagesNotice =
    "The provider rejected the request with the images opened by tools. These images are not sent again with later messages."

/** harw-core ANSWERED_IMAGES_NOTICE applies to older images only. Keep the current prompt pending. */
internal const val AnsweredImagesNotice =
    "The provider refused the number or size of the images in this conversation. Older images that were already answered are not sent again with later messages."

/** Both local and server chats persist the same fixed notices. A provider detail alone
 * cannot tell the owner which images will be included in the next request. */
internal fun imageFailureLabel(notice: String?, liveDiagnostic: String?): Int? = when (notice) {
    AnsweredImagesNotice -> R.string.chat_answered_images_withheld
    RejectedImagesNotice -> if (liveDiagnostic.isNullOrBlank()) R.string.chat_image_send_rejected else null
    RejectedToolImagesNotice -> if (liveDiagnostic.isNullOrBlank()) R.string.chat_tool_images_rejected else null
    else -> null
}

/** The model the images of the next message go to; [label] is `null` while it is unknown. */
internal data class ChatImageTarget(
    val label: String?,
    val input: MobileImageInput,
    val describedLocally: Boolean = false,
    val onDevice: Boolean = false,
) {
    val refusesImages get() = input == MobileImageInput.UNSUPPORTED

    /** A GGUF model without projector would silently ignore the images. */
    val canSendAnyway get() = !(onDevice && refusesImages)
}

/** An empty `inputTypes` says nothing about a model; only a list without "image" rules images out. */
internal fun catalogImageInput(catalog: CloudCatalog, provider: String, model: String): MobileImageInput {
    val offered = catalog.models.filter { it.provider == provider }
    val candidates = offered.filter { it.id == model }.ifEmpty { offered.filter { model in it.aliases } }
    return when {
        candidates.isEmpty() -> MobileImageInput.UNKNOWN
        candidates.any { "image" in it.inputTypes } -> MobileImageInput.SUPPORTED
        candidates.all { it.inputTypes.isNotEmpty() } -> MobileImageInput.UNSUPPORTED
        else -> MobileImageInput.UNKNOWN
    }
}

internal fun serverChatImageTarget(manage: ManageState, sessionId: String, sessionModel: String?): ChatImageTarget {
    val catalog = manage.modelCatalogFor(sessionId)
    val provider = catalog?.liveProvider
    val model = catalog?.liveModel
    return ChatImageTarget(
        modelChipLabel(sessionModel, model, provider),
        if (catalog == null || provider == null || model == null) MobileImageInput.UNKNOWN
        else catalogImageInput(catalog, provider, model),
    )
}

internal fun newServerChatImageTarget(manage: ManageState, picked: String?): ChatImageTarget {
    val catalog = manage.modelCatalogFor(null)
    if (picked == null) {
        return ChatImageTarget(modelChipLabel(null, catalog?.liveModel, catalog?.liveProvider), MobileImageInput.UNKNOWN)
    }
    // Split only once because provider model names can contain slashes.
    val slash = picked.indexOf('/')
    return ChatImageTarget(
        picked,
        if (catalog == null || slash <= 0 || slash == picked.lastIndex) MobileImageInput.UNKNOWN
        else catalogImageInput(catalog, picked.substring(0, slash), picked.substring(slash + 1)),
    )
}

internal fun ggufImageTarget(label: String?, seesImages: Boolean, direct: Boolean): ChatImageTarget =
    if (seesImages) ChatImageTarget(label, MobileImageInput.SUPPORTED, describedLocally = !direct, onDevice = true)
    else ChatImageTarget(label, MobileImageInput.UNSUPPORTED, onDevice = true)

/** A lookup must still belong to the same model revision and chat before it can affect the UI or send. */
internal suspend fun <T, R> withCurrentChatModelLookup(
    revision: Long,
    currentRevision: () -> Long,
    current: () -> Boolean,
    lookup: suspend () -> T,
    accept: (T) -> R,
): R? {
    currentCoroutineContext().ensureActive()
    if (revision != currentRevision() || !current()) return null
    val target = lookup()
    currentCoroutineContext().ensureActive()
    if (revision != currentRevision() || !current()) return null
    return accept(target)
}

/** Reads the saved model choice of a phone chat. Without [sessionId] it describes a new chat. */
internal suspend fun readPhoneImageTarget(
    context: Context,
    sessionId: String? = null,
    pending: String? = null,
    uiaId: String? = null,
): ChatImageTarget = withContext(Dispatchers.IO) {
    try {
        ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use { store ->
            val (provider, model) = effectiveLocalModel(store, sessionId, pending, newChat = sessionId == null, uiaId = uiaId)
            if (provider.isNullOrBlank() || model.isNullOrBlank()) {
                return@use ChatImageTarget(null, MobileImageInput.UNKNOWN)
            }
            val label = localModelLabel(context, provider, model)
            if (provider == "local-gguf") {
                val sees = localModelSeesImages(context, model)
                ggufImageTarget(label, sees, direct = !sees || sessionId == null || store.chatDirectVision(sessionId))
            } else {
                val input = try {
                    if (sessionId != null) store.chatImageInput(sessionId, null)
                    else store.chatImageInput(null, "$provider/$model")
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // Direct account routes can be unknown to this lookup.
                    MobileImageInput.UNKNOWN
                }
                ChatImageTarget(label, input)
            }
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        ChatImageTarget(null, MobileImageInput.UNKNOWN)
    }
}

/** `null` means that only the bare model name is known. */
internal fun chatImageLine(target: ChatImageTarget): Int? = when {
    target.refusesImages -> R.string.chat_image_send_unsupported
    target.describedLocally -> R.string.chat_image_send_described
    target.label == null -> R.string.chat_image_send_to_chat_model
    target.input == MobileImageInput.SUPPORTED -> R.string.chat_image_send_to
    else -> null
}

@Composable
internal fun ChatImageTargetLine(target: ChatImageTarget) {
    val label = target.label ?: stringResource(R.string.live_chat_model)
    Text(
        chatImageLine(target)?.let { stringResource(it, label) } ?: label,
        style = MaterialTheme.typography.labelSmall,
        color = if (target.refusesImages) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

/** Asks about twice a second while [requestId] is being sent; `null` stops asking. */
@Composable
internal fun ChatImageUploadProgress(requestId: String?, read: suspend (String) -> PromptImageProgress?) {
    val progress by produceState<PromptImageProgress?>(null, requestId) {
        value = null
        val id = requestId ?: return@produceState
        while (true) {
            value = try {
                read(id)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                null
            }
            delay(500)
        }
    }
    val current = progress ?: return
    val total = current.total.toInt()
    if (total <= 0) return
    // %d needs an Int; an unsigned value would throw.
    Text(
        stringResource(R.string.chat_image_send_progress, minOf(current.done.toInt() + 1, total), total),
        style = MaterialTheme.typography.labelSmall,
    )
}

/** Shown before anything is sent. It changes neither the draft nor the model; a missing callback hides its button. */
@Composable
internal fun ChatImageWarningDialog(
    target: ChatImageTarget,
    onChooseModel: (() -> Unit)?,
    onOpenSettings: (() -> Unit)?,
    onSendAnyway: (() -> Unit)?,
    onCancel: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onCancel,
        title = { Text(stringResource(R.string.chat_image_send_warning_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(stringResource(
                    R.string.chat_image_send_unsupported, target.label ?: stringResource(R.string.live_chat_model),
                ))
                Text(stringResource(R.string.chat_image_send_warning_body))
            }
        },
        confirmButton = {
            Column(horizontalAlignment = Alignment.End) {
                if (onChooseModel != null) {
                    TextButton(onClick = onChooseModel) { Text(stringResource(R.string.chat_image_send_choose_model)) }
                }
                if (onOpenSettings != null) {
                    TextButton(onClick = onOpenSettings) { Text(stringResource(R.string.chat_image_send_open_settings)) }
                }
                if (onSendAnyway != null) {
                    TextButton(onClick = onSendAnyway) { Text(stringResource(R.string.chat_image_send_anyway)) }
                }
                TextButton(onClick = onCancel) { Text(stringResource(android.R.string.cancel)) }
            }
        },
    )
}

/** An accepted message with images, kept until its answer or refusal shows up. */
internal class SentImageMessage(
    /** Exactly what was sent; "(Bild)" for an image-only message. */
    val text: String,
    /** What the user typed. */
    val draftText: String,
    /** Never the transient Cloud Library image. */
    val images: List<DraftImage>,
    /** All images sent, including the Cloud Library image. */
    val imageCount: Int,
    val requestId: String,
    val head: SessionCursor,
    /** The newest user row before sending. */
    val previousUserItem: String?,
)

internal enum class SentImageOutcome { Waiting, Answered, Rejected }

/**
 * Only the exact notice behind the one matching new prompt proves a refusal. Timeouts, limits, login
 * errors and older hosts stay [SentImageOutcome.Waiting]: there the images are still in the chat.
 */
internal fun sentImageOutcome(
    sent: SentImageMessage, transcript: List<TranscriptEntry>, head: SessionCursor?,
): SentImageOutcome {
    if (head == null || !head.isAfterRewriteBoundary(sent.head)) return SentImageOutcome.Waiting
    val previous = sent.previousUserItem?.let { id -> transcript.indexOfLast { it.id == id } }
    if (previous != null && previous < 0) return SentImageOutcome.Waiting
    val rows = transcript.drop((previous ?: -1) + 1)
    val wanted = sent.text to sent.imageCount
    val at = rows.indices.filter { index ->
        val row = rows[index]
        row.kind == TranscriptKind.USER && isDurableRewriteItemId(row.id) && row.userTextAndImageCount() == wanted
    }.singleOrNull() ?: return SentImageOutcome.Waiting
    val following = rows.drop(at + 1)
    if (following.any { it.kind == TranscriptKind.ASSISTANT }) return SentImageOutcome.Answered
    val refused = following.takeWhile { it.kind != TranscriptKind.USER }
        .any { it.kind == TranscriptKind.ERROR && it.text == RejectedImagesNotice }
    return if (refused) SentImageOutcome.Rejected else SentImageOutcome.Waiting
}

/**
 * The refused message as an unsent draft without an attempt, so the next send gets a new request ID.
 * `null` leaves the present draft alone. A draft in use is only merged when the user [asked] for it.
 */
internal fun returnSentMessage(
    draft: SessionDraft, hasFiles: Boolean, sent: SentImageMessage, error: String?, asked: Boolean,
): SessionDraft? {
    if (draft.sending || draft.uncertain || draft.attempt != null) return null
    val empty = draft.text.isEmpty() && draft.images.isEmpty() && !hasFiles
    if (empty) return SessionDraft(sent.draftText, images = sent.images, error = error)
    if (!asked) return null
    return SessionDraft(
        listOf(sent.draftText, draft.text).filter { it.isNotEmpty() }.joinToString("\n\n"),
        images = sent.images + draft.images,
        error = error,
    )
}

/** In memory only. Several unanswered chats must not fill the heap, so the oldest entries give way. */
internal class SentImageMessages(private val budget: Long = promptImageBudget()) {
    private var entries by mutableStateOf<Map<ChatFileSlot, SentImageMessage>>(emptyMap())

    operator fun get(slot: ChatFileSlot): SentImageMessage? = entries[slot]

    fun remember(slot: ChatFileSlot, sent: SentImageMessage) {
        var kept = entries - slot + (slot to sent)
        while (kept.size > 1 && kept.values.sumOf { encodedLength(it) } > budget) kept = kept - kept.keys.first()
        entries = kept
    }

    fun forget(slot: ChatFileSlot) {
        entries = entries - slot
    }

    fun clearCloud() {
        entries = entries.filterKeys { it.owner.local }
    }

    private fun encodedLength(sent: SentImageMessage): Long = sent.images.sumOf { it.image.dataB64.length.toLong() }
}
