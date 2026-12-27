package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.NoSuchFileException
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.nio.file.StandardCopyOption.REPLACE_EXISTING
import java.nio.file.attribute.BasicFileAttributes
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import uniffi.harw_mobile_ffi.PromptImage
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.TranscriptKind

/** One saved queue. The visit epoch is left out, because it changes with every process. */
internal data class FollowUpKey(val owner: ChatFileOwner, val sessionId: String) {
    companion object {
        /** `null` while the owner is not completely known. */
        fun of(slot: ChatFileSlot): FollowUpKey? {
            val owner = slot.owner
            if (slot.newChat || owner.device == null ||
                !owner.local && (owner.profile == null || owner.visit == null)
            ) return null
            return FollowUpKey(owner.copy(visit = owner.visit?.copy(epoch = 0L)), slot.id)
        }
    }
}

internal sealed interface FollowUpLoad {
    data class Found(val queue: FollowUpQueue) : FollowUpLoad
    data object Missing : FollowUpLoad
    data object Unreadable : FollowUpLoad
}

/** A replaced file can already contain the item even if syncing its directory failed. */
internal enum class QueueWrite { Saved, Rejected, Unconfirmed }

/**
 * Waiting messages of all chats, one encrypted file per chat below one directory per profile.
 * File names are digests. Each file is bound to its owner, device and session.
 */
