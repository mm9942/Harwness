package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import kotlinx.coroutines.flow.MutableStateFlow

/** Disabled Android notification categories only. No effect on the server
 * inbox, observation cursor, question authorization or enforcement policy. */
internal data class DodAlertPolicy(val muted: Set<Int> = emptySet()) {
    init { require(muted.all { id -> DodNotificationKind.entries.any { it.id == id } }) }
    fun allows(kind: DodNotificationKind) = kind.id !in muted
    fun withEnabled(kind: DodNotificationKind, enabled: Boolean) =
        DodAlertPolicy(if (enabled) muted - kind.id else muted + kind.id)
}

internal const val MaxDodPolicyBytes = 8192
internal val dodAlertPolicyRevision = MutableStateFlow(0L)

internal class DodAlertPolicies(private val overrides: Map<String, DodAlertPolicy> = emptyMap()) {
    fun get(scope: DodCheckpointScope) = overrides[scope.key()] ?: DodAlertPolicy()

    fun replace(scope: DodCheckpointScope, policy: DodAlertPolicy): DodAlertPolicies {
        val next = if (policy.muted.isEmpty()) overrides - scope.key() else overrides + (scope.key() to policy)
        require(next.size <= MaxPolicies)
        return DodAlertPolicies(next)
    }

    fun encode(): ByteArray {
        val buffer = ByteArrayOutputStream()
        DataOutputStream(buffer).use { output ->
            output.writeInt(1)
            output.writeInt(overrides.size)
            for ((key, policy) in overrides) {
                output.writeUTF(key)
                output.writeInt(policy.muted.size)
                policy.muted.sorted().forEach(output::writeInt)
            }
        }
        return buffer.toByteArray().also { require(it.size <= MaxDodPolicyBytes) }
    }

    companion object {
        private const val MaxPolicies = 64
        private val Key = Regex("[A-Za-z0-9_-]{43}")

        fun decode(bytes: ByteArray): DodAlertPolicies {
            require(bytes.size <= MaxDodPolicyBytes)
            return DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                require(input.readInt() == 1)
                val size = input.readInt()
                require(size in 0..MaxPolicies)
                val result = mutableMapOf<String, DodAlertPolicy>()
                repeat(size) {
                    val key = input.readUTF()
                    require(Key.matches(key) && key !in result)
                    val count = input.readInt()
                    require(count in 1..DodNotificationKind.entries.size)
                    val ids = List(count) { input.readInt() }.toSet()
                    require(ids.size == count)
                    result[key] = DodAlertPolicy(ids)
                }
                require(input.read() == -1)
                DodAlertPolicies(result)
            }
        }
    }
}
