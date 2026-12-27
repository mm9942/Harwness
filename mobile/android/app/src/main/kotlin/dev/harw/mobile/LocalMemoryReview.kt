package dev.harw.mobile

import android.content.Context
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import uniffi.harw_mobile_ffi.MobileLocalMemoryPage
import uniffi.harw_mobile_ffi.MobileLocalReviewSource
import uniffi.harw_mobile_ffi.MobileTemporaryChatDestination
import uniffi.harw_mobile_ffi.TemporaryChat
import uniffi.harw_mobile_ffi.TemporaryChatInterface
import uniffi.harw_mobile_ffi.TemporaryChatObserver
import uniffi.harw_mobile_ffi.broadMemoryPageEnds
import uniffi.harw_mobile_ffi.localBroadMemorySuggestions
import uniffi.harw_mobile_ffi.localMemorySuggestions
import uniffi.harw_mobile_ffi.memoryReviewPrompt
import uniffi.harw_mobile_ffi.memoryReviewSelection

private const val MaxExcerpts = 24
private const val MaxReviewPages = 4
private val separators = Regex("[^\\p{L}\\p{N}\\u0300-\\u036f]+")

internal fun memoryKey(text: String): String = text.lowercase().replace(separators, " ").trim()

/** No chat or memory text in toString, logs or saved state. */
internal class LocalMemoryBatch(
    val excerpts: List<String>,
    val scanned: Long,
    val skipped: Long,
    val existing: Int,
    val limited: Boolean,
    val revision: String? = null,
    val sources: List<MobileLocalReviewSource> = emptyList(),
    val broader: Boolean = false,
) {
    fun matches(other: LocalMemoryBatch): Boolean = excerpts == other.excerpts &&
        scanned == other.scanned && skipped == other.skipped && existing == other.existing &&
        limited == other.limited && revision == other.revision && sources == other.sources && broader == other.broader
}

/** Traversal continues through every eligible page after the model input fills up. */
internal class LocalMemoryCollector(book: LocalUiaBookResult.Book, private val broader: Boolean = false) {
    private val capacity = if (broader) MaxReviewPages * MaxExcerpts else MaxExcerpts
    val saved = book.entries.filter { it.kind == LocalUiaBookKind.Memory }.map { it.text }
    private val savedKeys = saved.map(::memoryKey).toSet()
    private val existing = mutableSetOf<String>()
    private class Ranked(
        val text: String, val rank: Long, val source: MobileLocalReviewSource?, var support: Int = 1,
    )
    private val excerpts = linkedMapOf<String, Ranked>()
    private val order = compareByDescending<Ranked> { it.support }.thenBy { it.rank }
    private var previousPartSize = 0L
    private var scanned = 0L
    private var skipped = 0L
    private var limited = false
    private var revision: String? = null

    /** A room includes its sealed earlier parts. An explicit whole-chat
     * exclusion in any part must discard all of them before work chats start. */
    fun excludeRoom() {
        check(scanned <= 1 && revision == null)
        existing.clear()
        excerpts.clear()
        limited = false
        skipped = 1
        scanned = 0
        previousPartSize = 0
    }

    fun add(page: MobileLocalMemoryPage, countChats: Boolean = true) {
        page.revision?.let { now ->
            if (now.isBlank() || revision != null && revision != now) throw ReviewChanged()
            if (page.sources.size != page.suggestions.size) throw ReviewChanged()
            revision = now
        }
        existing.addAll(page.existingKeys)
        if (countChats) scanned += page.scanned.toLong()
        skipped += page.skipped.toLong()
        limited = limited || page.limited
        // Native pages interleave conversations by rank. Earlier segments
        // continue the same private chat instead of gaining an extra vote.
        if (countChats) previousPartSize = 0L
        val width = page.scanned.toLong().coerceAtLeast(1L)
        for ((index, text) in page.suggestions.withIndex()) {
            val key = memoryKey(text)
            val known = excerpts[key]
            when {
                key in savedKeys -> existing.add(key)
                known != null -> known.support++
                else -> {
                    val candidate = Ranked(text, previousPartSize + index / width, page.sources.getOrNull(index))
                    if (excerpts.size == capacity) {
                        limited = true
                        val last = excerpts.entries.reduce { a, b -> if (order.compare(a.value, b.value) > 0) a else b }
                        if (order.compare(candidate, last.value) >= 0) continue
                        excerpts.remove(last.key)
                    }
                    excerpts[key] = candidate
                }
            }
        }
        previousPartSize += page.suggestions.size
    }

    fun finish(fits: (List<String>) -> Boolean): LocalMemoryBatch {
        val ranked = excerpts.values.sortedWith(order)
        val batch = ranked.mapTo(mutableListOf()) { it.text }
        while (batch.isNotEmpty() && !fits(batch)) {
            check(batch.size > 1)
            batch.removeAt(batch.lastIndex)
            limited = true
        }
        val sources = ranked.take(batch.size).mapNotNull { it.source }.distinct()
        return LocalMemoryBatch(batch, scanned, skipped, existing.size, limited, revision, sources, broader)
    }
}