internal class FollowUpStore(
    private val root: File,
    private val key: (create: Boolean) -> ByteArray,
    private val syncDirectory: (File) -> Unit,
    private val maxBytes: Long = promptImageBudget(),
) {
    private fun sealedBytes(target: FollowUpKey): ByteArray? {
        val path = file(target).toPath()
        val found = try {
            Files.readAttributes(path, BasicFileAttributes::class.java, NOFOLLOW_LINKS)
        } catch (_: NoSuchFileException) {
            return null
        }
        require(found.isRegularFile && found.size() > HeaderBytes + TagBytes && found.size() <= maxBytes)
        return Files.readAllBytes(path).also { require(it[0] == FormatVersion) }
    }

    /**
     * An independent assistant composer may replace only the exact file it last read or saved.
     * Comparing restored messages would conflate waiting with paused and sending with uncertain.
     * A digest of sealed bytes keeps no extra copy of the message text. Empty means absent.
     */
    inner class QueueWindow(private val target: FollowUpKey) {
        private var expected: String? = null
        private var unconfirmed: String? = null
        private val path by lazy { file(target) }
        private var access: Any? = null

        private fun revision(): String = sealedBytes(target)?.let(::sha256Hex).orEmpty()

        fun load(): FollowUpLoad = synchronized(Lock) {
            expected = null
            unconfirmed = null
            access = AccessRevisions[path]
            readLocked(target) { bytes -> expected = bytes?.let(::sha256Hex).orEmpty() }
        }

        /** Confirmed loss of access invalidates every earlier view of this particular
         * queue, including an empty one. Deletion never needs the decryption key. */
        fun purge(): Boolean = synchronized(Lock) {
            expected = null
            unconfirmed = null
            access = Any().also { AccessRevisions[path] = it }
            try {
                deleteLocked(target, confirmAbsence = true) {}
                expected = ""
                true
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                false
            }
        }

        fun save(queue: FollowUpQueue, undoUnconfirmed: Boolean = false): QueueWrite = synchronized(Lock) {
            var replaced = false
            try {
                // A failed handoff to the composer may undo only its own replacement.
                // Restored plaintext would hide a change from paused to waiting.
                val before = if (undoUnconfirmed) unconfirmed else expected
                unconfirmed = null
                if (before == null || access !== AccessRevisions[path] || before != revision()) return@synchronized QueueWrite.Rejected
                saveLocked(target, queue) { replaced = true }
                expected = revision()
                QueueWrite.Saved
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (!replaced) return@synchronized QueueWrite.Rejected
                // Read back under the same lock. Normal writes, including the start of
                // delivery, still require an explicit reload after an uncertain save.
                expected = null
                unconfirmed = try {
                    revision()
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    null
                }
                QueueWrite.Unconfirmed
            }
        }
    }

    fun load(target: FollowUpKey): FollowUpLoad = synchronized(Lock) {
        readLocked(target) {}
    }

    private fun readLocked(target: FollowUpKey, observed: (ByteArray?) -> Unit): FollowUpLoad {
        return try {
            val bytes = sealedBytes(target) ?: return FollowUpLoad.Missing.also { observed(null) }
            val plain = withKey(create = false) { secret ->
                Cipher.getInstance(Transformation).run {
                    init(Cipher.DECRYPT_MODE, secret, GCMParameterSpec(TagBytes * 8, bytes, 1, IvBytes))
                    updateAAD(binding(target))
                    doFinal(bytes, HeaderBytes, bytes.size - HeaderBytes)
                }
            }
            try {
                FollowUpLoad.Found(decode(plain).restored()).also { observed(bytes) }
            } finally {
                plain.fill(0)
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            FollowUpLoad.Unreadable
        }
    }

    /** Returns only after the queue is durably on the disk. */
    fun save(target: FollowUpKey, queue: FollowUpQueue): Unit = synchronized(Lock) {
        saveLocked(target, queue) {}
    }

    private fun saveLocked(target: FollowUpKey, queue: FollowUpQueue, replaced: () -> Unit) {
        if (queue.items.isEmpty()) return deleteLocked(target, replaced = replaced)
        val file = file(target)
        val directory = requireNotNull(file.parentFile)
        val plain = encode(queue)
        val (iv, encrypted) = try {
            withKey(create = true) { secret ->
                val cipher = Cipher.getInstance(Transformation)
                cipher.init(Cipher.ENCRYPT_MODE, secret)
                check(cipher.iv.size == IvBytes)
                cipher.updateAAD(binding(target))
                cipher.iv to plain.encrypt(cipher)
            }
        } finally {
            plain.wipe()
        }
        require(HeaderBytes.toLong() + encrypted.size <= maxBytes)
        if (!directory.isDirectory) {
            Files.createDirectories(directory.toPath())
            root.parentFile?.let(syncDirectory)
            syncDirectory(root)
        }
        val next = pending(file)
        try {
            FileOutputStream(next).use { output ->
                output.write(byteArrayOf(FormatVersion))
                output.write(iv)
                output.write(encrypted)
                output.fd.sync()
            }
            Files.move(next.toPath(), file.toPath(), ATOMIC_MOVE, REPLACE_EXISTING)
        } catch (error: Exception) {
            discardAfter(error, next)
            throw error
        }
        replaced()
        syncDirectory(directory)
    }

    fun delete(target: FollowUpKey): Unit = synchronized(Lock) {
        deleteLocked(target) {}
    }

    private fun deleteLocked(target: FollowUpKey, confirmAbsence: Boolean = false, replaced: () -> Unit) {
        val file = file(target)
        val removed = Files.deleteIfExists(file.toPath())
        if (removed) replaced()
        val removedPending = Files.deleteIfExists(pending(file).toPath())
        val directory = requireNotNull(file.parentFile)
        // After a sync error the retry can find the file already missing.
        if (removed || removedPending || (confirmAbsence && directory.isDirectory)) syncDirectory(directory)
    }

    /** Works with the saved id alone, also when the profile document cannot be read any more. */
    fun eraseProfile(profileId: String): Unit = synchronized(Lock) { erase(File(root, cloudDirectory(profileId))) }

    fun eraseAll(): Unit = synchronized(Lock) { erase(root) }

    private fun erase(directory: File) {
        if (Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) return
        directory.deleteRecursively()
        check(Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) { "Waiting messages could not be removed." }
        directory.parentFile?.let(syncDirectory)
    }

    private fun <T> withKey(create: Boolean, use: (SecretKeySpec) -> T): T {
        val secret = key(create)
        try {
            check(secret.size == KeyBytes)
            return use(SecretKeySpec(secret, "AES"))
        } finally {
            secret.fill(0)
        }
    }

    private fun file(target: FollowUpKey): File {
        val owner = target.owner
        val directory = if (owner.local) LocalDirectory else cloudDirectory(requireNotNull(owner.visit).id)
        return File(File(root, directory), sha256Hex(binding(target)) + ".aes")
    }

    private fun pending(file: File) = File(file.path + ".new")

    /** Also the associated data of the encryption, so a file read under another name stays closed. */
    private fun binding(target: FollowUpKey): ByteArray {
        val owner = target.owner
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            for (part in listOf(
                "harw/android/follow-ups/v1", owner.local.toString(), owner.visit?.id.orEmpty(),
                owner.profile?.serverNodeId.orEmpty(), owner.profile?.serverPublicKeyHex.orEmpty(),
                requireNotNull(owner.device), target.sessionId,
            )) output.writeBlock(part.encodeToByteArray())
        }
        return bytes.toByteArray()
    }

    /** Plain queue bytes that are encrypted in place and then wiped. */
    private class PlainBytes(capacity: Int) : ByteArrayOutputStream(capacity) {
        fun encrypt(cipher: Cipher): ByteArray = cipher.doFinal(buf, 0, count)
        fun wipe() = buf.fill(0)
    }

    private fun encode(queue: FollowUpQueue): PlainBytes {
        // An upper bound (Base64 is ASCII), so the buffer never grows and leaves no copy behind.
        val capacity = 8L + queue.items.sumOf { item ->
            64L + 3L * (item.id.length.toLong() + item.text.length + (item.error?.length ?: 0)) +
                item.images.sumOf {
                    16L + 3L * (it.label.length + it.image.mime.length) + it.image.dataB64.length
                }
        }
        val bytes = PlainBytes(Math.toIntExact(capacity))
        DataOutputStream(bytes).use { output ->
            output.writeInt(DocumentVersion)
            output.writeInt(queue.items.size)
            for (item in queue.items) {
                output.writeBlock(item.id.encodeToByteArray())
                output.writeBlock(item.text.encodeToByteArray())
                output.writeInt(item.state.ordinal)
                val head = item.attemptHead
                output.writeBoolean(head != null)
                if (head != null) {
                    output.writeInt(head.generation.toInt())
                    output.writeLong(head.durable.toLong())
                    output.writeInt(head.live.toInt())
                }
                output.writeBoolean(item.error != null)
                item.error?.let { output.writeBlock(it.encodeToByteArray()) }
                output.writeInt(item.images.size)
                for (image in item.images) {
                    output.writeBlock(image.label.encodeToByteArray())
                    output.writeBlock(image.image.mime.encodeToByteArray())
                    output.writeBlock(image.image.dataB64.encodeToByteArray())
                    output.writeInt(image.bytes)
                }
            }
        }
        return bytes
    }

    private fun decode(bytes: ByteArray): FollowUpQueue {
        val input = DataInputStream(ByteArrayInputStream(bytes))
        require(input.readInt() == DocumentVersion)
        val count = input.readInt()
        // One more than can be added: a direct send with an unknown delivery.
        require(count in 0..MaxFollowUps + 1)
        val items = List(count) {
            val id = input.readText()
            val text = input.readText()
            val state = requireNotNull(FollowUpState.entries.getOrNull(input.readInt()))
            val head = if (input.readBoolean()) {
                SessionCursor(input.readInt().toUInt(), input.readLong().toULong(), input.readInt().toUInt())
            } else null
            val error = if (input.readBoolean()) input.readText() else null
            val images = input.readInt()
            require(images in 0..input.available() / 16)
            FollowUp(id, text, List(images) {
                val label = input.readText()
                val image = PromptImage(input.readText(), input.readText())
                DraftImage(label, image, input.readInt())
            }, state, head, error)
        }
        require(input.available() == 0 && items.distinctBy { it.id }.size == items.size)
        return FollowUpQueue(items)
    }

    private fun DataOutputStream.writeBlock(value: ByteArray) {
        writeInt(value.size)
        write(value)
    }

    private fun DataInputStream.readText(): String {
        val size = readInt()
        require(size in 0..available())
        return ByteArray(size).also { readFully(it) }.decodeToString(throwOnInvalidSequence = true)
    }

    private companion object {
        val Lock = Any()
        // Guarded by Lock. Contains only opaque file names and process-local identities.
        val AccessRevisions = mutableMapOf<File, Any>()
        val LocalDirectory = sha256Hex("local".encodeToByteArray())
        fun cloudDirectory(profileId: String) = sha256Hex("cloud\n$profileId".encodeToByteArray())
        const val Transformation = "AES/GCM/NoPadding"
        const val FormatVersion: Byte = 1
        const val DocumentVersion = 1
        const val KeyBytes = 32
        const val IvBytes = 12
        const val TagBytes = 16
        const val HeaderBytes = 1 + IvBytes
    }
}

