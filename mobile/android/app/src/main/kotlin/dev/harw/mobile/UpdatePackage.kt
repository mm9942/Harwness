package dev.harw.mobile

import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.security.MessageDigest

private val updateFileName = Regex("[A-Za-z0-9._-]{1,80}\\.apk")
private val updateDigest = Regex("[a-f0-9]{64}")

internal fun UpdateInfo.validPackage(): Boolean {
    val prefix = "$UpdateBase/apk/"
    return versionCode > 0 && size >= 0 && updateDigest.matches(sha256) &&
        apkUrl.startsWith(prefix) && updateFileName.matches(apkUrl.removePrefix(prefix))
}

/**
 * Called under the download lock. Keep a verified APK while the user visits
 * Android's installation settings. Read it again before each installer launch.
 */
internal fun verifiedUpdatePackage(
    directory: File,
    info: UpdateInfo,
    active: () -> Boolean,
    progress: (Float) -> Unit,
    open: () -> InputStream,
): File? {
    if (!active() || !info.validPackage()) return null
    if (!directory.isDirectory && !directory.mkdirs()) return null
    val apk = File(directory, "harw-${info.channel.wire}-${info.versionCode}.apk")
    if (apk.isFile) {
        val matches = (info.size == 0L || apk.length() == info.size) &&
            apk.inputStream().use { verifyUpdateStream(it, null, info, active, progress) }
        if (!active()) return null
        if (matches) return apk
        if (!apk.delete()) return null
    }
    val staging = File.createTempFile("harw-", ".part", directory)
    try {
        val matches = open().use { input ->
            staging.outputStream().use { output ->
                verifyUpdateStream(input, output, info, active, progress)
            }
        }
        if (!matches || !active() || !staging.renameTo(apk)) return null
        directory.listFiles()?.filter { file ->
            file != apk && file.name.startsWith("harw-") && file.extension in setOf("apk", "part")
        }?.forEach { it.delete() }
        return apk
    } finally {
        staging.delete()
    }
}

private fun verifyUpdateStream(
    input: InputStream,
    output: OutputStream?,
    info: UpdateInfo,
    active: () -> Boolean,
    progress: (Float) -> Unit,
): Boolean {
    val digest = MessageDigest.getInstance("SHA-256")
    val buffer = ByteArray(64 * 1024)
    var done = 0L
    while (active()) {
        val read = input.read(buffer)
        if (read < 0) {
            return (info.size == 0L || done == info.size) && digest.digest().toHexString() == info.sha256
        }
        done += read
        if (info.size > 0L && done > info.size) return false
        output?.write(buffer, 0, read)
        digest.update(buffer, 0, read)
        if (info.size > 0L) progress(done.toFloat() / info.size)
    }
    return false
}
