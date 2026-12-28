package dev.harw.paired

import android.os.IBinder
import android.os.Parcel

/**
 * Read-only, app-scoped observation over an authenticated Android Binder.
 * The observation is not a VPN grant, connection token or guarantee of
 * fail-closed routing; no endpoint, command, credential or profile is accepted.
 */
internal object VpnRouteWire {
    const val NAME = "dev.harw.mobile.vpn.route.v1"
    const val SERVICE = "dev.harw.mobile.HarwVpnRouteService"
    const val TRANSACTION = IBinder.FIRST_CALL_TRANSACTION
    const val MAX_AGE_MS = 1500L
    private const val VERSION = 1
    private const val MAX_PARCEL = 512
    private fun pin(value: String) = value.length == 32 &&
        value.any { it != '0' } && value.all { it in "0123456789abcdef" }

    enum class Mode(val code: Int) {
        OnionOnly(1), InternetAndOnion(2)
    }

    data class Observation(
        val mode: Mode,
        val generation: String,
        val issuedElapsedMs: Long,
        val expiresElapsedMs: Long,
        val lockdown: Boolean,
    ) {
        init {
            require(pin(generation) && issuedElapsedMs > 0 &&
                expiresElapsedMs > issuedElapsedMs &&
                expiresElapsedMs - issuedElapsedMs <= MAX_AGE_MS)
        }
        fun fresh(nowElapsedMs: Long): Boolean =
            nowElapsedMs >= issuedElapsedMs && nowElapsedMs < expiresElapsedMs
    }

    fun send(parcel: Parcel, nonce: String) = with(parcel) {
        require(pin(nonce))
        writeInterfaceToken(NAME)
        writeInt(VERSION)
        writeString(nonce)
    }

    /** There is no client-supplied identity, route selector or capability. */
    fun receive(parcel: Parcel): String = with(parcel) {
        require(dataSize() in 1..MAX_PARCEL && !hasFileDescriptors())
        enforceInterface(NAME)
        require(readInt() == VERSION)
        val nonce = requireNotNull(readString())
        require(pin(nonce) && dataAvail() == 0)
        nonce
    }

    fun write(parcel: Parcel, nonce: String, observation: Observation?) = with(parcel) {
        require(pin(nonce))
        writeNoException()
        writeInt(VERSION)
        writeString(nonce)
        if (observation == null) {
            writeInt(0)
        } else {
            writeInt(observation.mode.code)
            writeString(observation.generation)
            writeLong(observation.issuedElapsedMs)
            writeLong(observation.expiresElapsedMs)
            writeInt(if (observation.lockdown) 1 else 0)
        }
    }

    /** Caller first authenticates the bound service identity; a valid
     * response frame alone proves neither the server nor the network route. */
    fun read(parcel: Parcel, expectedNonce: String, nowElapsedMs: Long): Observation? = with(parcel) {
        require(pin(expectedNonce) && dataSize() in 1..MAX_PARCEL && !hasFileDescriptors())
        readException()
        require(readInt() == VERSION && readString() == expectedNonce)
        val code = readInt()
        if (code == 0) {
            require(dataAvail() == 0)
            return null
        }
        val mode = Mode.entries.single { it.code == code }
        val generation = requireNotNull(readString())
        val issued = readLong()
        val expires = readLong()
        val lockdown = readInt()
        require(lockdown in 0..1 && dataAvail() == 0)
        Observation(mode, generation, issued, expires, lockdown == 1)
            .takeIf { it.fresh(nowElapsedMs) }
    }
}
