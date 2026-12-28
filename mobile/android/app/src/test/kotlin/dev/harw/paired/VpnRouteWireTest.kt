package dev.harw.paired

import android.os.Parcel
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class VpnRouteWireTest {
    private val nonce = "1".repeat(32)
    private val generation = "2".repeat(32)
    private val observation = VpnRouteWire.Observation(
        VpnRouteWire.Mode.InternetAndOnion, generation, 1000, 2500, false)

    @Test fun requestHasOnlyVersionAndFreshNonce() {
        Parcel.obtain().use { parcel ->
            VpnRouteWire.send(parcel, nonce)
            parcel.setDataPosition(0)
            assertEquals(nonce, VpnRouteWire.receive(parcel))
            parcel.setDataPosition(parcel.dataSize())
            parcel.writeString("untrusted.app")
            parcel.setDataPosition(0)
            assertThrows(IllegalArgumentException::class.java) { VpnRouteWire.receive(parcel) }
        }
    }

    @Test fun exactResponseIsBoundToRequestAndExpires() {
        Parcel.obtain().use { parcel ->
            VpnRouteWire.write(parcel, nonce, observation)
            parcel.setDataPosition(0)
            assertEquals(observation, VpnRouteWire.read(parcel, nonce, 1010))
            parcel.setDataPosition(0)
            assertNull(VpnRouteWire.read(parcel, nonce, 2500))
            parcel.setDataPosition(0)
            assertNull(VpnRouteWire.read(parcel, nonce, 999))
            parcel.setDataPosition(0)
            assertThrows(IllegalArgumentException::class.java) {
                VpnRouteWire.read(parcel, "3".repeat(32), 1010)
            }
        }
    }

    @Test fun deniedResponseCannotContainRouteAndBadModeCannotBeRead() {
        Parcel.obtain().use { parcel ->
            VpnRouteWire.write(parcel, nonce, null)
            parcel.setDataPosition(0)
            assertNull(VpnRouteWire.read(parcel, nonce, 1010))
            parcel.setDataPosition(parcel.dataSize())
            parcel.writeInt(1)
            parcel.setDataPosition(0)
            assertThrows(IllegalArgumentException::class.java) {
                VpnRouteWire.read(parcel, nonce, 1010)
            }
        }
        assertThrows(IllegalArgumentException::class.java) {
            VpnRouteWire.Observation(VpnRouteWire.Mode.OnionOnly, generation, 1000, 2501, true)
        }
    }

    // Parcel is not java.io.Closeable on every supported SDK.
    private inline fun <T> Parcel.use(block: (Parcel) -> T): T = try { block(this) } finally { recycle() }
}
