package dev.harw.mobile

internal const val FleetKeySlot = "hub-candidate-keys"

internal enum class WrappedKeyDomain(
    val storageDirectory: String,
    val keyAlias: String,
    val maxPlainBytes: Int,
) {
    Provider("secrets", "dev.harw.mobile.secrets.v1", 16 * 1024),
    FleetHub("fleet-hub-role-v1", "dev.harw.mobile.fleet-hub-role.v1", 128);

    val lock = Any()

    fun accepts(slot: String): Boolean = when (this) {
        Provider -> SlotPattern.matches(slot)
        FleetHub -> slot == FleetKeySlot
    }

    fun aad(slot: String): ByteArray {
        require(accepts(slot))
        return "$keyAlias:$slot".encodeToByteArray()
    }

    private companion object {
        val SlotPattern = Regex("^[a-z0-9][a-z0-9-]{0,63}$")
    }
}
