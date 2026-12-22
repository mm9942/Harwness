package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import kotlinx.coroutines.flow.MutableStateFlow

internal const val DodRepeatSeconds = 3600L
internal const val MaxDodDismissalBytes = 64 * 1024
internal val dodDismissalRevision = MutableStateFlow(0L)

/** A warning the user has dismissed or was told about. [atUnix] is host time. */
internal data class DodSeenState(
    val kind: DodSourceKind, val reason: String?, val sinceUnix: Long?, val rank: Int, val atUnix: Long,
) {
    fun matches(state: DodSourceState): Boolean = kind == state.kind && reason == state.reason

    fun recent(now: Long): Boolean = now - atUnix in 0L until DodRepeatSeconds

    /** The same cause, not worse than before. A new start counts as a repetition for one hour,
     * so a restart loop does not nag. A host clock that was set back never hides a new start. */
    fun covers(state: DodSourceState, now: Long): Boolean =
        matches(state) && rank >= state.rank && (sinceUnix == state.sinceUnix || recent(now))
}

/** For the display on this phone only. Nothing here changes the server, a finding or a right. */
internal data class DodDismissals(
    val dismissed: List<DodSeenState> = emptyList(), val announced: List<DodSeenState> = emptyList(),
) {
    fun hides(state: DodSourceState, now: Long): Boolean = dismissed.any { it.covers(state, now) }

    fun hidesAll(states: List<DodSourceState>, now: Long): Boolean {
        val problems = states.filter { it.rank >= DodRankAttention }
        return problems.isNotEmpty() && problems.all { hides(it, now) }
    }

    fun dismiss(states: List<DodSourceState>, now: Long): DodDismissals {
        val current = prune(states, now)
        return current.copy(dismissed = current.dismissed.record(states.filter { it.rank >= DodRankAttention }, now))
    }

    fun unannounced(states: List<DodSourceState>, now: Long): List<DodSourceState> = states.filter { state ->
        state.rank == DodRankAction && !hides(state, now) && announced.none { it.covers(state, now) }
    }

    fun announce(states: List<DodSourceState>, now: Long): DodDismissals = copy(announced = announced.record(states, now))

    /** An entry outlives its state for one hour. Without that, every round of a restart loop would warn again. */
    fun prune(states: List<DodSourceState>, now: Long): DodDismissals {
        fun kept(entry: DodSeenState) = states.any(entry::matches) || entry.recent(now)
        return DodDismissals(dismissed.filter(::kept), announced.filter(::kept))
    }

    private fun List<DodSeenState>.record(states: List<DodSourceState>, now: Long): List<DodSeenState> =
        states.fold(this) { entries, state ->
            entries.filterNot { it.matches(state) } +
                DodSeenState(state.kind, state.reason, state.sinceUnix, state.rank, maxOf(now, 0L))
        }.takeLast(MaxEntries)

    companion object {
        const val MaxEntries = 16
    }
}

/** Keyed like the reconnect positions. That key is a hash, so each row also names its saved
 * profile: a forgotten profile must be findable. */
internal data class DodDismissalStore(private val byScope: Map<String, Row> = emptyMap()) {
    internal data class Row(val profileId: String, val value: DodDismissals)

    fun get(scope: DodCheckpointScope): DodDismissals = byScope[scope.key()]?.value ?: DodDismissals()

    fun replace(scope: DodCheckpointScope, value: DodDismissals): DodDismissalStore {
        if (get(scope) == value) return this
        val key = scope.key()
        val next = LinkedHashMap(byScope)
        next.remove(key)
        if (value != DodDismissals()) next[key] = Row(scope.profileId, value)
        if (next.size > MaxScopes) next.remove(next.keys.first())
        return DodDismissalStore(next)
    }

    fun retaining(profileIds: Set<String>): DodDismissalStore =
        DodDismissalStore(byScope.filterValues { it.profileId in profileIds })

    fun encode(): ByteArray {
        require(byScope.size <= MaxScopes)
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            fun write(entries: List<DodSeenState>) {
                output.writeInt(checkedEntries(entries).size)
                for (entry in entries) {
                    output.writeInt(entry.kind.id)
                    output.writeBoolean(entry.reason != null)
                    entry.reason?.let { output.writeUTF(it) }
                    output.writeBoolean(entry.sinceUnix != null)
                    entry.sinceUnix?.let { output.writeLong(it) }
                    output.writeInt(entry.rank)
                    output.writeLong(entry.atUnix)
                }
            }
            output.writeInt(Version)
            output.writeInt(byScope.size)
            for ((key, row) in byScope) {
                require(ScopeKey.matches(key) && ProfileId.matches(row.profileId))
                output.writeUTF(key)
                output.writeUTF(row.profileId)
                write(row.value.dismissed)
                write(row.value.announced)
            }
        }
        return bytes.toByteArray().also { require(it.size <= MaxDodDismissalBytes) }
    }

    companion object {
        private const val Version = 1
        private const val MaxScopes = 16
        private val ScopeKey = Regex("[A-Za-z0-9_-]{43}")
        private val ProfileId = Regex("[a-zA-Z0-9-]{1,64}")
        private val Reason = Regex("[a-z0-9_-]{1,64}")

        private fun checkedEntries(entries: List<DodSeenState>): List<DodSeenState> = entries.also { list ->
            require(list.size <= DodDismissals.MaxEntries && list.distinctBy { it.kind to it.reason }.size == list.size)
            require(list.all { entry ->
                entry.rank in DodRankAttention..DodRankAction && entry.atUnix >= 0L &&
                    (entry.reason == null || Reason.matches(entry.reason))
            })
        }

        fun decode(bytes: ByteArray): DodDismissalStore {
            require(bytes.size <= MaxDodDismissalBytes)
            return DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                fun read(): List<DodSeenState> {
                    val count = input.readInt()
                    require(count in 0..DodDismissals.MaxEntries)
                    return checkedEntries(List(count) {
                        val id = input.readInt()
                        val kind = requireNotNull(DodSourceKind.entries.firstOrNull { it.id == id })
                        val reason = if (input.readBoolean()) input.readUTF() else null
                        val since = if (input.readBoolean()) input.readLong() else null
                        DodSeenState(kind, reason, since, input.readInt(), input.readLong())
                    })
                }
                require(input.readInt() == Version)
                val count = input.readInt()
                require(count in 0..MaxScopes)
                val rows = LinkedHashMap<String, Row>()
                repeat(count) {
                    val key = input.readUTF()
                    require(ScopeKey.matches(key) && key !in rows)
                    val profileId = input.readUTF()
                    require(ProfileId.matches(profileId))
                    val value = DodDismissals(read(), read())
                    require(value != DodDismissals())
                    rows[key] = Row(profileId, value)
                }
                require(input.read() == -1)
                DodDismissalStore(rows)
            }
        }
    }
}
