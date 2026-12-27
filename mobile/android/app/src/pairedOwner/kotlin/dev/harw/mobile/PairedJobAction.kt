package dev.harw.mobile

import dev.harw.paired.JobCall
import dev.harw.paired.JobReply
import dev.harw.paired.Literal
import dev.harw.paired.Operation
import dev.harw.paired.Phase
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_app_paired_ffi.JobControl
import uniffi.harw_app_paired_ffi.JobResponse
import uniffi.harw_app_paired_ffi.PageResult
import uniffi.harw_app_paired_ffi.PairedJob
import uniffi.harw_app_paired_ffi.lookupRegisteredApp
import uniffi.harw_app_paired_ffi.restoreRegisteredApp

// Internal only. Native owner supplies immutable intent fields after exact
// Workbench review, never parcel values. An intent does not replace the
// independent take_action at the signing boundary.
internal interface IssuedJobIntent {
    val owner: ReviewedRegistration
    val approved: JobCall
    val localReference: ULong
    val restored: Boolean
    fun current(): Boolean
    fun retire()
}

private fun ByteArray.pinHex() = joinToString("") { "%02x".format(it.toInt() and 255) }

internal class PairedJobAction(private val intent: IssuedJobIntent) : ReviewedAction {
    override val registration = intent.owner
    override val expected = intent.approved
    private val reference = intent.localReference
    private val restored = intent.restored
    private val used = AtomicBoolean()
    private val ended = AtomicBoolean()
    private var job: PairedJob? = null
    private var page: PageResult.Ready? = null

    private fun live() = !ended.get() && registration === intent.owner &&
        registration.current() && intent.current() && reference != 0uL &&
        intent.localReference == reference && restored == intent.restored &&
        expected == intent.approved && expected.correlation == registration.correlation

    override fun retire() {
        if (ended.compareAndSet(false, true)) {
            try { intent.retire() } finally {
                page = null
                job?.destroy()
                job = null
            }
        }
    }

    override suspend fun dispatch(
        visit: AndroidAppOwnerVisit,
        incoming: AndroidAppOwnerVisit.IncomingAction,
    ): JobReply {
        if (!used.compareAndSet(false, true) || !live() ||
            (restored && expected.op == Operation.SUBMIT)) return JobReply.Denied
        val fresh = withContext(Dispatchers.Main.immediate) {
            incoming.consumeForReview() && visit.stillCurrent()
        }
        if (!fresh || !live()) return JobReply.Denied
        val handle = (if (restored) restoreRegisteredApp(reference) else lookupRegisteredApp(reference))
            ?: return JobReply.Unavailable
        val approved = try { handle.job() } finally { handle.destroy() }
        if (approved == null) return JobReply.Denied
        job = approved
        if (!live()) return JobReply.Denied
        val result = when (expected.op) {
            Operation.SUBMIT -> approved.submitOnce()
            Operation.STATUS -> approved.status()
            Operation.RESULT -> approved.resultCommitment()
            Operation.PAUSE -> approved.control(JobControl.PAUSE, expected.revision)
            Operation.RESUME -> approved.control(JobControl.RESUME, expected.revision)
            Operation.CANCEL -> approved.control(JobControl.CANCEL, expected.revision)
            Operation.RESOLVE -> return resolve(approved)
            Operation.OPEN, Operation.CLOSE -> return JobReply.Denied
        }
        return when (result) {
            is JobResponse.Status -> JobReply.State(Phase.valueOf(result.phase.name), result.revision)
            is JobResponse.Commitment -> JobReply.Commitment(result.epoch, result.digest.pinHex())
            JobResponse.Denied -> JobReply.Denied
            JobResponse.Revoked -> if (expected.op in setOf(Operation.SUBMIT, Operation.PAUSE,
                Operation.RESUME, Operation.CANCEL)) JobReply.AckUnknown else JobReply.Denied
            JobResponse.Stale -> JobReply.Stale
            JobResponse.AckUnknown -> JobReply.AckUnknown
            JobResponse.Unsupported, JobResponse.Busy -> JobReply.Unavailable
        }
    }

    private suspend fun resolve(approved: PairedJob): JobReply {
        val digest = ByteArray(32) { i -> expected.receipt.substring(2*i, 2*i+2).toInt(16).toByte() }
        if (!approved.pageIsCurrent(expected.document, expected.revision, expected.epoch, digest))
            return JobReply.Stale
        return when (val result = approved.resolvePage()) {
            is PageResult.Ready -> {
                if (result.document != expected.document || result.revision != expected.revision ||
                    result.epoch != expected.epoch || !result.receiptDigest.contentEquals(digest))
                    return JobReply.Stale
                page = result
                JobReply.Page(result.document, result.revision, result.epoch, expected.receipt,
                    result.resultDigest.pinHex(), result.slots.map { Literal(it.id, it.text) })
            }
            PageResult.Denied, PageResult.Revoked, PageResult.Invalid -> JobReply.Denied
            PageResult.Stale -> JobReply.Stale
            PageResult.Unavailable -> JobReply.Unavailable
        }
    }

    override fun disclosureCurrent(): Boolean {
        if (!live()) return false
        val result = page ?: return true
        return job?.pageIsCurrent(result.document, result.revision, result.epoch,
            result.receiptDigest) == true && live()
    }
}
