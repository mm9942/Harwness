package dev.harw.mobile

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.compose.ui.text.input.TextFieldValue
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

// Companion Patch A owns ForegroundSpeechCapture, Capture::push and Pending.
// The visit grants one preallocated, volatile capture. current() and push() are bounded,
// thread-safe, never read Compose state and never perform network or model I/O.
internal interface VoiceIngress {
    val serialWorker: Executor
    val personalGrant: PersonalVoiceGrant? get() = null
    fun current(): Boolean
    // Copy exactly validBytes to Capture::push. Return its optional unsigned peak as Int.
    // A gap, failure or refusal MUST throw, not return null (a partial window).
    fun push(offsetFrames: Int, bytes: ByteArray, validBytes: Int): Int?
    // Main entry points, nonblocking. The owner holds the grant, target, draft revision,
    // selected range, lease, expiry and authority to use the existing admission path once.
    fun maySendText(): Boolean
    // Positive host classification only. Unknown, shell, tool, approval and setup intents require review.
    fun approvesPlainText(final: SpeechEvent.Verified): Boolean
    fun submit(frames: Int, intent: SpeechIntent, event: (SpeechEvent) -> Unit)
    fun applyIfCurrent(edit: () -> Boolean): Boolean
    // Recheck the verified result, command/approval restrictions, attachment, recall,
    // model, empty draft and idempotency under the live UIA owner immediately before send.
    fun dispatchOnce(final: SpeechEvent.Verified, receipt: (SpeechReceipt) -> Unit)
    // Synchronously revoke first. Serialize disposal with push. Preserve settlement evidence.
    fun revokeAndClose()
}

internal interface VerifiedSpeechProof
internal enum class SpeechIntent { EDIT, SEND }
internal enum class SpeechReceipt { CONFIRMED, REJECTED, UNCERTAIN }

// Only authenticated, ordered visit events on Main. The owner handles gaps and coalesces
// partial replacements to one pending value, at most 4/s. Verified follows Pending::finish.
internal sealed interface SpeechEvent {
    class Progress(val percent: Int) : SpeechEvent
    class PartialReplace(val text: String) : SpeechEvent
    class Verified(val text: String, val intent: SpeechIntent, val ownerProof: VerifiedSpeechProof) : SpeechEvent
    data object Failed : SpeechEvent
    data object Cancelled : SpeechEvent
}

internal fun speechIntent(requestedSend: Boolean, end: ForegroundSpeechCapture.End): SpeechIntent? =
    when (end) {
        ForegroundSpeechCapture.End.EDIT -> SpeechIntent.EDIT // includes time limit
        ForegroundSpeechCapture.End.SEND -> if (requestedSend) SpeechIntent.SEND else null
        ForegroundSpeechCapture.End.CANCEL, ForegroundSpeechCapture.End.FAILED -> null
    }

internal fun canDirectSpeech(text: String, draftEmpty: Boolean, approved: Boolean): Boolean =
    draftEmpty && approved && validVoiceText(text) && !text.trimStart().startsWith("/")