internal class LocalMemorySource(
    private val room: UiaRoomChatConnection,
    private val snapshot: UiaRoomSnapshot,
    private val connection: HarwConnection,
    private val generation: Long,
    private val uiaId: String,
    val current: () -> Boolean,
) {
    suspend fun collect(book: LocalUiaBookResult.Book, broader: Boolean = false): LocalMemoryBatch {
        val collector = LocalMemoryCollector(book, broader)
        val target = connection.localAssistantSearchTarget(generation, current) ?: throw ReviewChanged()
        try {
            // The open room is one conversation, including all its sealed earlier parts.
            for (part in snapshot.segment downTo 0) {
                currentCoroutineContext().ensureActive()
                if (!current()) throw ReviewChanged()
                val pairs = if (part == snapshot.segment) snapshot.pairs
                else room.earlierPart(snapshot.lease, part) ?: throw ReviewChanged()
                val page = withContext(Dispatchers.Default) {
                    val messages = pairs.asReversed().map { it.user }
                    if (broader) localBroadMemorySuggestions(messages, collector.saved)
                    else localMemorySuggestions(messages, collector.saved)
                }
                if (page.suppressed) {
                    collector.excludeRoom()
                    break
                }
                collector.add(page, countChats = part == snapshot.segment)
            }
            var cursor: String? = null
            val visited = mutableSetOf<String>()
            do {
                currentCoroutineContext().ensureActive()
                val page = connection.localMemoryPage(target, cursor, uiaId, collector.saved, current, broader)
                if (page.revision == null || page.suppressed) throw ReviewChanged()
                collector.add(page)
                cursor = page.nextCursor
                if (cursor != null && !visited.add(cursor)) throw ReviewChanged()
            } while (cursor != null)
            if (!connection.localAssistantSearchTargetCurrent(target, current)) throw ReviewChanged()
            return withContext(Dispatchers.Default) {
                collector.finish { if (broader) broadMemoryPageEnds(it) != null else memoryReviewPrompt(it) != null }
            }
        } finally {
            target.access.close()
        }
    }
}

internal class ReviewChanged : Exception()
internal class ReviewModelMissing : Exception()
internal class ReviewInvalidAnswer : Exception()

/** UIA approval and temporary-chat binding are two distinct destination checks. */
internal class LocalReviewModel(val selection: String, val onDevice: Boolean, private val approval: String) {
    fun sameAs(other: LocalReviewModel): Boolean =
        selection == other.selection && onDevice == other.onDevice && approval == other.approval

    fun accepts(place: MobileTemporaryChatDestination): Boolean =
        place.selection == selection && place.onDevice == onDevice && place.binding.isNotBlank() &&
            place.model.isNotBlank() && place.persona == null &&
            (onDevice || place.provider.isNotBlank() && place.origin.isNotBlank() && approval.isNotBlank())
}

internal fun LocalUiaModelState.reviewModel(): LocalReviewModel? = when (this) {
    is LocalUiaModelState.Chosen -> choice.takeIf {
        it.approved && it.selection.isNotBlank() && (it.onDevice || it.destination.isNotBlank())
    }?.let { LocalReviewModel(it.selection, it.onDevice, it.destination) }
    is LocalUiaModelState.ActiveLocal -> model.takeIf { it.isNotBlank() }?.let {
        LocalReviewModel("local-gguf/$it", true, "")
    }
    else -> null
}

internal class LocalMemoryPreview(
    val model: LocalReviewModel,
    val destination: MobileTemporaryChatDestination,
    val batch: LocalMemoryBatch,
    private val pageEnds: List<Int> = if (batch.excerpts.isEmpty()) emptyList() else listOf(batch.excerpts.size),
) {
    init {
        var start = 0
        val maxPages = if (batch.broader) MaxReviewPages else 1
        if (pageEnds.size > maxPages) throw ReviewChanged()
        for (end in pageEnds) {
            if (end <= start || end > batch.excerpts.size || end - start > MaxExcerpts) throw ReviewChanged()
            start = end
        }
        if (start != batch.excerpts.size) throw ReviewChanged()
    }

    fun initialSelection(): Set<Int> =
        if (batch.broader && !destination.onDevice) emptySet() else batch.excerpts.indices.toSet()

    /** A deselection can only shrink a displayed page. Never mix in text from another page. */
    fun pages(permitted: Set<Int>): List<List<String>> {
        var start = 0
        return pageEnds.mapNotNull { end ->
            val page = (start until end).filter { it in permitted }.map { batch.excerpts[it] }
            start = end
            page.takeIf { it.isNotEmpty() }
        }
    }
}