internal enum class FollowUpNotice { Unreadable, NotSaved, PreviousRejected }

internal data class FollowUpView(
    val queue: FollowUpQueue = FollowUpQueue(),
    val loaded: Boolean = false,
    val awaiting: AwaitedTurn? = null,
    val notice: FollowUpNotice? = null,
    /** The uncertain message the server is being asked about. */
    val checking: String? = null,
)

/** What the queue needs from its connection. Everything runs on the main thread except the storage. */
internal interface FollowUpPort {
    val state: StateFlow<WorkspaceState>
    /** Number of session lists requested so far. */
    val summaryRequests: Long
    fun submit(sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit): Boolean
    fun recheck(sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit): Boolean
    fun retain(sessionId: String, epoch: Long)
    fun release(sessionId: String, epoch: Long)
    fun text(id: Int): String
    suspend fun load(key: FollowUpKey): FollowUpLoad
    suspend fun save(key: FollowUpKey, queue: FollowUpQueue)
    suspend fun delete(key: FollowUpKey)
}

/**
 * The waiting messages of one connection and the only loop that sends them. Several windows can show
 * the same chat, so neither the queue nor its delivery belongs to a window. Main thread only.
 */
internal class FollowUps(
    private val scope: CoroutineScope,
    private val port: FollowUpPort,
    private val retryDelayMs: Long = 2_000L,
) {
    private val mutableViews = MutableStateFlow<Map<FollowUpKey, FollowUpView>>(emptyMap())
    val views: StateFlow<Map<FollowUpKey, FollowUpView>> = mutableViews.asStateFlow()

    /** Accepted queue messages with images, until their answer or refusal is known. */
    val sentImages = SentImageMessages()

    /** Storage threads compare this to drop a write of an owner that is gone. */
    @Volatile
    var resets = 0L
        private set

    private val saving = Mutex()
    private val loading = mutableMapOf<FollowUpKey, Any>()
    private val retained = mutableMapOf<FollowUpKey, Long>()
    private val retrying = mutableSetOf<FollowUpKey>()
    private var stepping = false
    private var again = false

    init {
        scope.launch { port.state.collect { step() } }
    }

    fun open(slot: ChatFileSlot) {
        val key = FollowUpKey.of(slot) ?: return
        if (views.value[key]?.loaded == true || key in loading) return
        val visit = Any()
        loading[key] = visit
        scope.launch {
            val saved = try {
                port.load(key)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                FollowUpLoad.Unreadable
            }
            // Also covers a reset or a deleted session in between.
            if (loading[key] !== visit) return@launch
            loading.remove(key)
            // A turn that was accepted meanwhile is still awaited.
            val view = views.value[key] ?: FollowUpView()
            mutableViews.value += key to view.copy(
                queue = (saved as? FollowUpLoad.Found)?.queue ?: FollowUpQueue(),
                loaded = true,
                notice = if (saved == FollowUpLoad.Unreadable) FollowUpNotice.Unreadable else view.notice,
            )
            step()
        }
    }

    fun add(slot: ChatFileSlot, text: String, images: List<DraftImage>): FollowUpAdd {
        val key = loadedKey(slot) ?: return FollowUpAdd.NotReady
        val checked = views.value.getValue(key).queue.check(text, images)
        if (checked == FollowUpAdd.Added) {
            changeQueue(key) { it.add(FollowUp(UUID.randomUUID().toString(), text, images)) }
        }
        return checked
    }

    /** `false` when the message is already on its way. */
    fun edit(slot: ChatFileSlot, id: String, text: String): Boolean {
        val key = loadedKey(slot) ?: return false
        if (text.isBlank() || !has(key, id, FollowUpState.Waiting) && !has(key, id, FollowUpState.Paused)) return false
        changeQueue(key) { it.edit(id, text) }
        return true
    }

    fun remove(slot: ChatFileSlot, id: String): Boolean {
        val key = loadedKey(slot) ?: return false
        if (views.value[key]?.checking == id) return false
        return changeQueue(key) { it.remove(id) }
    }

    fun resume(slot: ChatFileSlot) {
        val key = loadedKey(slot) ?: return
        update(key) { it.copy(notice = null) }
        changeQueue(key) { it.resume() }
    }

    fun pause(sessionId: String) {
        val key = loadedKey(currentSlot(sessionId)) ?: return
        changeQueue(key) { it.pauseAll() }
    }

    fun dismissNotice(slot: ChatFileSlot) {
        val key = FollowUpKey.of(slot) ?: return
        update(key) { it.copy(notice = null) }
    }

    /** Takes over a direct send with an unknown delivery. */
    fun uncertain(slot: ChatFileSlot, item: FollowUp): Boolean {
        val key = loadedKey(slot) ?: return false
        return changeQueue(key) { it.addUncertain(item) }
    }

    /** The host has queued a message of this chat; the next one waits for the end of its turn. */
    fun accepted(sessionId: String) {
        val key = FollowUpKey.of(currentSlot(sessionId)) ?: return
        val view = views.value[key] ?: FollowUpView()
        mutableViews.value += key to view.copy(awaiting = AwaitedTurn(port.summaryRequests))
    }

    /** The accepted message carried images. The newest one replaces what this queue remembers. */
    fun watchImages(slot: ChatFileSlot, sent: SentImageMessage) {
        val key = FollowUpKey.of(slot) ?: return
        if (sentImages[slot] !== sent) sentImages.forget(slot)
        update(key) { it.copy(awaiting = it.awaiting?.copy(images = sent)) }
    }

    /** Only after a tap of the user: the same message with its original head. */
    fun recheck(slot: ChatFileSlot, id: String): Boolean {
        val key = loadedKey(slot) ?: return false
        val view = views.value.getValue(key)
        val item = view.queue.items.firstOrNull { it.id == id && it.state == FollowUpState.Uncertain } ?: return false
        val head = item.attemptHead ?: return false
        val generation = port.state.value.generation ?: return false
        if (view.checking != null || FollowUpKey.of(currentSlot(key.sessionId)) != key) return false
        update(key) { it.copy(checking = id) }
        val reset = resets
        val attempt = DraftAttempt(item.text, head, id, item.images.map { it.image })
        val admitted = port.recheck(key.sessionId, generation, attempt) answer@{ result ->
            if (reset != resets) return@answer
            update(key) { it.copy(checking = null) }
            if (!has(key, id, FollowUpState.Uncertain)) return@answer
            when (result) {
                // The first attempt may already be in the chat, so no earlier row is a safe boundary.
                DraftResult.Accepted, is DraftResult.ExactAccepted -> settle(key, item, head, previousUserItem = null)
                is DraftResult.Rejected -> changeQueue(key) { it.uncertain(id, result.error) }
            }
        }
        if (!admitted) update(key) { it.copy(checking = null) }
        return admitted
    }

    /** Removes the queue together with its session. */
    suspend fun forget(key: FollowUpKey) {
        mutableViews.value -= key
        loading.remove(key)
        retrying.remove(key)
        retained.remove(key)?.let { port.release(key.sessionId, it) }
        saving.withLock { port.delete(key) }
    }

    /** The owner is gone. What is saved stays and comes back paused or uncertain. */
    fun reset() {
        resets++
        for ((key, epoch) in retained) port.release(key.sessionId, epoch)
        retained.clear()
        loading.clear()
        retrying.clear()
        mutableViews.value = emptyMap()
        sentImages.clearCloud()
    }

    private fun currentSlot(sessionId: String) = ChatFileSlot(ChatFileOwner.of(port.state.value), sessionId)

    private fun loadedKey(slot: ChatFileSlot): FollowUpKey? =
        FollowUpKey.of(slot)?.takeIf { views.value[it]?.loaded == true }

    private fun has(key: FollowUpKey, id: String, state: FollowUpState): Boolean =
        views.value[key]?.queue?.items?.any { it.id == id && it.state == state } == true

    private fun update(key: FollowUpKey, change: (FollowUpView) -> FollowUpView) {
        val view = views.value[key] ?: return
        mutableViews.value += key to change(view)
    }

    /** `false` when the step was not allowed. */
    private fun changeQueue(key: FollowUpKey, change: (FollowUpQueue) -> FollowUpQueue): Boolean {
        val queue = views.value[key]?.queue ?: return false
        val next = change(queue)
        if (next == queue) return false
        update(key) { it.copy(queue = next) }
        saveLater(key)
        step()
        return true
    }

    private fun saveLater(key: FollowUpKey) {
        val reset = resets
        scope.launch {
            if (!persist(key) && reset == resets) update(key) { it.copy(notice = FollowUpNotice.NotSaved) }
        }
    }

    /** Saves the newest queue. Only `true` proves that it is on the disk. */
    private suspend fun persist(key: FollowUpKey): Boolean {
        val reset = resets
        return saving.withLock {
            val queue = views.value[key]?.takeIf { it.loaded }?.queue
            if (reset != resets || queue == null) return@withLock false
            try {
                port.save(key, queue)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                return@withLock false
            }
            if (reset != resets) return@withLock false
            update(key) { if (it.notice == FollowUpNotice.NotSaved) it.copy(notice = null) else it }
            true
        }
    }

    /** State changes can call back in here, so one run is always finished before the next. */
    private fun step() {
        if (stepping) {
            again = true
            return
        }
        stepping = true
        try {
            do {
                again = false
                for (key in views.value.keys) {
                    if (FollowUpKey.of(currentSlot(key.sessionId)) == key) advance(key)
                }
            } while (again)
        } finally {
            stepping = false
        }
    }

    private fun advance(key: FollowUpKey) {
        val state = port.state.value
        val awaited = views.value[key]?.awaiting
        if (awaited != null) {
            val next = awaited.observe(state, key.sessionId)
            if (next != awaited) update(key) { it.copy(awaiting = next) }
            // Later messages would hide the refusal and lose the refused message.
            if (next == null && awaited.imagesRefused(state, key.sessionId) &&
                views.value[key]?.queue?.items?.isNotEmpty() == true
            ) {
                update(key) { it.copy(notice = FollowUpNotice.PreviousRejected) }
                changeQueue(key) { it.pauseAll() }
            }
        }
        val view = views.value[key] ?: return
        // A chat that is not open has no snapshot, so the queue keeps it attached.
        val wanted = view.queue.items.any { it.state == FollowUpState.Waiting || it.state == FollowUpState.Sending }
        // Another epoch means the connection has dropped its observers.
        if (wanted && retained[key] != state.sessionResetEpoch) {
            retained[key] = state.sessionResetEpoch
            port.retain(key.sessionId, state.sessionResetEpoch)
        } else if (!wanted) {
            retained.remove(key)?.let { port.release(key.sessionId, it) }
        }
        if (!view.loaded || view.awaiting != null || key in retrying) return
        val item = view.queue.nextToSend() ?: return
        val head = state.followUpHead(key.sessionId) ?: return
        val generation = state.generation ?: return
        val previousUserItem = state.windows[key.sessionId]?.snapshot?.transcript
            ?.lastOrNull { it.kind == TranscriptKind.USER }?.id
        update(key) { it.copy(queue = it.queue.markSending(item.id, head)) }
        scope.launch { send(key, item.id, generation, head, previousUserItem) }
    }

    private suspend fun send(
        key: FollowUpKey, id: String, generation: Long, head: SessionCursor, previousUserItem: String?,
    ) {
        val reset = resets
        // After a crash the saved state must show that this message may have been sent.
        val saved = persist(key)
        if (reset != resets || !has(key, id, FollowUpState.Sending)) return
        if (!saved) {
            changeQueue(key) { it.refused(id, port.text(R.string.follow_up_not_saved), again = false) }
            return
        }
        val item = views.value[key]?.queue?.items?.firstOrNull { it.id == id } ?: return
        val attempt = DraftAttempt(item.text, head, id, item.images.map { it.image })
        val admitted = port.submit(key.sessionId, generation, attempt) answer@{ result ->
            if (reset != resets || !has(key, id, FollowUpState.Sending)) return@answer
            when (result) {
                DraftResult.Accepted, is DraftResult.ExactAccepted -> settle(key, item, head, previousUserItem)
                is DraftResult.Rejected -> if (result.ambiguous) {
                    changeQueue(key) { it.uncertain(id, result.error) }
                } else {
                    retrying.add(key)
                    changeQueue(key) { it.refused(id, result.error, again = result.retryable) }
                    if (has(key, id, FollowUpState.Waiting)) retryLater(key) else retrying.remove(key)
                }
            }
        }
        if (!admitted) {
            // No step here: only a new state can change the answer.
            update(key) { it.copy(queue = it.queue.released(id)) }
            saveLater(key)
        }
    }

    private fun retryLater(key: FollowUpKey) {
        val reset = resets
        scope.launch {
            delay(retryDelayMs)
            if (reset != resets) return@launch
            retrying.remove(key)
            step()
        }
    }

    private fun settle(key: FollowUpKey, item: FollowUp, head: SessionCursor, previousUserItem: String?) {
        update(key) { it.copy(awaiting = it.awaiting ?: AwaitedTurn(port.summaryRequests)) }
        if (item.images.isNotEmpty()) {
            val slot = currentSlot(key.sessionId)
            val sent = SentImageMessage(
                item.text, item.text, item.images, item.images.size, item.id, head, previousUserItem,
            )
            sentImages.remember(slot, sent)
            watchImages(slot, sent)
        }
        changeQueue(key) { it.accepted(item.id) }
    }
}
