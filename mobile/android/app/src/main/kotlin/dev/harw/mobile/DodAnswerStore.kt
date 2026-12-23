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
import org.json.JSONArray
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
    val recipient: String? = null,
    val loaded: Boolean = false,
    val sending: Boolean = false,
    val unresolved: List<MobileDodAnswerRequest> = emptyList(),
    val receipt: MobileDodAnswerReceipt? = null,
    val messageRes: Int? = null,
    internal val binding: Any = Any(),
    val checking: MobileDodAnswerRequest? = null,
) {
    fun receiptRequest(activeActor: String?, preferred: String? = null): MobileDodAnswerRequest? {
        if (!loaded || sending || activeActor == null || recipient != activeActor) return null
        val id = preferred ?: unresolved.lastOrNull()?.requestId ?: return null
        return unresolved.singleOrNull { it.requestId == id }
    }

    fun receiptLookup(activeActor: String?, preferred: String? = null) =
        receiptRequest(activeActor, preferred)?.requestId

    fun exactReceipt(activeActor: String?, candidates: List<MobileDodAnswerReceipt>): MobileDodAnswerReceipt? {
        if (receiptLookup(activeActor) == null) return null
        return candidates.firstOrNull { it.request in unresolved }
    }

    fun mayAnswer(ticket: MobileDodTicket): Boolean = loaded && !sending && checking == null &&
        receipt?.request?.ticket != ticket && unresolved.none { it.ticket == ticket }
}

private typealias StoredDodAnswer = DodPendingRecord<DodSourceScope, MobileDodTicket, MobileDodAnswerRequest>

