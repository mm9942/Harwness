package dev.harw.mobile

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodTicket

internal sealed interface DodAnswerResult {
    data class Accepted(val receipt: MobileDodAnswerReceipt) : DodAnswerResult
    data object Unavailable : DodAnswerResult
    data object Unknown : DodAnswerResult
}

internal data class DodAnswerStatus(
    val scope: DodAlertScope? = null,
    val loaded: Boolean = false,
    val sending: Boolean = false,
    val pending: MobileDodAnswerRequest? = null,
    val pendingAnswerScope: String? = null,
    val receipt: MobileDodAnswerReceipt? = null,
    val message: String? = null,
) {
    fun receiptLookup(activeActor: String?): String? =
        pending?.requestId?.takeIf { !sending && activeActor != null && pendingAnswerScope == activeActor }

    fun exactReceipt(activeActor: String?, candidates: List<MobileDodAnswerReceipt>): MobileDodAnswerReceipt? {
        if (receiptLookup(activeActor) == null) return null
        return candidates.firstOrNull { it.request == pending }
    }
}

/** Owns authorization aftermath outside the composition. Storage is written
 * before transport admission. Restoring a record can only query its receipt.
 */
internal class DodAnswerStore(
    private val store: DeviceStore,
    private val storage: Mutex,
    private val jobs: CoroutineScope,
    private val current: () -> DodAlertScope?,
    private val answer: suspend (DodAlertScope, MobileDodAnswerRequest) -> DodAnswerResult,
) {
    private val status = MutableStateFlow(DodAnswerStatus())
    val state = status.asStateFlow()

    suspend fun activate(scope: DodAlertScope?) {
        status.value = DodAnswerStatus(scope)
        if (scope == null) return
        val restored = storageResult { read()?.takeIf { it.source == scope.source } }
        if (current() != scope) return
        status.value = restored.fold(
            onSuccess = { DodAnswerStatus(scope, loaded = true, pending = it?.request, pendingAnswerScope = it?.actorScope) },
            onFailure = { DodAnswerStatus(scope, message = "Could not read the encrypted answer status.") },
        )
    }

    fun submit(scope: DodAlertScope, actorScope: String, request: MobileDodAnswerRequest) {
        val before = status.value
        if (current() != scope || before.scope != scope || !before.loaded || before.sending || before.pending != null) return
        status.value = before.copy(sending = true, message = null)
        jobs.launch {
            val record = StoredDodAnswer(scope.source, actorScope, request)
            val wrote = storageResult {
                if (current() != scope || read()?.source == scope.source) return@storageResult false
                val plain = record.encode()
                try { store.writeDodAnswer(plain) } finally { plain.fill(0) }
                true
            }
            if (wrote.getOrNull() != true) {
                val restored = storageResult { read()?.takeIf { it.source == scope.source } }
                publish(scope) { it.copy(sending = false, pending = restored.getOrNull()?.request,
                    pendingAnswerScope = restored.getOrNull()?.actorScope, loaded = restored.isSuccess,
                    message = "Could not record this answer before sending.") }
                return@launch
            }
            publish(scope) { it.copy(pending = request, pendingAnswerScope = actorScope) }
            when (val result = answer(scope, request)) {
                is DodAnswerResult.Accepted -> complete(scope, record, result.receipt)
                DodAnswerResult.Unavailable -> complete(scope, record, null)
                DodAnswerResult.Unknown -> publish(scope) { it.copy(sending = false,
                    message = "Outcome unknown. Check the retained receipt on this source.") }
            }
        }
    }

    fun reconcile(scope: DodAlertScope, actorScope: String?, receipt: MobileDodAnswerReceipt?) {
        val before = status.value
        val request = before.pending ?: return
        if (actorScope == null || before.pendingAnswerScope != actorScope || current() != scope ||
            before.scope != scope || before.sending || receipt?.request != request) return
        status.value = before.copy(sending = true)
        jobs.launch { complete(scope, StoredDodAnswer(scope.source, actorScope, request), receipt) }
    }

    fun acknowledgeUnknown(scope: DodAlertScope, expected: MobileDodAnswerRequest) {
        val before = status.value
        val actorScope = before.pendingAnswerScope ?: return
        if (current() != scope || before.scope != scope || before.sending || before.pending != expected) return
        status.value = before.copy(sending = true)
        jobs.launch {
            val cleared = storageResult {
                if (read() == StoredDodAnswer(scope.source, actorScope, expected)) store.clearDodAnswer()
            }.isSuccess
            publish(scope) { it.copy(sending = false, pending = expected.takeUnless { cleared },
                pendingAnswerScope = actorScope.takeUnless { cleared },
                message = if (cleared) "Previous answer outcome remains unknown."
                    else "Could not clear the encrypted answer status.") }
        }
    }

    private suspend fun complete(
        scope: DodAlertScope, record: StoredDodAnswer, receipt: MobileDodAnswerReceipt?,
    ) {
        val cleared = storageResult {
            if (read() == record) store.clearDodAnswer()
        }.isSuccess
        publish(scope) {
            it.copy(sending = false, pending = record.request.takeUnless { cleared }, receipt = receipt,
                pendingAnswerScope = record.actorScope.takeUnless { cleared },
                message = if (cleared) {
                    if (receipt == null) "Answer unavailable before sending." else null
                } else "Could not clear the encrypted answer status. Check the retained receipt.")
        }
    }

    private fun read(): StoredDodAnswer? {
        val plain = store.readDodAnswer() ?: return null
        return try { StoredDodAnswer.decode(plain) } finally { plain.fill(0) }
    }

    private fun publish(scope: DodAlertScope, state: (DodAnswerStatus) -> DodAnswerStatus) {
        val before = status.value
        if (current() == scope && before.scope == scope) status.value = state(before)
    }

    private suspend fun <T> storageResult(action: () -> T): Result<T> = withContext(Dispatchers.IO) {
        try {
            Result.success(storage.withLock { action() })
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            Result.failure(error)
        }
    }
}

private data class StoredDodAnswer(
    val source: DodSourceScope, val actorScope: String, val request: MobileDodAnswerRequest,
) {
    fun encode(): ByteArray = JSONObject()
        .put("profile", source.profile).put("device", source.device)
        .put("actor", actorScope)
        .put("request", request.requestId).put("answer", request.answer.name)
        .put("epoch", request.ticket.ownerEpoch).put("revision", request.ticket.revision.toString())
        .put("finding", request.ticket.findingId).put("digest", request.ticket.recordDigest)
        .toString().encodeToByteArray()

    companion object {
        private val uuid = Regex("^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        private val digest = Regex("^[0-9a-f]{64}$")
        private val profileKey = Regex("^[A-Za-z0-9_-]{43}$")
        private val deviceId = Regex("^phone-[0-9a-f]{32}$")

        fun decode(plain: ByteArray): StoredDodAnswer {
            val json = JSONObject(plain.decodeToString(throwOnInvalidSequence = true))
            fun match(key: String, regex: Regex) = json.getString(key).also { require(regex.matches(it)) }
            val scope = DodSourceScope(match("profile", profileKey), match("device", deviceId))
            val ticket = MobileDodTicket(match("epoch", uuid), match("finding", uuid), match("digest", digest),
                json.getString("revision").toULong().also { require(it > 0uL) })
            return StoredDodAnswer(scope, match("actor", digest), MobileDodAnswerRequest(match("request", uuid), ticket,
                MobileDodAnswer.valueOf(json.getString("answer"))))
        }
    }
}
