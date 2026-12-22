package dev.harw.mobile

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.database.Cursor
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import androidx.core.content.FileProvider
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.util.UUID

/** The cache root is backup-excluded. The provider's XML exposes only completed files. */
internal object CloudFileHandoff {
    private const val ViewerWindowMillis = 30 * 60_000L
    private const val CacheBudget = 512L * 1024 * 1024
    /** Stays free for everything else when a sealed file is received. */
    private const val SealedSpareSpace = 256L * 1024 * 1024
    private val handler by lazy { Handler(Looper.getMainLooper()) }
    private var root: File? = null
    private val active = mutableSetOf<Reservation>()
    private val granted = mutableMapOf<Uri, Grant>()
    private val cleanup = TransferFileCleanup()

    internal class Reservation(
        val part: File, val ready: File, val size: Long,
        val source: String, val exportId: String, val cancel: () -> Unit, val sealed: Boolean = false,
    )
    @Volatile var authorityEpoch: Long = 0
        private set
    private class Grant(
        val file: File, val source: String, val exportId: String, val mime: String,
        val expires: Long, val ownerCurrent: () -> Boolean, val sealed: Boolean,
    )

    @Synchronized
    fun initialize(context: Context) {
        if (root != null) return
        val dir = File(context.cacheDir, "cloud-file-transfers")
        // After process death there is no live owner or reusable grant.
        if (dir.exists() && !dir.deleteRecursively()) return
        root = dir
    }

    @Synchronized
    fun reserve(context: Context, length: Long, source: String, exportId: String, cancel: () -> Unit): Reservation {
        if (length !in 0..MaxCloudFileSize) throw CloudFileException(CloudFileIssue.TooLarge)
        return open(context, length, source, exportId, cancel, sealed = false) { dir ->
            val reserved = active.filterNot { it.sealed }.sumOf { it.size } +
                granted.values.filterNot { it.sealed }.sumOf { it.file.length() }
            length <= CacheBudget - reserved && length <= dir.usableSpace
        }
    }

    /** For a file from the sealed channel: only the free space limits it, not the small cache budget. */
    @Synchronized
    fun reserveSealed(context: Context, length: Long, source: String, exportId: String, cancel: () -> Unit): Reservation {
        if (length !in 0..MaxSealedFileSize) throw CloudFileException(CloudFileIssue.TooLarge)
        return open(context, length, source, exportId, cancel, sealed = true) { dir ->
            length <= dir.usableSpace - SealedSpareSpace
        }
    }

    /** The active reservation that a [CloudPlace.View] names, or null after it was withdrawn. */
    @Synchronized
    fun sealedPart(id: String): Reservation? = active.firstOrNull { it.sealed && it.ready.name == id }

    /** The caller holds the lock of this object. */
    private fun open(
        context: Context, length: Long, source: String, exportId: String, cancel: () -> Unit,
        sealed: Boolean, fits: (File) -> Boolean,
    ): Reservation {
        initialize(context)
        val now = SystemClock.elapsedRealtime()
        granted.filterValues { it.expires <= now || !it.ownerCurrent() }.keys.toList().forEach { revoke(context, it) }
        if (!cleanup.retry()) throw CloudFileException(CloudFileIssue.Storage)
        val dir = root ?: throw CloudFileException(CloudFileIssue.Storage)
        val completed = File(dir, "completed")
        if (!completed.isDirectory && !completed.mkdirs()) throw CloudFileException(CloudFileIssue.Storage)
        if (active.size >= 2 || granted.size >= 24 || !fits(dir)) throw CloudFileException(CloudFileIssue.Storage)
        val id = UUID.randomUUID().toString()
        val part = File(dir, "$id.part")
        if (!part.createNewFile()) throw IOException()
        return Reservation(part, File(completed, id), length, source, exportId, cancel, sealed).also { active.add(it) }
    }