internal class AndroidVoiceTake(
    context: Context,
    private val source: VoiceIngress,
    private val valid: () -> Boolean,
    private val edit: (TextFieldValue) -> Boolean,
    private val report: (VoiceSignal) -> Unit,
    private val allowSend: () -> Boolean,
    private val accepts: (String) -> Boolean,
    private val personal: PersonalSpeechLink?,
) : VoiceTake, ForegroundSpeechCapture.Sink {
    private val main = Handler(Looper.getMainLooper())
    private val closed = AtomicBoolean(false)
    private val latest = AtomicReference<VoiceSignal.Meter?>(null)
    private val queued = AtomicBoolean(false)
    private val capture = ForegroundSpeechCapture(context, source.serialWorker,
        { !closed.get() && source.current() }, this)
    private var requested: SpeechIntent? = null
    private var ended = false
    private var resolved = false
    private var dispatching = false
    private var announced = false
    private var deadline = 0L
    private val expiry = Runnable { if (!closed.get()) report(VoiceSignal.Expired) }

    // Only the serial capture worker mutates these, end() publishes to Main.
    private var audible = false
    private var copied = 0

    override fun current() = !closed.get() && valid() && source.current()
    override fun allowsDirectSend() = current() && allowSend() && source.maySendText()
    override fun applyDraft(candidate: TextFieldValue) = current() && source.applyIfCurrent { edit(candidate) }

    override fun start() {
        check(current())
        armDeadline(122_000L) // recorder owns the 120 s ceiling
        if (!capture.startFromVisibleGesture()) report(VoiceSignal.Failed)
    }

    private fun armDeadline(ms: Long) {
        main.removeCallbacks(expiry)
        deadline = SystemClock.elapsedRealtime() + ms
        main.postDelayed(expiry, ms)
    }

    private fun live(): Boolean {
        if (closed.get()) return false
        if (SystemClock.elapsedRealtime() >= deadline) { report(VoiceSignal.Expired); return false }
        if (!current()) { report(VoiceSignal.Failed); return false }
        return true
    }

    override fun push(offsetFrames: Int, bytes: ByteArray, validBytes: Int): Boolean {
        if (closed.get() || !source.current() || offsetFrames != copied || validBytes !in 2..640 ||
            validBytes > bytes.size || validBytes % 2 != 0 || copied + validBytes / 2 > 1_920_000) return false
        val peak = source.push(offsetFrames, bytes, validBytes)
        if (!audible) for (i in 0 until validBytes) if (bytes[i].toInt() != 0) { audible = true; break }
        copied += validBytes / 2
        if (peak != null) {
            if (peak !in 0..255) return false
            latest.set(VoiceSignal.Meter(copied / 16L, peak / 255f))
            if (queued.compareAndSet(false, true)) main.post {
                queued.set(false)
                val meter = latest.getAndSet(null)
                if (meter != null && !ended && requested == null && live()) {
                    if (!announced) { announced = true; report(VoiceSignal.Started) }
                    if (!closed.get()) report(meter)
                }
            }
        }
        return !closed.get()
    }

    override fun transcribe() = stop(SpeechIntent.EDIT)
    override fun sendTranscript() = stop(SpeechIntent.SEND)

    private fun stop(intent: SpeechIntent) {
        if (!live() || requested != null || ended) return
        if (intent == SpeechIntent.SEND && !allowsDirectSend()) return report(VoiceSignal.Failed)
        requested = intent
        capture.stop(intent == SpeechIntent.SEND)
    }

    override fun end(result: ForegroundSpeechCapture.End, acceptedFrames: Int) {
        main.post {
            if (ended || !live()) return@post
            ended = true
            val intent = speechIntent(requested == SpeechIntent.SEND, result)
            if (intent == null || acceptedFrames != copied || acceptedFrames !in 1..1_920_000) {
                report(VoiceSignal.Failed)
                return@post
            }
            if (!audible) { report(VoiceSignal.Silent); return@post }
            if (intent == SpeechIntent.EDIT) report(VoiceSignal.EditOnly)
            if (!live()) return@post
            if (intent == SpeechIntent.SEND && !allowsDirectSend()) {
                report(VoiceSignal.Failed)
                return@post
            }
            armDeadline(60_000L) // UI upper bound. Host may expire earlier and never extends a lease.
            try {
                if (personal != null && !personal.arm(intent)) {
                    report(VoiceSignal.Failed)
                    return@post
                }
                source.submit(acceptedFrames, intent) { event -> consume(intent, event) }
            }
            catch (_: RuntimeException) { if (!closed.get()) report(if (dispatching) VoiceSignal.Uncertain else VoiceSignal.Failed) }
        }
    }

    private fun consume(intent: SpeechIntent, event: SpeechEvent) {
        if (resolved || !live()) return
        when (event) {
            is SpeechEvent.Progress -> report(VoiceSignal.Progress(event.percent))
            is SpeechEvent.PartialReplace ->
                if (validVoiceText(event.text)) report(VoiceSignal.Preview(event.text))
                else report(VoiceSignal.Failed)
            SpeechEvent.Cancelled, SpeechEvent.Failed -> report(VoiceSignal.Failed)
            is SpeechEvent.Verified -> {
                resolved = true
                if (event.intent != intent || !validVoiceText(event.text)) return report(VoiceSignal.Failed)
                if (personal != null) {
                    // Patch C owns insertion and calls the existing UIA dispatch inline.
                    // Its local handoff is not a delivery receipt. Never fall through to generic send.
                    val outcome = try {
                        val plain = intent == SpeechIntent.SEND && canDirectSpeech(
                            event.text, allowSend(), allowsDirectSend() && accepts(event.text) &&
                                source.approvesPlainText(event),
                        )
                        personal.finish(event, plain)
                    } catch (_: RuntimeException) {
                        if (intent == SpeechIntent.SEND) SpeechDelivery.UNKNOWN else SpeechDelivery.DROPPED
                    }
                    if (!closed.get()) report(VoiceSignal.PersonalDone(outcome))
                    return
                }
                if (intent == SpeechIntent.EDIT) return report(VoiceSignal.Final(event.text))
                // A prohibited command stays editable. Never parse or run it here.
                if (!canDirectSpeech(event.text, allowSend(), allowsDirectSend() && accepts(event.text) &&
                        source.approvesPlainText(event))) {
                    report(VoiceSignal.EditOnly)
                    if (live()) report(VoiceSignal.Final(event.text))
                    return
                }
                report(VoiceSignal.Dispatch)
                if (!live()) return
                dispatching = true
                try {
                    source.dispatchOnce(event) { receipt ->
                        if (!closed.get()) report(when (receipt) {
                            SpeechReceipt.CONFIRMED -> VoiceSignal.Delivered
                            SpeechReceipt.REJECTED -> VoiceSignal.Failed
                            SpeechReceipt.UNCERTAIN -> VoiceSignal.Uncertain
                        })
                    }
                } catch (_: RuntimeException) { if (!closed.get()) report(VoiceSignal.Uncertain) }
            }
        }
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        main.removeCallbacks(expiry)
        latest.set(null)
        personal?.close()
        try { source.revokeAndClose() } finally { capture.cancel() }
    }
}
