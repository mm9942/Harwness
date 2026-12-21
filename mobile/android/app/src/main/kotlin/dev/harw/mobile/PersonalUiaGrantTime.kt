package dev.harw.mobile

/** The only clock shared by the check and its expiration is the server's.
 * Account for the whole round trip, including sleep, using local elapsed time. */
internal fun remainingPersonalUiaGrant(started: Long, validFor: ULong, now: Long): Long {
    if (started < 0 || now < started) return 0L
    val millis = validFor.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()
    return (millis - (now - started)).coerceAtLeast(0L)
}
