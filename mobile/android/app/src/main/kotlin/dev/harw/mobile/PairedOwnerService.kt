package dev.harw.mobile

import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.IBinder
import android.os.Looper
import android.os.Parcel
import android.os.SystemClock
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.LifecycleOwner
import dev.harw.paired.JobCall
import dev.harw.paired.JobReply
import dev.harw.paired.Operation
import dev.harw.paired.OwnerWire
import dev.harw.paired.isPin
import java.io.Closeable
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout

// In-process only. Owned by the foreground review UI and backed by the
// authenticated enrollment owner. No IPC can offer a window or arm an action.
internal interface ReviewedRegistration {
    val caller: InstalledAppPin
    val correlation: String
    val scope: OverviewVisit
    // Nonblocking checks against live owner state. Recheck all pins on every call.
    fun current(): Boolean
    // Called after MobileCore pins the actual link. The owner, not the caller,
    // must install the independently reviewed registration on this exact visit.
    suspend fun attach(visit: AndroidAppOwnerVisit): Boolean
    // Must retire the native authorization synchronously even on Binder death.
    fun revoke()
}

internal interface ReviewedAction {
    val registration: ReviewedRegistration
    val expected: JobCall
    // Invalidates the one-use native intent, never an invitation to retry.
    fun retire()
    suspend fun dispatch(visit: AndroidAppOwnerVisit, incoming: AndroidAppOwnerVisit.IncomingAction): JobReply
    fun disclosureCurrent(): Boolean
}

