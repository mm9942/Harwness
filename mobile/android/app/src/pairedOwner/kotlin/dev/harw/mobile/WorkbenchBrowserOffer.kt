package dev.harw.mobile

import android.os.Looper
import androidx.lifecycle.LifecycleOwner
import dev.harw.paired.Operation
import dev.harw.paired.isPin
import java.io.Closeable
import java.util.concurrent.atomic.AtomicBoolean

// Created by the authenticated Workbench owner from the same approved
// PageProjection used for native job issuance. routeCommitment binds the
// explicit translation resolution, including when the user selects a UIA.
// It never comes from an action parcel or a default selected by this bridge.
internal data class ReviewedBrowserProjection(
    val document: ULong,
    val revision: ULong,
    val routeCommitment: String,
)

internal interface ReviewedBrowserRegistration : ReviewedRegistration {
    val projection: ReviewedBrowserProjection
}

// The registration channel must already authenticate the destination
// installation and match this descriptor to its own reviewed capture.
// This is an in-process handoff. It adds no Binder method or exported Intent.
internal data class BrowserOfferDescriptor(
    val correlation: String,
    val projection: ReviewedBrowserProjection,
)

internal fun interface ReviewedBrowserDelivery {
    fun deliver(caller: InstalledAppPin, offer: BrowserOfferDescriptor): Boolean
}

/**
 * First-issue page offer only. Restored status uses the separate recovery
 * path. OPEN is admission through ReviewedRegistration.attach; subsequent
 * actions require a distinct, current IssuedJobIntent from owner review.
 */
internal class WorkbenchBrowserOffer private constructor(
    private val registration: ReviewedBrowserRegistration,
    private val descriptor: BrowserOfferDescriptor,
    private val window: OwnerWindow,
) : Closeable {
    private val closed = AtomicBoolean()

    companion object {
        // The caller transfers the registration to this offer only after
        // OwnerWindow accepts it. On failed delivery, retire the whole visit.
        fun publish(
            app: HarwApplication,
            ownerUi: LifecycleOwner,
            registration: ReviewedBrowserRegistration,
            delivery: ReviewedBrowserDelivery?,
        ): WorkbenchBrowserOffer? {
            check(Looper.myLooper() == Looper.getMainLooper())
            if (delivery == null) return null
            val projection = registration.projection
            if (projection.document == 0uL || projection.revision == 0uL ||
                !projection.routeCommitment.isPin()) return null
            val descriptor = BrowserOfferDescriptor(registration.correlation, projection)
            val window = OwnerWindow.offer(app, ownerUi, registration) ?: return null
            val offer = WorkbenchBrowserOffer(registration, descriptor, window)
            var accepted = false
            try {
                if (!offer.current() || !delivery.deliver(registration.caller, descriptor) ||
                    !offer.current()) return null
                accepted = true
                return offer
            } finally {
                if (!accepted) offer.close()
            }
        }
    }

    fun current(): Boolean =
        !closed.get() && OwnerWindow.current() === window && registration.current() &&
            registration.correlation == descriptor.correlation &&
            registration.projection == descriptor.projection && !closed.get()

    // The Workbench owner must independently issue the action and its
    // native ref before calling this. The client proof may be released only
    // after this returns true. A rejected action is retired here.
    fun arm(intent: IssuedJobIntent): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        val action = PairedJobAction(intent)
        var armed = false
        try {
            val call = action.expected
            if (action.registration !== registration || intent.restored ||
                intent.localReference == 0uL || !intent.current() || !current() ||
                call.correlation != descriptor.correlation) return false
            when (call.op) {
                Operation.OPEN, Operation.CLOSE -> return false
                Operation.RESOLVE -> if (call.document != descriptor.projection.document ||
                    call.revision != descriptor.projection.revision) return false
                Operation.SUBMIT, Operation.STATUS, Operation.RESULT, Operation.PAUSE,
                Operation.RESUME, Operation.CANCEL -> Unit
            }
            armed = window.arm(action)
            if (armed && !current()) {
                close()
                return false
            }
            return armed
        } finally {
            if (!armed) action.retire()
        }
    }

    override fun close() {
        if (closed.compareAndSet(false, true)) window.close()
    }
}
