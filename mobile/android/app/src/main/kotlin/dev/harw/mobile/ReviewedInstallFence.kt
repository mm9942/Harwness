package dev.harw.mobile

import java.util.concurrent.atomic.AtomicBoolean

/** OS observation only, not enrollment, a key or permission. */
internal data class InstalledAppObservation(
    val uid: Int,
    val packageName: String,
    val signer: String,
    val installedAt: Long,
    val updatedAt: Long,
)

/** An offered foreground window cannot transfer to a replacement installation. */
internal class ReviewedInstallFence(private val expected: InstalledAppObservation) {
    private val retired = AtomicBoolean()

    fun accepts(observed: InstalledAppObservation?): Boolean {
        if (retired.get()) return false
        if (observed != expected) retire()
        return !retired.get()
    }

    fun retire() { retired.set(true) }
}