    @Synchronized
    fun promote(reservation: Reservation) {
        if (!current(reservation)) throw CloudFileException(CloudFileIssue.Revoked)
        check(reservation.part.length() == reservation.size)
        Files.move(reservation.part.toPath(), reservation.ready.toPath(), StandardCopyOption.ATOMIC_MOVE)
    }

    @Synchronized
    fun current(reservation: Reservation) = reservation in active

    @Synchronized
    fun discard(reservation: Reservation) {
        if (active.remove(reservation)) {
            cleanup.discard(reservation.part)
            cleanup.discard(reservation.ready)
        }
    }

    fun view(
        context: Context, reservation: Reservation, name: String, source: String, exportId: String,
        ownerCurrent: () -> Boolean,
    ) {
        if (!ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
        val mime = cloudViewerMime(name) ?: throw CloudFileException(CloudFileIssue.NoViewer)
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.cloudfiles", reservation.ready, name)
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, mime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            clipData = ClipData.newRawUri(name, uri)
        }
        if (intent.resolveActivity(context.packageManager) == null) throw CloudFileException(CloudFileIssue.NoViewer)
        val app = context.applicationContext
        val grant = Grant(reservation.ready, source, exportId, mime, SystemClock.elapsedRealtime() + ViewerWindowMillis, ownerCurrent, reservation.sealed)
        synchronized(this) {
            check(reservation in active && reservation.ready.isFile)
            if (!ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
            granted[uri] = grant
            active.remove(reservation)
        }
        try {
            context.startActivity(Intent.createChooser(intent, context.getString(R.string.cloud_files_open)))
        } catch (_: RuntimeException) {
            revoke(app, uri)
            throw CloudFileException(CloudFileIssue.NoViewer)
        }
        handler.postDelayed({ revoke(app, uri) }, ViewerWindowMillis)
    }

    @Synchronized
    private fun revoke(context: Context, uri: Uri) {
        val grant = granted.remove(uri) ?: return
        try {
            context.revokeUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        } catch (_: SecurityException) {
            // The registry and backing file also enforce withdrawal when Android already removed the grant.
        } finally {
            cleanup.discard(grant.file)
        }
    }

    @Synchronized
    fun withdrawAll(context: Context) {
        authorityEpoch++
        invalidate(context) { _, _ -> true }
    }

    fun withdraw(context: Context, source: String) =
        invalidate(context) { id, _ -> id == source }

    fun retain(context: Context, source: String, authorized: Set<String>) =
        invalidate(context) { id, export -> id == source && export !in authorized }

    @Synchronized
    private fun invalidate(context: Context, affected: (String, String) -> Boolean) {
        active.filter { affected(it.source, it.exportId) }.forEach {
            try { it.cancel() } catch (_: IllegalStateException) {
                // Another window may already have closed the native stream.
            } finally { discard(it) }
        }
        granted.filterValues { affected(it.source, it.exportId) }.keys.toList().forEach { revoke(context, it) }
    }

    /** Every provider open checks authority, including after an account switch while a viewer is visible. */
    @Synchronized
    fun checkRead(context: Context, uri: Uri): String {
        val grant = granted[uri] ?: throw FileNotFoundException()
        if (SystemClock.elapsedRealtime() >= grant.expires || !grant.ownerCurrent()) {
            revoke(context, uri)
            throw FileNotFoundException()
        }
        return grant.mime
    }
}

class CloudFileProvider : FileProvider() {
    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") throw FileNotFoundException()
        CloudFileHandoff.checkRead(requireNotNull(context), uri)
        return super.openFile(uri, mode) ?: throw FileNotFoundException()
    }

    override fun getType(uri: Uri): String = CloudFileHandoff.checkRead(requireNotNull(context), uri)

    override fun query(
        uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?,
    ): Cursor {
        CloudFileHandoff.checkRead(requireNotNull(context), uri)
        return super.query(uri, projection, selection, selectionArgs, sortOrder)
    }

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int =
        throw UnsupportedOperationException()
}
