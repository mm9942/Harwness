package dev.harw.mobile

internal data class DodJournalPosition(val epoch: String, val sequence: ULong)
internal data class DodJournalEvent(
    val sequence: ULong, val starved: Boolean, val sourceGap: Boolean = false, val questionOpened: Boolean = false,
)
internal data class DodJournalFrame(
    val epoch: String,
    val current: Boolean,
    val head: ULong,
    val next: ULong,
    val gap: Boolean,
    val more: Boolean,
    val events: List<DodJournalEvent>,
)
internal enum class DodJournalNotice { Starved, Gap, SourceGap }
internal data class DodJournalUpdate(
    val notices: Set<DodJournalNotice> = emptySet(), val more: Boolean = false, val questionOpened: Boolean = false,
)

/** Scoped replay of the persistent dispatcher journal.
 * Advance only on a continuous, current page; reset explicitly on loss.
 * The initial snapshot does not replay historical alerts.
 */
internal class DodJournalTracker(resume: DodJournalPosition? = null) {
    var cursor: DodJournalPosition? = resume
        private set

    fun update(frame: DodJournalFrame?): DodJournalUpdate {
        if (frame == null || !frame.current) return DodJournalUpdate()
        val previous = cursor
        if (previous == null) {
            cursor = DodJournalPosition(frame.epoch, frame.head)
            return DodJournalUpdate()
        }
        fun reset(): DodJournalUpdate {
            cursor = DodJournalPosition(frame.epoch, frame.head)
            return DodJournalUpdate(setOf(DodJournalNotice.Gap))
        }
        if (frame.epoch != previous.epoch || frame.gap || frame.head < previous.sequence ||
            frame.next < previous.sequence || frame.next > frame.head ||
            frame.more != (frame.next < frame.head)) return reset()
        var expected = previous.sequence
        for (row in frame.events) {
            if (expected == ULong.MAX_VALUE || row.sequence != expected + 1uL) return reset()
            expected = row.sequence
        }
        if (expected != frame.next || (frame.more && frame.events.isEmpty())) return reset()
        cursor = DodJournalPosition(frame.epoch, frame.next)
        return DodJournalUpdate(
            buildSet {
                if (frame.events.any { it.starved }) add(DodJournalNotice.Starved)
                if (frame.events.any { it.sourceGap }) add(DodJournalNotice.SourceGap)
            },
            frame.more,
            frame.events.any { it.questionOpened },
        )
    }
}
