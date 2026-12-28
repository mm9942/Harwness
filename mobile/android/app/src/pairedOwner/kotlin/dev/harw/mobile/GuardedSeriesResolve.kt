package dev.harw.mobile

import dev.harw.paired.JobCall
import dev.harw.paired.JobReply
import dev.harw.paired.Literal
import dev.harw.paired.Operation
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileSeriesResolve

/** One owner-installed RESOLVE. No fallback to PairedJobAction on failure. */
internal class GuardedSeriesResolve private constructor(
    private val intent: IssuedJobIntent,
    private val handle: MobileSeriesResolve,
) : ReviewedAction {
    override val registration = intent.owner
    override val expected: JobCall = intent.approved
    private val reference = intent.localReference
    private val used = AtomicBoolean()
    private val ended = AtomicBoolean()

    private fun live() = !ended.get() && !intent.restored && reference != 0uL &&
        intent.owner === registration && intent.localReference == reference &&
        expected.op == Operation.RESOLVE && expected == intent.approved &&
        expected.correlation == registration.correlation && registration.current() &&
        intent.current() && !ended.get()

    companion object {
        // Transfer both one-use handles on Main. The existing window checks
        // registration identity, Binder peer and sequence before dispatch.
        fun arm(window: OwnerWindow, intent: IssuedJobIntent, handle: MobileSeriesResolve): Boolean {
            val action = GuardedSeriesResolve(intent, handle)
            var armed = false
            try {
                armed = action.live() && window.arm(action)
                return armed
            } finally {
                if (!armed) action.retire()
            }
        }
    }

    override suspend fun dispatch(
        visit: AndroidAppOwnerVisit,
        incoming: AndroidAppOwnerVisit.IncomingAction,
    ): JobReply {
        if (!used.compareAndSet(false, true) || !live()) return JobReply.Denied
        val fresh = withContext(Dispatchers.Main.immediate) {
            incoming.consumeForReview() && visit.stillCurrent()
        }
        if (!fresh || !live()) return JobReply.Denied
        val c = expected
        val receipt = ByteArray(32) { i -> c.receipt.substring(2*i, 2*i+2).toInt(16).toByte() }
        val page = handle.resolveOnce(reference, c.correlation, c.sequence, c.document,
            c.revision, c.epoch, receipt) ?: return JobReply.Denied
        if (!disclosureCurrent()) return JobReply.AckUnknown
        return JobReply.Page(c.document, c.revision, c.epoch, c.receipt,
            page.result.joinToString("") { "%02x".format(it.toInt() and 255) },
            page.slots.map { Literal(it.id, it.text) })
    }

    override fun disclosureCurrent() = live() && handle.disclosureCurrent() && live()

    override fun retire() {
        if (!ended.compareAndSet(false, true)) return
        try { handle.retireResolve() } finally {
            try { intent.retire() } finally { handle.destroy() }
        }
    }
}
