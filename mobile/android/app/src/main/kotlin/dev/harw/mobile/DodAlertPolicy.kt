package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import kotlinx.coroutines.flow.MutableStateFlow

/** Android notification categories switched away from their default only. No effect
 * on the server inbox, observation cursor, question authorization or enforcement policy.
 * In memory `changed` holds the IDs switched away from their default. On disk, version 2
 * stores muted IDs and opted-in IDs separately; version 1 held muted IDs only. */
internal data class DodAlertPolicy(val changed: Set<Int> = emptySet()) {
    init { require(changed.all { id -> DodNotificationKind.entries.any { it.id == id } }) }
    fun allows(kind: DodNotificationKind) = kind.onByDefault != (kind.id in changed)
    fun withEnabled(kind: DodNotificationKind, enabled: Boolean) =
        DodAlertPolicy(if (enabled == kind.onByDefault) changed - kind.id else changed + kind.id)
}

internal const val MaxDodPolicyBytes = 8192
internal val dodAlertPolicyRevision = MutableStateFlow(0L)

internal class DodAlertPolicies(private val overrides: Map<String, DodAlertPolicy> = emptyMap()) {
    fun get(scope: DodCheckpointScope) = overrides[scope.key()] ?: DodAlertPolicy()

    fun replace(scope: DodCheckpointScope, policy: DodAlertPolicy): DodAlertPolicies {
        val next = if (policy.changed.isEmpty()) overrides - scope.key() else overrides + (scope.key() to policy)
        require(next.size <= MaxPolicies)
        return DodAlertPolicies(next)
    }

    fun encode(): ByteArray {
        val buffer = ByteArrayOutputStream()
        DataOutputStream(buffer).use { output ->
            output.writeInt(Version)
            output.writeInt(overrides.size)
            for ((key, policy) in overrides) {
                output.writeUTF(key)
                val (muted, optedIn) = policy.changed.sorted().partition { id ->
                    DodNotificationKind.entries.first { it.id == id }.onByDefault
                }
                output.writeInt(muted.size)
                muted.forEach(output::writeInt)
                output.writeInt(optedIn.size)
                optedIn.forEach(output::writeInt)
            }
        }
        return buffer.toByteArray().also { require(it.size <= MaxDodPolicyBytes) }
    }

    companion object {
        private const val Version = 2
        private const val MaxPolicies = 64
        private val Key = Regex("[A-Za-z0-9_-]{43}")

        fun decode(bytes: ByteArray): DodAlertPolicies {
            require(bytes.size <= MaxDodPolicyBytes)
            return DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                val version = input.readInt()
                require(version == 1 || version == Version)
                fun ids(onByDefault: Boolean): Set<Int> {
                    val allowed = DodNotificationKind.entries.filter { it.onByDefault == onByDefault }.map { it.id }
                    val count = input.readInt()
                    require(count in 0..allowed.size)
                    val ids = List(count) { input.readInt() }.toSet()
                    require(ids.size == count && allowed.containsAll(ids))
                    return ids
                }
                val size = input.readInt()
                require(size in 0..MaxPolicies)
                val result = mutableMapOf<String, DodAlertPolicy>()
                repeat(size) {
                    val key = input.readUTF()
                    require(Key.matches(key) && key !in result)
                    val muted = ids(true)
                    val optedIn = if (version == Version) ids(false) else emptySet()
                    require(muted.isNotEmpty() || optedIn.isNotEmpty())
                    result[key] = DodAlertPolicy(muted + optedIn)
                }
                require(input.read() == -1)
                DodAlertPolicies(result)
            }
        }
    }
}
