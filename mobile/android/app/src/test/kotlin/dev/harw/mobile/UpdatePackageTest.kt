package dev.harw.mobile

import java.io.IOException
import java.nio.file.Files
import java.security.MessageDigest
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class UpdatePackageTest {
    @get:Rule val folder = TemporaryFolder()

    private val bytes = ByteArray(96 * 1024) { (it % 127).toByte() }
    private val offer = UpdateInfo(
        75, "0.4.20-beta.14", "", "$UpdateBase/apk/harw-beta-75.apk",
        MessageDigest.getInstance("SHA-256").digest(bytes).toHexString(), bytes.size.toLong(),
        AppReleaseChannel.Beta,
    )

    @Test
    fun installerPermissionRoundTripRechecksBytesWithoutAnotherDownload() {
        val dir = folder.newFolder()
        val progress = mutableListOf<Float>()
        val first = checkNotNull(verifiedUpdatePackage(dir, offer, { true }, { progress.add(it) }, installed = 74) {
            bytes.inputStream()
        })
        assertArrayEquals(bytes, first.readBytes())
        assertEquals(1f, progress.last())
        val second = verifiedUpdatePackage(dir, offer, { true }, {}, installed = 74) { error("unexpected second download") }
        assertEquals(first, second)
        first.writeBytes(bytes.copyOf().apply { set(0, 9) })
        var downloads = 0
        val repaired = verifiedUpdatePackage(dir, offer, { true }, {}, installed = 74) {
            downloads++
            bytes.inputStream()
        }
        assertEquals(1, downloads)
        assertArrayEquals(bytes, checkNotNull(repaired).readBytes())
    }

    @Test
    fun cleansObsoletePackagesBeforeDownloadingWithoutErasingTheActiveCandidate() {
        val dir = folder.newFolder()
        val old = listOf("harw-74.apk", "harw-beta-73.apk", "harw-stable-61.apk", "harw-1234.part")
        old.forEach { dir.resolve(it).writeBytes(bytes) }
        val other = dir.resolve("unrelated.apk").apply { writeBytes(bytes) }
        val candidate = verifiedUpdatePackage(dir, offer, { true }, {}, installed = 74) {
            assertTrue(old.none { dir.resolve(it).exists() })
            assertTrue(other.exists())
            bytes.inputStream()
        }
        assertTrue(checkNotNull(candidate).isFile)
        assertNull(verifiedUpdatePackage(dir, offer, { true }, {}, installed = 75) { error("downgrade") })
        assertTrue(other.exists())
    }

    @Test
    fun interruptionOrOfferChangeLeavesNoPartialOrInstallableFile() {
        val dir = folder.newFolder()
        assertThrows(IOException::class.java) {
            verifiedUpdatePackage(dir, offer, { true }, {}, installed = 74) { throw IOException("offline") }
        }
        var active = true
        assertNull(verifiedUpdatePackage(dir, offer, { active }, { active = false }, installed = 74) { bytes.inputStream() })
        assertTrue(dir.listFiles()!!.isEmpty())
    }

    @Test
    fun cacheEvictionDuringDownloadCannotPublishAnEmptyApk() {
        val dir = folder.newFolder()
        val result = verifiedUpdatePackage(dir, offer, { true }, { progress ->
            if (progress == 1f) Files.delete(dir.listFiles()!!.single().toPath())
        }, installed = 74) { bytes.inputStream() }
        assertNull(result)
        assertTrue(dir.listFiles()!!.isEmpty())
    }

    @Test
    fun cleanupFailureIsReportedWithoutHidingTheDownloadError() {
        val dir = folder.newFolder()
        val error = assertThrows(IOException::class.java) {
            verifiedUpdatePackage(dir, offer, { true }, {}, installed = 74) {
                val temporary = dir.listFiles()!!.single().toPath()
                Files.delete(temporary)
                Files.createDirectory(temporary)
                Files.createFile(temporary.resolve("unrelated"))
                throw IOException("offline")
            }
        }
        assertEquals("offline", error.message)
        assertTrue(error.suppressed.single() is IOException)
        assertTrue(dir.listFiles()!!.single().resolve("unrelated").isFile)
    }

    @Test
    fun rejectsWrongLengthAndWrongHashEvenWhenTheOtherMatches() {
        val dir = folder.newFolder()
        for (invalid in listOf(
            offer.copy(size = offer.size - 1),
            offer.copy(size = offer.size + 1),
            offer.copy(sha256 = "0".repeat(64)),
        )) {
            assertNull(verifiedUpdatePackage(dir, invalid, { true }, {}, installed = 74) { bytes.inputStream() })
            assertTrue(dir.listFiles()!!.isEmpty())
        }
    }

    @Test
    fun onlyACompletePackageReferenceFromTheUpdateServiceCanDownload() {
        assertTrue(offer.validPackage())
        for (invalid in listOf(
            offer.copy(apkUrl = "https://other.invalid/apk/harw-beta-75.apk"),
            offer.copy(apkUrl = "$UpdateBase/apk/../test.apk"),
            offer.copy(apkUrl = "$UpdateBase/apk/%2e%2e/test.apk"),
            offer.copy(sha256 = "123"),
            offer.copy(size = -1),
            offer.copy(versionCode = 0),
        )) {
            assertFalse(invalid.validPackage())
            assertNull(verifiedUpdatePackage(folder.root, invalid, { true }, {}, installed = 74) { error("unexpected request") })
        }
    }
}
