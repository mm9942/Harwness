package dev.harw.mobile

import java.security.MessageDigest

// One purpose and one key per QR. This envelope only transports an untrusted
// candidate to the normal Hub file review. It cannot change a server profile.
internal class StatusHubQr(
    private val ownerNode: String,
    private val ownerKeySha256: String,
    private val ownerOnion: String,
    private val hubNode: String,
    private val hubPublicKeyHex: String,
    private val hubOnion: String,
) {
    init {
        require(Node.matches(ownerNode) && Node.matches(hubNode) && ownerNode != hubNode)
        for (locator in listOf(ownerOnion, hubOnion)) {
            require(Onion.matches(locator) && locator.substringAfter(':').toInt() in 1..65535)
        }
        require(ownerOnion.substringBefore(':') != hubOnion.substringBefore(':'))
        require(validHex(ownerKeySha256, DigestSize) && validHex(hubPublicKeyHex, PublicKeySize))
        require(MessageDigest.getInstance("SHA-256").digest(hubPublicKeyHex.hexToByteArray()).hex() != ownerKeySha256)
    }

    fun encode(): String {
        val fields = listOf(ownerNode, ownerOnion, hubNode, hubOnion)
        return Prefix + encodeBase45(
            ByteArray(fields.size) { fields[it].length.toByte() } + fields.joinToString("").encodeToByteArray() +
                ownerKeySha256.hexToByteArray() + hubPublicKeyHex.hexToByteArray(),
        )
    }

    // Only the ASCII allowlists above can enter this document. The shared
    // file path still checks the exact selected Owner, v3 checksums and device.
    private fun document(): String =
        "{\"version\":1,\"owner_node_id\":\"$ownerNode\",\"owner_key_sha256\":\"$ownerKeySha256\"," +
            "\"owner_onion\":\"$ownerOnion\",\"owner_status_hub\":{\"node_id\":\"$hubNode\"," +
            "\"public_key_hex\":\"$hubPublicKeyHex\",\"onion\":\"$hubOnion\"}}"

    companion object {
        private const val Prefix = "HARW:STATUS-HUB:1:"
        private const val Alphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:"
        private const val DigestSize = 32
        private const val PublicKeySize = 1952
        private const val MaxBytes = 4 + 2 * (128 + 68) + DigestSize + PublicKeySize
        private val Node = Regex("[A-Za-z0-9._-]{1,128}")
        private val Onion = Regex("[a-z2-7]{56}\\.onion:[1-9][0-9]{0,4}")

        private fun validHex(value: String, size: Int) = value.length == size * 2 &&
            value.all { it in '0'..'9' || it in 'a'..'f' } && value.any { it != '0' }

        fun decode(text: String): String? = try {
            require(text.startsWith(Prefix))
            val size = text.length - Prefix.length
            require(size in 1..(MaxBytes * 3 / 2) && size % 3 != 1)
            val bytes = ByteArray(size * 2 / 3)
            var cursor = Prefix.length
            fun digit() = Alphabet.indexOf(text[cursor++]).also { require(it >= 0) }
            var index = 0
            while (cursor < text.length) {
                val low = digit() + digit() * 45
                if (cursor < text.length) {
                    val pair = low + digit() * 2025
                    require(pair <= 0xffff)
                    bytes[index++] = (pair ushr 8).toByte()
                    bytes[index++] = pair.toByte()
                } else {
                    require(low <= 0xff)
                    bytes[index++] = low.toByte()
                }
            }
            require(bytes.size >= 4 + DigestSize + PublicKeySize)
            val lengths = IntArray(4) { bytes[it].toInt() and 0xff }
            require(bytes.size == 4 + lengths.sum() + DigestSize + PublicKeySize)
            var start = 4
            fun field(n: Int): String {
                val end = start + lengths[n]
                return bytes.decodeToString(start, end).also { start = end }
            }
            val owner = field(0)
            val chatAddress = field(1)
            val hub = field(2)
            val hubAddress = field(3)
            StatusHubQr(
                owner, bytes.copyOfRange(start, start + DigestSize).hex(), chatAddress,
                hub, bytes.copyOfRange(start + DigestSize, bytes.size).hex(), hubAddress,
            ).document()
        } catch (_: IllegalArgumentException) {
            null
        }
    }
}
