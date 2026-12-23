package dev.harw.mobile

import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel
import java.security.MessageDigest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class StatusHubQrTest {
    private val owner = "O".repeat(128)
    private val hub = "H".repeat(128)
    private val hash = "11".repeat(32)
    private val chat = "jrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgeytcmjrgiupqd.onion:65535"
    private val address = "njvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvgu2tknjvdmsyd.onion:65535"
    private val key = ByteArray(1952) { it.toByte() }
    private val prefix = "HARW:STATUS-HUB:1:"

    @Test
    fun largestOperatorCodeFitsOneQrAndYieldsOnlyTheHubFileForReview() {
        val text = StatusHubQr(owner, hash, chat, hub, key.hex(), address).encode()
        assertEquals(3588, text.length)
        // Same synthetic vector as the offline Python encoder.
        assertEquals(
            "958adf18237a98549e78fdddb866f2e2715012ecd2cf40367848b10996d6ebfa",
            MessageDigest.getInstance("SHA-256").digest(text.encodeToByteArray()).hex(),
        )
        val matrix = QRCodeWriter().encode(
            text, BarcodeFormat.QR_CODE, 960, 960,
            mapOf(EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.L),
        )
        val stride = matrix.width + 12
        val luma = ByteArray(stride * (matrix.height - 1) + matrix.width) { index ->
            val x = index % stride
            if (x < matrix.width && matrix[x, index / stride]) 0 else (-1).toByte()
        }
        val expected = "{\"version\":1,\"owner_node_id\":\"$owner\",\"owner_key_sha256\":\"$hash\"," +
            "\"owner_onion\":\"$chat\",\"owner_status_hub\":{\"node_id\":\"$hub\"," +
            "\"public_key_hex\":\"${key.hex()}\",\"onion\":\"$address\"}}"
        assertEquals(expected, readStatusHubFrame(luma, matrix.width, matrix.height, stride))
    }

    @Test
    fun readsTheDenseCodeInAnyOrientationAndRejectsAnAmbiguousFrame() {
        val text = StatusHubQr(owner, hash, chat, hub, key.hex(), address).encode()
        val size = 960
        val matrix = QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, size, size)
        val width = size + 320
        repeat(4) {
            val luma = ByteArray(width * size) { index ->
                val x = index % width - 160
                if (x in 0 until size && matrix[x, index / width]) 0 else (-1).toByte()
            }
            assertEquals(StatusHubQr.decode(text), readStatusHubFrame(luma, width, size, width))
            matrix.rotate90()
        }

        val other = QRCodeWriter().encode("HARW:PROFILE:2:DIFFERENT", BarcodeFormat.QR_CODE, size, size)
        val both = ByteArray(2 * size * size) { index ->
            val x = index % (size * 2)
            val code = if (x < size) matrix else other
            if (code[x % size, index / (size * 2)]) 0 else (-1).toByte()
        }
        assertNull(readStatusHubFrame(both, size * 2, size, size * 2))
    }

    @Test
    fun rejectsOtherPurposesNonCanonicalGroupsAndTrailingBytes() {
        val text = StatusHubQr("owner", hash, chat, "hub1", key.hex(), address).encode()
        val payload = text.removePrefix(prefix)
        assertEquals(2, payload.length % 3)
        assertNotNull(StatusHubQr.decode(text))
        for (start in listOf("HARW:PROFILE:2:", "HARW:ENROLL:1:", "HARW:STATUS-HUB:2:", "https://example.invalid/")) {
            assertNull(StatusHubQr.decode(start + payload))
        }
        for (body in listOf("", "A", "A".repeat(3571), ":::${payload.drop(3)}", payload.dropLast(2) + "::",
            payload.dropLast(1), payload + "0", payload + "000", "!" + payload.drop(1))) {
            assertNull(StatusHubQr.decode(prefix + body))
        }
    }

    @Test
    fun refusesInjectionAndOverlappingIdentitiesBeforeReturningJson() {
        fun decode(ownerNode: String = "chat", hubOnion: String = address, digest: String = hash): String? {
            val fields = listOf(ownerNode, chat, "hub", hubOnion)
            val bytes = ByteArray(4) { fields[it].length.toByte() } + fields.joinToString("").encodeToByteArray() +
                digest.hexToByteArray() + key
            return StatusHubQr.decode(prefix + encodeBase45(bytes))
        }
        assertNull(decode(ownerNode = "x\""))
        assertNull(decode(ownerNode = "hub"))
        assertNull(decode(hubOnion = chat.substringBefore(':') + ":443"))
        assertNull(decode(hubOnion = address.substringBefore(':') + ":65536"))
        assertNull(decode(digest = MessageDigest.getInstance("SHA-256").digest(key).hex()))
    }
}
