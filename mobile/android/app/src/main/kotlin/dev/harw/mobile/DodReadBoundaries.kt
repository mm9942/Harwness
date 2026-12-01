package dev.harw.mobile

/** An in-flight read owns one exact foreground visit and page. */
internal class DodReadFence<S : Any>(private val source: S?) {
    fun accepts(active: DodReadFence<S>, currentSource: S?, currentRoute: Boolean): Boolean =
        active === this && currentRoute && source != null && source == currentSource
}

internal data class DodHistoryCursor(val instance: String, val sequence: ULong)

internal fun dodHistoryContinuation(
    after: DodHistoryCursor?, next: DodHistoryCursor?, more: Boolean, rows: Int,
): DodHistoryCursor? = next?.takeIf {
    more && rows in 1..64 && it.sequence > 0uL &&
        (after == null || it.instance != after.instance || it.sequence > after.sequence)
}

internal data class DodPendingRecord<S, T, R>(val source: S, val recipient: String, val requestId: String, val ticket: T, val request: R)

internal fun <S, T, R> dodPendingFor(records: List<DodPendingRecord<S, T, R>>, source: S, recipient: String) =
    records.filter { it.source == source && it.recipient == recipient }

internal fun <S, T, R> dodAnswerAdmissible(
    records: List<DodPendingRecord<S, T, R>>, source: S, recipient: String, ticket: T, requestId: String,
): Boolean = dodPendingFor(records, source, recipient).none { it.ticket == ticket || it.requestId == requestId }
