package dev.harw.mobile

import android.content.Context
import android.content.pm.PackageManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import java.io.File
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.StandardOpenOption.CREATE
import java.nio.file.StandardOpenOption.WRITE
import java.security.KeyStore
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

/** Internal OS storage for the protected native enrollment owner, not a Binder service. */
internal class AndroidEnrollmentWrappingDisk(context: Context) : EnrollmentWrappingDisk {
    private val app = context.applicationContext
    private val directory = File(app.noBackupFilesDir, "companion-enrollment-wrapping-v1")
    private fun alias(binding: EnrollmentWrappingBinding) = "dev.harw.mobile.companion-enrollment-wrap.v1.${binding.hex}"
    private fun path(binding: EnrollmentWrappingBinding) = File(directory, "${binding.hex}.aes")
    private fun keystore() = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    // Explicit no-follow checks in the app-private, no-backup directory. An
    // interrupted AtomicFile write is broken custody, not an absent record.
    private fun verifyDirectory() {
        val dir = directory.toPath()
        require(Files.notExists(dir, NOFOLLOW_LINKS) || Files.isDirectory(dir, NOFOLLOW_LINKS))
    }

    override fun state(binding: EnrollmentWrappingBinding): EnrollmentWrappingState {
        verifyDirectory()
        val file = path(binding)
        val base = file.toPath()
        val pending = listOf(File(file.path + ".new"), File(file.path + ".bak"))
        if (pending.any { !Files.notExists(it.toPath(), NOFOLLOW_LINKS) }) return EnrollmentWrappingState.Broken
        val keyPresent = keystore().containsAlias(alias(binding))
        if (Files.notExists(base, NOFOLLOW_LINKS)) {
            return if (keyPresent) EnrollmentWrappingState.Broken else EnrollmentWrappingState.Absent
        }
        return if (keyPresent && Files.isRegularFile(base, NOFOLLOW_LINKS) && Files.size(base) == EnrollmentWrappingEnvelope.RecordBytes.toLong()) {
            EnrollmentWrappingState.Ready
        } else EnrollmentWrappingState.Broken
    }

    override fun create(binding: EnrollmentWrappingBinding, seed: ByteArray) {
        verifyDirectory()
        if (directory.mkdir()) syncDirectory(requireNotNull(directory.parentFile))
        check(Files.isDirectory(directory.toPath(), NOFOLLOW_LINKS))
        // Serialize the actual absent->created transition even if a future app
        // version uses multiple processes. The lock file is never a credential.
        val lockPath = File(directory, "${binding.hex}.lock").toPath()
        FileChannel.open(lockPath, CREATE, WRITE, NOFOLLOW_LINKS).use { channel ->
            val lock = checkNotNull(channel.tryLock()) { "Enrollment wrapping state busy" }
            lock.use {
                check(state(binding) == EnrollmentWrappingState.Absent)
                val key = generate(binding)
                val blob = EnrollmentWrappingEnvelope.seal(key, binding, seed)
                val file = AtomicFile(path(binding))
                val output = file.startWrite()
                try {
                    output.write(blob)
                    output.fd.sync()
                    file.finishWrite(output)
                } catch (error: Exception) {
                    file.failWrite(output)
                    throw error
                }
                syncDirectory(directory)
                check(state(binding) == EnrollmentWrappingState.Ready)
            }
        }
    }

    override fun open(binding: EnrollmentWrappingBinding): ByteArray {
        check(state(binding) == EnrollmentWrappingState.Ready)
        val key = keystore().getKey(alias(binding), null) as? SecretKey ?: error("Enrollment wrapping key unavailable")
        // A read cannot restore backup sidecars or rewrite the immutable record.
        val blob = Files.newInputStream(path(binding).toPath(), NOFOLLOW_LINKS).use { stream ->
            val bytes = ByteArray(EnrollmentWrappingEnvelope.RecordBytes + 1)
            var size = 0
            while (size < bytes.size) {
                val count = stream.read(bytes, size, bytes.size - size)
                if (count < 0) break
                size += count
            }
            check(size == EnrollmentWrappingEnvelope.RecordBytes)
            bytes.copyOf(size)
        }
        return EnrollmentWrappingEnvelope.open(key, binding, blob)
    }

    private fun generate(binding: EnrollmentWrappingBinding): SecretKey {
        val name = alias(binding)
        check(!keystore().containsAlias(name))
        fun key(strongBox: Boolean): SecretKey {
            val spec = KeyGenParameterSpec.Builder(name, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setRandomizedEncryptionRequired(true)
                .setIsStrongBoxBacked(strongBox)
                .build()
            return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply { init(spec) }.generateKey()
        }
        if (app.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)) {
            try { return key(true) } catch (_: StrongBoxUnavailableException) {
                // Never overwrite a partially created role if StrongBox failed.
                check(!keystore().containsAlias(name))
            }
        }
        return key(false)
    }

    private fun syncDirectory(directory: File) {
        val fd = Os.open(directory.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC, 0)
        try {
            check(OsConstants.S_ISDIR(Os.fstat(fd).st_mode))
            Os.fsync(fd)
        } finally { Os.close(fd) }
    }
}
