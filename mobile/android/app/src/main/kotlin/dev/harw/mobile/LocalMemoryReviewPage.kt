package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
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
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileTemporaryChatException

/** Held in the secure book dialog, never in the saved state registry. */
@Composable
internal fun LocalMemoryReviewPage(
    extras: LocalUiaRoomExtras, book: LocalUiaBookResult.Book, editor: LocalUiaBookEditor, onClose: () -> Unit,
) {
    val context = LocalContext.current.applicationContext
    val scope = rememberCoroutineScope()
    val review = remember(extras.review, book) {
        extras.review?.let { source ->
            LocalMemoryReview(context, extras.uia, source, book) {
                val now = editor.view.value
                now.book === book && now.writable && now.draft == null
            }
        }
    }
    var preview by remember(review) { mutableStateOf<LocalMemoryPreview?>(null) }
    var result by remember(review) { mutableStateOf<List<String>?>(null) }
    var busy by remember(review) { mutableStateOf<Int?>(R.string.local_review_scanning) }
    var issue by remember(review) { mutableStateOf<Int?>(null) }

    suspend fun attempt(action: suspend () -> Unit) {
        try {
            action()
        } catch (_: TimeoutCancellationException) {
            issue = R.string.local_review_failed
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: LinkageError) {
            issue = R.string.local_review_failed
        } catch (failure: Exception) {
            issue = when (failure) {
                is ReviewModelMissing, is MobileTemporaryChatException.NoModel -> R.string.local_review_missing
                is ReviewChanged, is MobileTemporaryChatException.DestinationChanged -> R.string.local_review_changed
                is ReviewInvalidAnswer -> R.string.local_review_invalid
                else -> R.string.local_review_failed
            }
        } finally {
            busy = null
        }
    }

    LaunchedEffect(review) {
        attempt {
            if (review == null || !review.sourceAvailable()) issue = R.string.local_review_offline
            else preview = review.preview()
        }
    }
    val shown = preview
    LocalMemoryReviewContent(
        name = extras.uia.name, book = book, preview = shown, result = result, busy = busy, issue = issue,
        onConfirm = { permitted ->
            if (review != null && shown != null && busy == null && issue == null && result == null) {
                busy = R.string.local_review_selecting
                scope.launch { attempt { result = review.confirm(shown, permitted) } }
            }
        },
        onSave = { checked ->
            val selected = result?.filterIndexed { index, _ -> index in checked }.orEmpty()
            if (review != null && shown != null && busy == null && issue == null && selected.isNotEmpty()) {
                busy = R.string.local_uia_book_saving
                scope.launch {
                    attempt {
                        review.recheck(shown)
                        if (editor.addReviewed(book, extras.book, selected)) {
                            onClose()
                        } else {
                            issue = R.string.local_review_save_unconfirmed
                        }
                    }
                }
            }
        },
        onClose = onClose,
    )
}

@Composable
internal fun LocalMemoryReviewContent(
    name: String, book: LocalUiaBookResult.Book, preview: LocalMemoryPreview?, result: List<String>?,
    @StringRes busy: Int?, @StringRes issue: Int?,
    onConfirm: (Set<Int>) -> Unit, onSave: (Set<Int>) -> Unit, onClose: () -> Unit,
) {
    var checked by remember(result) { mutableStateOf(emptySet<Int>()) }
    val batch = preview?.batch
    var expanded by remember(preview) { mutableStateOf(preview?.destination?.onDevice == false) }
    var permitted by remember(preview) { mutableStateOf(batch?.excerpts?.indices?.toSet().orEmpty()) }
    val saving = busy == R.string.local_uia_book_saving
    LazyColumn(
        Modifier.fillMaxSize(), contentPadding = pageListPadding(top = 16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            Text(
                stringResource(R.string.local_review_room, name),
                style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.primary,
            )
        }
        if (issue != null) item {
            Text(
                stringResource(issue), color = MaterialTheme.colorScheme.error,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        when {
            issue != null && issue != R.string.local_review_save_unconfirmed -> Unit
            busy != null -> item {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                    Text(stringResource(busy), Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                }
            }
            preview != null && batch != null -> {
                item {
                    Text(
                        stringResource(R.string.local_review_count, batch.scanned, batch.skipped, batch.existing),
                        style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    if (batch.limited) Text(
                        stringResource(R.string.local_review_limited), style = MaterialTheme.typography.bodyMedium,
                    )
                }
                when {
                    batch.excerpts.isEmpty() || result?.isEmpty() == true -> item {
                        Text(stringResource(R.string.local_review_empty))
                    }
                    result == null -> {
                        val destination = preview.destination
                        item {
                            Surface(
                                shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerHigh,
                            ) {
                                Column(Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                    Text(
                                        if (destination.onDevice) {
                                            stringResource(R.string.temporary_chat_target_phone, destination.model)
                                        } else {
                                            stringResource(
                                                R.string.temporary_chat_target_api, destination.provider,
                                                destination.model, destination.origin,
                                            )
                                        },
                                        style = MaterialTheme.typography.titleMedium,
                                    )
                                    Text(stringResource(R.string.local_review_source))
                                    Text(
                                        stringResource(
                                            if (destination.onDevice) R.string.local_review_phone else R.string.local_review_provider,
                                            permitted.size,
                                        ),
                                    )
                                }
                            }
                        }
                        item {
                            TextButton(onClick = { expanded = !expanded }) {
                                Text(stringResource(if (expanded) R.string.local_review_hide else R.string.local_review_show))
                            }
                        }
                        if (expanded) itemsIndexed(batch.excerpts) { index, text ->
                            ReviewChoice(text, index in permitted) { allow ->
                                permitted = if (allow) permitted + index else permitted - index
                            }
                        }
                        item {
                            Button(
                                onClick = { onConfirm(permitted) }, enabled = permitted.isNotEmpty(),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(
                                    stringResource(
                                        if (destination.onDevice) R.string.local_review_run else R.string.local_review_send,
                                    ),
                                )
                            }
                        }
                    }
                    else -> {
                        item { Text(stringResource(R.string.local_review_choose)) }
                        itemsIndexed(result) { index, text ->
                            ReviewChoice(text, index in checked, enabled = issue == null) { save ->
                                checked = if (save) checked + index else checked - index
                            }
                        }
                        item {
                            val used = localUiaMemoryBytes(book.entries) + checked.sumOf { result[it].encodeToByteArray().size }
                            val fits = used <= MaxLocalUiaMemoryBytes && book.entries.size + checked.size <= MaxBookEntries
                            if (!fits) Text(stringResource(R.string.local_review_full), color = MaterialTheme.colorScheme.error)
                            Button(
                                onClick = { onSave(checked) }, enabled = issue == null && fits && checked.isNotEmpty(),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(stringResource(R.string.local_review_save, checked.size))
                            }
                        }
                    }
                }
            }
        }
        if (!saving) item {
            TextButton(onClick = onClose, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(if (issue != null || result?.isEmpty() == true || batch?.excerpts?.isEmpty() == true) {
                    R.string.common_back
                } else R.string.common_cancel))
            }
        }
    }
}

@Composable
private fun ReviewChoice(text: String, checked: Boolean, enabled: Boolean = true, onChecked: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().toggleable(
            value = checked, enabled = enabled, role = Role.Checkbox, onValueChange = onChecked,
        ).padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = checked, onCheckedChange = null, modifier = Modifier.padding(12.dp))
        Text(text, Modifier.weight(1f))
    }
}
