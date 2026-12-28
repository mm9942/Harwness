package dev.harw.mobile

import androidx.lifecycle.LifecycleOwner
import java.util.concurrent.atomic.AtomicBoolean
import uniffi.harw_mobile_ffi.MobileJobRegistration

/** In-process installer handoff. No parcel, Intent or screen can construct
 * a native registration from a reference or a user-supplied decision. */
internal class PairedJobRegistration private constructor(
    private val handle: MobileJobRegistration,
    override val caller: InstalledAppPin,
    override val correlation: String,
    override val scope: OverviewVisit,
) : ReviewedRegistration {
    private val attempted = AtomicBoolean()
    private val ended = AtomicBoolean()

    override fun current(): Boolean = !ended.get() && handle.registrationCurrent() && !ended.get()

    override suspend fun attach(visit: AndroidAppOwnerVisit): Boolean {
        var attached = false
        try {
            attached = attempted.compareAndSet(false, true) && current() &&
                visit.attachJob(scope, handle) && current()
            return attached
        } finally {
            if (!attached) revoke()
        }
    }

    override fun revoke() {
        if (ended.compareAndSet(false, true)) handle.revokeRegistration()
    }

    companion object {
        /** The installer transfers one handle. Failed offers retire it too. */
        fun offer(
            app: HarwApplication,
            ui: LifecycleOwner,
            scope: OverviewVisit,
            handle: MobileJobRegistration,
        ): Pair<OwnerWindow, PairedJobRegistration>? {
            var transferred = false
            try {
                val approved = handle.reviewedCaller() ?: return null
                val registration = PairedJobRegistration(
                    handle,
                    InstalledAppPin(approved.packageName, approved.signerHex),
                    approved.correlation,
                    scope,
                )
                val window = OwnerWindow.offer(app, ui, registration) ?: return null
                transferred = true
                // A later reviewed action must use this exact registration.
                return window to registration
            } finally {
                if (!transferred) handle.revokeRegistration()
            }
        }
    }
}
