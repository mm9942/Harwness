package dev.harw.mobile

internal data class DodQuestionFrame(
    val epoch: String,
    val current: Boolean,
    val pending: UInt,
    val revisions: Set<ULong>,
)
internal data class DodQuestionUpdate(val post: Boolean, val cancel: Boolean)

/** One instance per authenticated connection scope. Open questions, unlike
 * historical findings, must be visible on first attach and after reconnect.
 * No disk state or unverified authority is retained by this tracker.
 */
internal class DodQuestionTracker {
    private var last: DodQuestionFrame? = null

    fun update(frame: DodQuestionFrame?): DodQuestionUpdate {
        val prior = last
        if (frame == null || !frame.current || frame.pending == 0u || frame.revisions.isEmpty()) {
            last = null
            return DodQuestionUpdate(post = false, cancel = prior != null)
        }
        val fresh = prior == null || prior.epoch != frame.epoch ||
            frame.pending > prior.pending || frame.revisions.any { it !in prior.revisions }
        last = frame
        return DodQuestionUpdate(post = fresh, cancel = false)
    }

    /** Do not remember delivery if the OS denied it or posting failed. */
    fun invalidateDelivery() { last = null }
}
