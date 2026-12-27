package dev.harw.mobile

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.SystemClock
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException

/** One visible gesture, one foreground visit. The owner supplies a serial off-main lane. */
internal class ForegroundSpeechCapture(
    context: Context,
    private val worker: Executor,
    private val current: () -> Boolean,
    private val sink: Sink,
) {
    enum class End { EDIT, SEND, CANCEL, FAILED }
    interface Sink {
        // Copy synchronously to a preallocated private buffer. Never retain this array.
        fun push(offsetFrames: Int, bytes: ByteArray, validBytes: Int): Boolean
        // Discard on failure, cancellation, stale visit, or an empty recording.
        fun end(result: End, acceptedFrames: Int)
    }

    private val app = context.applicationContext
    private val gate = Any()
    private var started = false
    private var closed = false
    @Volatile private var request: End? = null

    private fun allowed(): Boolean = try {
        current() && app.checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
    } catch (_: RuntimeException) { false }

    fun startFromVisibleGesture(): Boolean {
        val start = SystemClock.elapsedRealtime()
        synchronized(gate) {
            if (started || closed || request != null || !allowed()) return false
            started = true
        }
        return try {
            worker.execute { capture(start) }
            true
        } catch (_: RejectedExecutionException) {
            synchronized(gate) { closed = true }
            false
        }
    }

    fun stop(send: Boolean) = synchronized(gate) {
        if (started && !closed && request == null) request = if (send) End.SEND else End.EDIT
    }

    // Also invalidate the destination at the owner, including after this capture ended.
    fun cancel() = synchronized(gate) {
        if (!closed) request = End.CANCEL
    }

    private fun capture(start: Long) {
        val samples = ShortArray(320)
        val bytes = ByteArray(640)
        var record: AudioRecord? = null
        var frames = 0
        var end = End.FAILED
        try {
            if (request != null || !allowed() || SystemClock.elapsedRealtime() - start > 1000) return
            val channel = AudioFormat.CHANNEL_IN_MONO
            val format = AudioFormat.ENCODING_PCM_16BIT
            val min = AudioRecord.getMinBufferSize(16_000, channel, format)
            if (min !in 1..131072) return
            val mic = AudioRecord(MediaRecorder.AudioSource.VOICE_RECOGNITION,
                16_000, channel, format, maxOf(1280, min))
            record = mic
            if (mic.state != AudioRecord.STATE_INITIALIZED || mic.sampleRate != 16_000 ||
                mic.channelCount != 1 || mic.audioFormat != format) return
            synchronized(gate) {
                if (request != null || !allowed() || SystemClock.elapsedRealtime() - start > 1000) return
                mic.startRecording()
            }
            if (mic.recordingState != AudioRecord.RECORDSTATE_RECORDING) return
            while (true) {
                if (!allowed()) { end = End.CANCEL; return }
                if (frames >= 1_920_000 || SystemClock.elapsedRealtime() - start >= 120_000L) {
                    end = End.EDIT
                    return
                }
                val action = request
                if (action != null) { end = action; return }
                val n = mic.read(samples, 0, minOf(320, 1_920_000 - frames), AudioRecord.READ_NON_BLOCKING)
                if (n < 0) return
                if (n == 0) { Thread.sleep(8); continue }
                synchronized(gate) {
                    if (request != null) return@synchronized
                    if (!allowed()) { end = End.CANCEL; return }
                    if (SystemClock.elapsedRealtime() - start >= 120_000L) { end = End.EDIT; return }
                    for (i in 0 until n) {
                        val value = samples[i].toInt()
                        bytes[2 * i] = value.toByte()
                        bytes[2 * i + 1] = (value shr 8).toByte()
                    }
                    val accepted = try { sink.push(frames, bytes, n * 2) }
                        finally { bytes.fill(0); samples.fill(0) }
                    if (!accepted) return
                    frames += n
                }
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            end = End.CANCEL
        } catch (_: SecurityException) {
            end = End.CANCEL
        } catch (_: RuntimeException) {
            end = End.FAILED
        } finally {
            bytes.fill(0)
            samples.fill(0)
            try {
                record?.let { mic ->
                    try {
                        if (mic.recordingState == AudioRecord.RECORDSTATE_RECORDING) mic.stop()
                    } finally { mic.release() }
                }
            } catch (_: RuntimeException) { end = End.FAILED }
            val outcome = synchronized(gate) {
                closed = true
                when {
                    request == End.CANCEL || !allowed() -> End.CANCEL
                    frames == 0 -> End.FAILED
                    else -> end
                }
            }
            sink.end(outcome, frames)
        }
    }
}