/** Retain encrypted same-recipient recovery records before transport admission. */
internal class DodAnswerStore(
    private val store: DeviceStore,
    private val storage: Mutex,
    private val jobs: CoroutineScope,
    private val current: () -> DodAlertScope?,
    private val answer: suspend (DodAlertScope, String, Any, MobileDodAnswerRequest) -> DodAnswerResult,
) {
    private val status = MutableStateFlow(DodAnswerStatus())
    val state = status.asStateFlow()

    fun activate(scope: DodAlertScope?) { status.value = DodAnswerStatus(scope) }

    /** The recipient is learned only from an authenticated current inbox. */
    fun bindRecipient(scope: DodAlertScope, actor: String?) {
        if (current() != scope || status.value.scope != scope || status.value.recipient == actor) return
        val bound = DodAnswerStatus(scope, actor)
        status.value = bound
        if (actor == null) return
        jobs.launch {
            val restored = storageResult { read() }
            publish(scope, actor, bound.binding) { before ->
                restored.fold(
                    onSuccess = { before.copy(loaded = true, unresolved = exact(scope, actor, it)) },
                    onFailure = { before.copy(messageRes = R.string.dod_status_answer_read_failed) },
                )
            }
        }
    }

    fun recipientCurrent(scope: DodAlertScope, actor: String, binding: Any): Boolean =
        current() == scope && status.value.let { it.scope == scope && it.recipient == actor && it.binding === binding }

    /** All windows share the action channel. Do not admit a second lookup
     * or put a new answer in the ledger while that channel is occupied. */
    suspend fun checkReceipt(
        scope: DodAlertScope, actor: String, request: MobileDodAnswerRequest,
        readOnly: suspend (Any) -> DodAnswerResult,
    ): DodAnswerResult {
        val before = status.value
        if (!recipientCurrent(scope, actor, before.binding) || before.checking != null ||
            before.receiptRequest(actor, request.requestId) != request
        ) return DodAnswerResult.Unavailable
        status.value = before.copy(checking = request)
        return try {
            readOnly(before.binding)
        } finally {
            publish(scope, actor, before.binding) { it.copy(checking = null) }
        }
    }

    fun submit(scope: DodAlertScope, actor: String, request: MobileDodAnswerRequest, viewCurrent: () -> Boolean) {
        val before = status.value
        val binding = before.binding
        if (!viewCurrent() || !recipientCurrent(scope, actor, binding) || !before.mayAnswer(request.ticket)) return
        status.value = before.copy(sending = true, messageRes = null)
        jobs.launch {
            val record = StoredDodAnswer(scope.source, actor, request.requestId, request.ticket, request)
            val wrote = storageResult {
                val retained = read()
                if (!recipientCurrent(scope, actor, binding) ||
                    !dodAnswerAdmissible(retained, scope.source, actor, request.ticket, request.requestId)) {
                    return@storageResult false
                }
                write(retained + record)
                true
            }
            if (wrote.getOrNull() != true) {
                val restored = storageResult { read() }
                publish(scope, actor, binding) { before -> before.copy(sending = false, loaded = restored.isSuccess,
                    unresolved = restored.getOrNull()?.let { exact(scope, actor, it) } ?: before.unresolved,
                    messageRes = R.string.dod_status_answer_record_failed) }
                return@launch
            }
            publish(scope, actor, binding) { it.copy(unresolved = it.unresolved + request) }
            if (!recipientCurrent(scope, actor, binding)) return@launch
            if (!viewCurrent()) {
                complete(scope, binding, record, null)
                return@launch
            }
            when (val result = answer(scope, actor, binding, request)) {
                is DodAnswerResult.Accepted -> complete(scope, binding, record, result.receipt)
                DodAnswerResult.Unavailable -> complete(scope, binding, record, null)
                DodAnswerResult.Unknown -> publish(scope, actor, binding) { it.copy(sending = false,
                    messageRes = R.string.dod_status_answer_unknown) }
            }
        }
    }

    fun reconcile(scope: DodAlertScope, actor: String?, receipt: MobileDodAnswerReceipt?) {
        val before = status.value
        val request = receipt?.request ?: return
        val binding = before.binding
        if (actor == null || request !in before.unresolved || before.sending || !recipientCurrent(scope, actor, binding)) return
        status.value = before.copy(sending = true)
        jobs.launch { complete(scope, binding, StoredDodAnswer(scope.source, actor, request.requestId, request.ticket, request), receipt) }
    }

    private suspend fun complete(scope: DodAlertScope, binding: Any, record: StoredDodAnswer, receipt: MobileDodAnswerReceipt?) {
        val cleared = storageResult {
            val retained = read()
            if (record in retained) write(retained.filterNot { it == record })
        }.isSuccess
        publish(scope, record.recipient, binding) {
            it.copy(sending = false, unresolved = if (cleared) it.unresolved - record.request else it.unresolved,
                receipt = receipt,
                messageRes = if (cleared) {
                    if (receipt == null) R.string.dod_status_answer_unavailable else null
                } else R.string.dod_status_answer_clear_failed)
        }
    }

    private fun exact(scope: DodAlertScope, actor: String, retained: List<StoredDodAnswer>): List<MobileDodAnswerRequest> =
        dodPendingFor(retained, scope.source, actor).map { it.request }

    private fun read(): List<StoredDodAnswer> {
        val plain = store.readDodAnswer() ?: return emptyList()
        return try { DodAnswerDocument.decode(plain) } finally { plain.fill(0) }
    }

    private fun write(records: List<StoredDodAnswer>) {
        if (records.isEmpty()) {
            store.clearDodAnswer()
        } else {
            val plain = DodAnswerDocument.encode(records)
            try { store.writeDodAnswer(plain) } finally { plain.fill(0) }
        }
    }

    private fun publish(scope: DodAlertScope, actor: String, binding: Any, update: (DodAnswerStatus) -> DodAnswerStatus) {
        if (recipientCurrent(scope, actor, binding)) status.value = update(status.value)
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

private object DodAnswerDocument {
    private const val MaxRecords = 256
    private val uuid = Regex("^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
    private val digest = Regex("^[0-9a-f]{64}$")
    private val profileKey = Regex("^[A-Za-z0-9_-]{43}$")
    private val deviceId = Regex("^phone-[0-9a-f]{32}$")

    fun encode(records: List<StoredDodAnswer>): ByteArray {
        require(records.size in 1..MaxRecords)
        return JSONObject().put("version", 2).put("records", JSONArray().apply {
            for (record in records) {
                put(JSONObject().put("profile", record.source.profile).put("device", record.source.device)
                    .put("actor", record.recipient).put("request", record.requestId).put("answer", record.request.answer.name)
                    .put("epoch", record.ticket.ownerEpoch).put("revision", record.ticket.revision.toString())
                    .put("finding", record.ticket.findingId).put("digest", record.ticket.recordDigest))
            }
        }).toString().encodeToByteArray()
    }

    fun decode(plain: ByteArray): List<StoredDodAnswer> {
        val json = JSONObject(plain.decodeToString(throwOnInvalidSequence = true))
        if (!json.has("version")) return listOf(decodeRecord(json))
        require(json.getInt("version") == 2)
        val records = json.getJSONArray("records")
        require(records.length() in 1..MaxRecords)
        return buildList {
            for (index in 0 until records.length()) {
                val record = decodeRecord(records.getJSONObject(index))
                require(dodAnswerAdmissible(this, record.source, record.recipient, record.ticket, record.requestId))
                add(record)
            }
        }
    }

    private fun decodeRecord(json: JSONObject): StoredDodAnswer {
        fun match(key: String, regex: Regex) = json.getString(key).also { require(regex.matches(it)) }
        val scope = DodSourceScope(match("profile", profileKey), match("device", deviceId))
        val ticket = MobileDodTicket(match("epoch", uuid), match("finding", uuid), match("digest", digest),
            json.getString("revision").toULong().also { require(it > 0uL) })
        val request = MobileDodAnswerRequest(match("request", uuid), ticket, MobileDodAnswer.valueOf(json.getString("answer")))
        return StoredDodAnswer(scope, match("actor", digest), request.requestId, ticket, request)
    }
}