internal class OwnerWindow private constructor(
    private val app: HarwApplication,
    private val ui: LifecycleOwner,
    private val registration: ReviewedRegistration,
    private val installFence: ReviewedInstallFence,
) : LifecycleEventObserver, Closeable {
    private val caller = registration.caller
    private val correlation = registration.correlation
    private val scope = registration.scope
    private val ended = AtomicBoolean()
    private val inUse = AtomicBoolean()
    @Volatile private var consumed = 0L
    private val visit = AtomicReference<AndroidAppOwnerVisit?>()
    private val peer = AtomicReference<IBinder?>()
    private val death = IBinder.DeathRecipient { close() }
    private class Pending(val action: ReviewedAction, val at: Long = SystemClock.elapsedRealtime())
    private val pending = AtomicReference<Pending?>()
    private val started = SystemClock.elapsedRealtime()

    companion object {
        private val offered = AtomicReference<OwnerWindow?>()
        private val series = kotlinx.coroutines.flow.MutableStateFlow<SeriesQuestion?>(null)
        val seriesQuestion: kotlinx.coroutines.flow.StateFlow<SeriesQuestion?> get() = series

        // Called only after an authenticated installation review. No default
        // implementation. There is at most one foreground owner visit.
        fun offer(app: HarwApplication, ui: LifecycleOwner, registration: ReviewedRegistration): OwnerWindow? {
            check(Looper.myLooper() == Looper.getMainLooper())
            if (!registration.correlation.isPin() || !registration.current() ||
                ui.lifecycle.currentState != Lifecycle.State.RESUMED ||
                app.existingConnection?.state?.value?.appOwnerScope() != registration.scope) return null
            val observation = IncomingApp.observeReviewedInstall(app, registration.caller) ?: return null
            val window = OwnerWindow(app, ui, registration, ReviewedInstallFence(observation))
            if (!offered.compareAndSet(null, window)) return null
            ui.lifecycle.addObserver(window)
            if (!window.live()) {
                window.close()
                return null
            }
            return window
        }

        internal fun current() = offered.get()
    }

    internal fun presentTo(activity: MainActivity) = ui === activity && !ended.get()

    internal class SeriesQuestion(
        val owner: OwnerWindow,
        private val pin: AndroidAppOwnerVisit,
        val message: String,
    ) {
        suspend fun answer(permit: Boolean) {
            if (!series.compareAndSet(this, null)) return
            val live = permit && owner.live() && owner.visit.get() === pin &&
                owner.peer.get()?.isBinderAlive == true
            if (pin.answerSeries(live) && !owner.live()) pin.answerSeries(false)
        }
    }

    // Scheduling the prompt never suspends a Binder request for user input.
    private fun offerSeries(pin: AndroidAppOwnerVisit) {
        if (!live() || visit.get() !== pin || peer.get()?.isBinderAlive != true) return
        val message = pin.seriesPrompt() ?: return
        val question = SeriesQuestion(this, pin, message)
        if (series.compareAndSet(null, question) && !live()) series.compareAndSet(question, null)
    }

    private fun live(): Boolean = !ended.get() && offered.get() === this &&
        registration.caller == caller && registration.correlation == correlation &&
        registration.scope == scope && registration.current() &&
        installFence.accepts(IncomingApp.observeReviewedInstall(app, caller)) &&
        app.existingConnection?.state?.value?.appOwnerScope() == scope && !ended.get()

    // One independent native decision for each operation. Even reads consume
    // a review. The correlation and caller's ephemeral token are not grants.
    fun arm(action: ReviewedAction): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        val proposal = Pending(action)
        if (registration !== action.registration || !live() || visit.get() == null || peer.get()?.isBinderAlive != true ||
            action.expected.correlation != correlation || action.expected.sequence <= consumed.toULong() ||
            action.expected.op in setOf(Operation.OPEN, Operation.CLOSE) ||
            !pending.compareAndSet(null, proposal)) return false
        if (!live()) {
            if (pending.compareAndSet(proposal, null)) action.retire()
            return false
        }
        return true
    }

    override fun onStateChanged(source: LifecycleOwner, event: Lifecycle.Event) {
        if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_DESTROY) close()
    }

    override fun close() {
        if (!ended.compareAndSet(false, true)) return
        installFence.retire()
        offered.compareAndSet(this, null)
        series.value?.takeIf { it.owner === this }?.let { series.compareAndSet(it, null) }
        try {
            registration.revoke()
        } finally {
            val token = peer.getAndSet(null)
            try { token?.unlinkToDeath(death, 0) } catch (_: Exception) { }
            val old = visit.getAndSet(null)
            android.os.Handler(Looper.getMainLooper()).post {
                ui.lifecycle.removeObserver(this)
                old?.close()
            }
            pending.getAndSet(null)?.action?.retire()
        }
    }

    // Called on a synchronous Binder stack. Always capture before posting
    // to Main. No waiting for a user decision inside onTransact.
    fun invoke(token: IBinder, call: JobCall): JobReply {
        if (call.correlation != correlation || token is Binder || !token.isBinderAlive)
            return JobReply.Denied
        val os = IncomingApp.capture(app, caller) ?: return JobReply.Denied
        if (!inUse.compareAndSet(false, true)) return JobReply.Denied
        try {
            if (!installFence.accepts(os.observation) || !live()) {
                close()
                return JobReply.Denied
            }
            if (call.op == Operation.OPEN) {
                if (SystemClock.elapsedRealtime() - started !in 0L until 30_000L ||
                    !peer.compareAndSet(null, token)) return JobReply.Denied
                try {
                    token.linkToDeath(death, 0)
                    val acquired = runBlocking {
                        withTimeout(5000L) {
                            withContext(Dispatchers.Main.immediate) {
                                val pin = AndroidAppOwnerVisit.open(app, ui.lifecycle, os, scope)
                                    ?: return@withContext false
                                if (!visit.compareAndSet(null, pin) || !live() || !token.isBinderAlive) {
                                    pin.close()
                                    return@withContext false
                                }
                                registration.attach(pin) && pin.stillCurrent()
                            }
                        }
                    }
                    if (acquired && live() && token.isBinderAlive && os.unchanged(app)) {
                        visit.get()?.let { current ->
                            android.os.Handler(Looper.getMainLooper()).post { offerSeries(current) }
                        }
                        return JobReply.Opened
                    }
                    close()
                    return JobReply.Denied
                } catch (_: Exception) {
                    close()
                    return JobReply.Unavailable
                }
            }
            if (peer.get() !== token || call.sequence <= consumed.toULong()) return JobReply.Denied
            val pin = visit.get() ?: return JobReply.Denied
            val incoming = pin.incomingAction() ?: return JobReply.Denied
            if (call.op == Operation.CLOSE) {
                close()
                return JobReply.Closed
            }
            val intent = pending.get() ?: return JobReply.Denied
            if (intent.action.registration !== registration || intent.action.expected != call ||
                !pending.compareAndSet(intent, null)) return JobReply.Denied
            consumed = call.sequence.toLong()
            try {
                if (SystemClock.elapsedRealtime() - intent.at !in 0L until 30_000L)
                    return JobReply.Stale
                val value = runBlocking {
                    withTimeout(30_000L) {
                        if (!live() || !token.isBinderAlive) return@withTimeout JobReply.Denied
                        val result = intent.action.dispatch(pin, incoming)
                        if (!withContext(Dispatchers.Main.immediate) { pin.stillCurrent() })
                            return@withTimeout JobReply.AckUnknown
                        result
                    }
                }
                if (!live() || !token.isBinderAlive || peer.get() !== token ||
                    !os.unchanged(app) || !intent.action.disclosureCurrent()) return JobReply.AckUnknown
                return value
            } finally {
                intent.action.retire()
            }
        } finally {
            inUse.set(false)
        }
    }
}

class PairedOwnerService : Service() {
    private val opened = AtomicReference<OwnerWindow?>()
    private val endpoint = object : Binder() {
        init { attachInterface(null, OwnerWire.NAME) }
        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code == IBinder.INTERFACE_TRANSACTION) return super.onTransact(code, data, reply, flags)
            if (code != OwnerWire.TRANSACTION || reply == null || (flags and IBinder.FLAG_ONEWAY) != 0 ||
                Looper.myLooper() == Looper.getMainLooper()) return false
            val (token, call) = try { OwnerWire.receive(data) } catch (_: Exception) { return false }
            val window = OwnerWindow.current()
            val result = try { window?.invoke(token, call) ?: JobReply.Denied }
                catch (_: Exception) { JobReply.AckUnknown }
            if (result === JobReply.Opened) opened.set(window)
            if (result === JobReply.Closed) opened.compareAndSet(window, null)
            OwnerWire.write(reply, call, result)
            return true
        }
    }
    override fun onBind(intent: Intent): IBinder? =
        if (intent.component?.className == PairedOwnerService::class.java.name) endpoint else null

    override fun onUnbind(intent: Intent): Boolean {
        opened.getAndSet(null)?.close()
        return false
    }

    override fun onDestroy() {
        opened.getAndSet(null)?.close()
        super.onDestroy()
    }
}