/** One visit, one book, one authenticated room. Only confirm() may invoke a model. */
internal class LocalMemoryReview(
    private val current: () -> Boolean,
    private val readModel: suspend () -> LocalReviewModel,
    private val collect: suspend () -> LocalMemoryBatch,
    private val open: (String, LocalMemoryBatch) -> TemporaryChatInterface,
    private val promptFor: (List<String>) -> String? = ::memoryReviewPrompt,
    private val selectedIndexes: (List<String>, String) -> List<UInt>? = ::memoryReviewSelection,
    private val pageEnds: (List<String>) -> List<UInt>? = ::broadMemoryPageEnds,
) {
    constructor(
        context: Context, uia: LocalPersonalUiaChoice, source: LocalMemorySource,
        book: LocalUiaBookResult.Book, broader: Boolean = false, currentBook: () -> Boolean,
    ) : this(
        current = { currentBook() && source.current() },
        readModel = {
            val setup = readLocalUiaRoomSetup(context, uia)
            if (setup.missing || setup.persona == null) throw ReviewChanged()
            setup.model.reviewModel() ?: throw ReviewModelMissing()
        },
        collect = { source.collect(book, broader) },
        open = { selection, batch ->
            if (batch.broader != broader) throw ReviewChanged()
            val revision = batch.revision ?: throw ReviewChanged()
            val key = AndroidPlatformKeystore(context)
            if (broader) {
                TemporaryChat.openBroadMemoryReview(context.filesDir.path, key, selection, uia.id, revision, batch.sources)
            } else {
                TemporaryChat.openMemoryReview(context.filesDir.path, key, selection, uia.id, revision, batch.sources)
            }
        },
    )

    private var pending: LocalMemoryPreview? = null

    fun sourceAvailable(): Boolean = current()

    private suspend fun guard() {
        currentCoroutineContext().ensureActive()
        if (!current()) throw ReviewChanged()
    }

    private suspend fun selected(): LocalReviewModel {
        guard()
        val model = readModel()
        guard()
        return model
    }

    private suspend fun <T> withDestination(
        model: LocalReviewModel,
        batch: LocalMemoryBatch,
        action: suspend (TemporaryChatInterface, MobileTemporaryChatDestination) -> T,
    ): T {
        var opened: TemporaryChatInterface? = null
        try {
            val chat = withContext(Dispatchers.IO) {
                open(model.selection, batch).also { opened = it }
            }
            val place = chat.destination()
            if (!model.accepts(place) || !selected().sameAs(model)) throw ReviewChanged()
            return action(chat, place)
        } finally {
            opened?.let { chat -> try { chat.end() } finally { (chat as? AutoCloseable)?.close() } }
        }
    }

    suspend fun preview(): LocalMemoryPreview {
        pending = null
        val model = selected()
        val batch = collect()
        guard()
        return withDestination(model, batch) { _, place ->
            val preview = if (batch.broader) {
                val ends = pageEnds(batch.excerpts)?.map { it.toInt() } ?: throw ReviewChanged()
                LocalMemoryPreview(model, place, batch, ends)
            } else LocalMemoryPreview(model, place, batch)
            preview.also { pending = it }
        }
    }

    suspend fun confirm(
        preview: LocalMemoryPreview,
        permitted: Set<Int> = preview.initialSelection(),
        progress: (Int, Int) -> Unit = { _, _ -> },
        onLimited: () -> Unit = {},
    ): List<String> {
        if (pending !== preview || permitted.isEmpty() || permitted.any { it !in preview.batch.excerpts.indices }) {
            throw ReviewChanged()
        }
        pending = null
        val pages = preview.pages(permitted)
        val chosen = mutableListOf<String>()
        for ((index, texts) in pages.withIndex()) {
            progress(index + 1, pages.size)
            chosen += selectPage(preview, texts)
            guard()
        }
        if (preview.batch.broader) recheck(preview)
        if (chosen.size > MaxExcerpts) onLimited()
        return chosen.take(MaxExcerpts)
    }

    private suspend fun selectPage(preview: LocalMemoryPreview, texts: List<String>): List<String> {
        recheck(preview)
        val prompt = promptFor(texts) ?: throw ReviewChanged()
        if (prompt.encodeToByteArray().size > 8192) throw ReviewChanged()
        return withDestination(preview.model, preview.batch) { chat, place ->
            if (place != preview.destination) throw ReviewChanged()
            guard()
            val answer = try {
                withTimeout(120_000L) {
                    chat.send(prompt, emptyList(), place.binding, object : TemporaryChatObserver {
                        override fun onText(delta: String) = Unit
                    })
                }
            } catch (cancelled: CancellationException) {
                chat.stop()
                throw cancelled
            }
            if (!selected().sameAs(preview.model)) throw ReviewChanged()
            if (answer.cut) throw ReviewInvalidAnswer()
            val indexes = selectedIndexes(texts, answer.text) ?: throw ReviewInvalidAnswer()
            if (indexes.distinct().size != indexes.size || indexes.any { it >= texts.size.toUInt() }) {
                throw ReviewInvalidAnswer()
            }
            indexes.map { texts[it.toInt()] }
        }
    }

    /** Re-read opt-outs, ownership and the exact snippets before release or saving. */
    suspend fun recheck(preview: LocalMemoryPreview) {
        if (!selected().sameAs(preview.model)) throw ReviewChanged()
        if (!collect().matches(preview.batch) || !selected().sameAs(preview.model)) throw ReviewChanged()
    }
}
