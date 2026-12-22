package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class DodAlertPolicyTest {
    private val scope = DodCheckpointScope("profile", DodSourceScope("pinned-source", "enrolled-device"))
    private val other = scope.copy(source = scope.source.copy(profile = "another-pin"))

    private fun stored(vararg ids: Int): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(1)
            output.writeInt(1)
            output.writeUTF(scope.key())
            output.writeInt(ids.size)
            ids.forEach(output::writeInt)
        }
        return bytes.toByteArray()
    }

    private fun storedSplit(muted: List<Int>, optedIn: List<Int>, version: Int = 2): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(version)
            output.writeInt(1)
            output.writeUTF(scope.key())
            for (ids in listOf(muted, optedIn)) {
                output.writeInt(ids.size)
                ids.forEach(output::writeInt)
            }
        }
        return bytes.toByteArray()
    }

    private fun version(bytes: ByteArray) = DataInputStream(ByteArrayInputStream(bytes)).readInt()

    @Test
    fun onlyMediumIsOffByDefault() {
        val policy = DodAlertPolicy()
        assertEquals(listOf(DodNotificationKind.Medium), DodNotificationKind.entries.filterNot(policy::allows))
    }

    @Test
    fun settingsStoredBeforeMediumExistedKeepTheirMeaning() {
        val before = listOf(1101, 1102, 1103, 1104, 1105)
        for (id in before) {
            val policy = DodAlertPolicies.decode(stored(id)).get(scope)
            assertEquals(
                setOf(id, DodNotificationKind.Medium.id),
                DodNotificationKind.entries.filterNot(policy::allows).map { it.id }.toSet(),
            )
        }
        val muted = DodAlertPolicies.decode(stored(*before.toIntArray())).get(scope)
        assertTrue(DodNotificationKind.entries.none(muted::allows))
        assertThrows(IllegalArgumentException::class.java) { DodAlertPolicies.decode(stored(1199)) }
    }

    @Test
    fun mediumIsTurnedOnForOneNodeWithoutChangingOtherCategories() {
        val high = DodAlertPolicy().withEnabled(DodNotificationKind.High, false)
        val changed = high.withEnabled(DodNotificationKind.Medium, true)
        val restored = DodAlertPolicies.decode(DodAlertPolicies().replace(scope, changed).encode())
        assertEquals(changed, restored.get(scope))
        assertTrue(restored.get(scope).allows(DodNotificationKind.Medium))
        assertFalse(restored.get(scope).allows(DodNotificationKind.High))
        assertFalse(restored.get(other).allows(DodNotificationKind.Medium))
        assertTrue(restored.get(other).allows(DodNotificationKind.High))
        assertEquals(high, changed.withEnabled(DodNotificationKind.Medium, false))
        assertEquals(DodAlertPolicy(), DodAlertPolicy().withEnabled(DodNotificationKind.Medium, false))
    }

    @Test
    fun mediumOptInIsSavedAsVersionTwoBesideTheMutedCategories() {
        val policy = DodAlertPolicy()
            .withEnabled(DodNotificationKind.High, false)
            .withEnabled(DodNotificationKind.Medium, true)
        val saved = DodAlertPolicies().replace(scope, policy).encode()
        assertEquals(2, version(saved))
        assertEquals(policy, DodAlertPolicies.decode(saved).get(scope))
    }

    @Test
    fun mediumOptInAloneIsReadBack() {
        val policy = DodAlertPolicy().withEnabled(DodNotificationKind.Medium, true)
        val saved = DodAlertPolicies().replace(scope, policy).encode()
        assertEquals(policy, DodAlertPolicies.decode(saved).get(scope))
    }

    @Test
    fun idsInTheWrongListOrAnUnknownVersionAreRejected() {
        val rejected = listOf(
            stored(DodNotificationKind.Medium.id),
            storedSplit(listOf(DodNotificationKind.Medium.id), emptyList()),
            storedSplit(emptyList(), listOf(DodNotificationKind.High.id)),
            storedSplit(emptyList(), emptyList()),
            storedSplit(listOf(DodNotificationKind.High.id), emptyList(), version = 3),
        )
        for (bytes in rejected) {
            assertThrows(IllegalArgumentException::class.java) { DodAlertPolicies.decode(bytes) }
        }
    }
}
