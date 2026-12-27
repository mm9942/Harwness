package dev.harw.paired

import android.os.IBinder
import android.os.Parcel

// Shared source, no dependency on the owner process or its UniFFI handles.
// The correlation is public, opaque to the client and never authorizes access.
enum class Operation(val code: Int) {
    OPEN(1), SUBMIT(2), STATUS(3), RESULT(4), PAUSE(5), RESUME(6), CANCEL(7), RESOLVE(8), CLOSE(9)
}

internal fun String.isPin() = length == 64 && any { it != '0' } && all { it in "0123456789abcdef" }

data class JobCall(
    val correlation: String,
    val op: Operation,
    val sequence: ULong,
    val revision: ULong = 0uL,
    val document: ULong = 0uL,
    val epoch: ULong = 0uL,
    val receipt: String = "",
) {
    override fun toString() = "JobCall($op)"

    init {
        require(correlation.isPin() && ((op == Operation.OPEN) == (sequence == 0uL)))
        if (op == Operation.RESOLVE) {
            require(document != 0uL && revision != 0uL && epoch != 0uL && receipt.isPin())
        } else {
            require(document == 0uL && epoch == 0uL && receipt.isEmpty())
            require((revision != 0uL) == (op in setOf(Operation.PAUSE, Operation.RESUME, Operation.CANCEL)))
        }
    }
}

// No arbitrary text request, destination selector, package, profile, grant,
// session, native reference or credential is accepted from the caller.
enum class Phase(val code: Int) {
    PENDING(1), READY(2), RUNNING(3), COMPLETED(4), BLOCKED(5), FAILED(6), CANCELLED(7)
}

class Literal(val id: ULong, val text: String)

sealed interface JobReply {
    data object Opened : JobReply
    data object Closed : JobReply
    data object Denied : JobReply
    data object Stale : JobReply
    data object Unavailable : JobReply
    data object AckUnknown : JobReply
    class State(val phase: Phase, val revision: ULong) : JobReply
    class Commitment(val epoch: ULong, val receipt: String) : JobReply
    class Page(val document: ULong, val revision: ULong, val epoch: ULong,
               val receipt: String, val result: String, val slots: List<Literal>) : JobReply
}

internal object OwnerWire {
    const val NAME = "dev.harw.mobile.paired.job.v1"
    const val TRANSACTION = IBinder.FIRST_CALL_TRANSACTION
    const val LIMIT = 73728
    private const val VERSION = 1

    fun send(p: Parcel, token: IBinder, call: JobCall) = with(p) {
        writeInterfaceToken(NAME)
        writeInt(VERSION)
        writeStrongBinder(token)
        writeInt(call.op.code)
        writeString(call.correlation)
        writeLong(call.sequence.toLong())
        writeLong(call.revision.toLong())
        writeLong(call.document.toLong())
        writeLong(call.epoch.toLong())
        writeString(call.receipt)
    }

    fun receive(p: Parcel): Pair<IBinder, JobCall> = with(p) {
        require(dataSize() in 1..2048 && !hasFileDescriptors())
        enforceInterface(NAME)
        require(readInt() == VERSION)
        val token = requireNotNull(readStrongBinder())
        val code = readInt()
        val op = Operation.entries.single { it.code == code }
        val call = JobCall(requireNotNull(readString()), op, readLong().toULong(), readLong().toULong(),
            readLong().toULong(), readLong().toULong(), requireNotNull(readString()))
        require(dataAvail() == 0)
        token to call
    }

    private fun validatePage(page: JobReply.Page, call: JobCall) {
        require(call.op == Operation.RESOLVE && page.document == call.document &&
            page.revision == call.revision && page.epoch == call.epoch &&
            page.receipt == call.receipt && page.result.isPin())
        require(page.slots.size in 1..64 && page.slots.sumOf { it.text.toByteArray().size.toLong() } <= 32768L)
        val seen = HashSet<ULong>()
        require(page.slots.all { it.id != 0uL && seen.add(it.id) && it.text.isNotBlank() &&
            it.text.toByteArray().size <= 4096 && it.text.none { c -> c.isISOControl() && c != '\n' && c != '\t' } })
    }

    fun write(p: Parcel, call: JobCall, value: JobReply) = with(p) {
        writeNoException()
        writeInt(VERSION)
        writeString(call.correlation)
        writeLong(call.sequence.toLong())
        writeInt(call.op.code)
        when (value) {
            JobReply.Denied -> writeInt(0)
            JobReply.Opened -> writeInt(1)
            JobReply.Closed -> writeInt(2)
            JobReply.Stale -> writeInt(3)
            JobReply.Unavailable -> writeInt(4)
            JobReply.AckUnknown -> writeInt(5)
            is JobReply.State -> {
                writeInt(6)
                writeInt(value.phase.code)
                writeLong(value.revision.toLong())
            }
            is JobReply.Commitment -> {
                writeInt(7)
                writeLong(value.epoch.toLong())
                writeString(value.receipt)
            }
            is JobReply.Page -> {
                validatePage(value, call)
                writeInt(8)
                writeLong(value.document.toLong())
                writeLong(value.revision.toLong())
                writeLong(value.epoch.toLong())
                writeString(value.receipt)
                writeString(value.result)
                writeInt(value.slots.size)
                value.slots.forEach {
                    writeLong(it.id.toLong())
                    writeString(it.text)
                }
            }
        }
        require(dataSize() <= LIMIT)
    }

    fun read(p: Parcel, call: JobCall): JobReply = with(p) {
        require(dataSize() in 1..LIMIT && !hasFileDescriptors())
        readException()
        require(readInt() == VERSION && readString() == call.correlation &&
            readLong().toULong() == call.sequence && readInt() == call.op.code)
        val value = when (readInt()) {
            0 -> JobReply.Denied
            1 -> JobReply.Opened.also { require(call.op == Operation.OPEN) }
            2 -> JobReply.Closed.also { require(call.op == Operation.CLOSE) }
            3 -> JobReply.Stale
            4 -> JobReply.Unavailable
            5 -> JobReply.AckUnknown
            6 -> {
                require(call.op in setOf(Operation.SUBMIT, Operation.STATUS, Operation.CANCEL,
                    Operation.PAUSE, Operation.RESUME))
                val code = readInt()
                JobReply.State(Phase.entries.single { it.code == code }, readLong().toULong())
            }
            7 -> {
                require(call.op == Operation.RESULT)
                val epoch = readLong().toULong()
                val receipt = requireNotNull(readString())
                require(epoch != 0uL && receipt.isPin())
                JobReply.Commitment(epoch, receipt)
            }
            8 -> {
                val doc = readLong().toULong()
                val rev = readLong().toULong()
                val epoch = readLong().toULong()
                val digest = requireNotNull(readString())
                val result = requireNotNull(readString())
                val n = readInt()
                require(n in 1..64)
                val slots = List(n) { Literal(readLong().toULong(), requireNotNull(readString())) }
                JobReply.Page(doc, rev, epoch, digest, result, slots).also { validatePage(it, call) }
            }
            else -> error("Unsupported owner reply")
        }
        require(dataAvail() == 0)
        value
    }
}
