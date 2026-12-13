package dev.harw.mobile

internal enum class SessionActionKind { Send, Interrupt, Decide }

internal data class SessionAction(val sessionId: String, val kind: SessionActionKind)

// The main dispatcher owns mutations. File export checks the generation on IO.
internal class SessionActionGate {
    class Ticket(val generation: Long, val action: SessionAction)

    private var nextGeneration = 0L
    @Volatile
    var generation: Long? = null
        private set

    private val pending = mutableSetOf<SessionAction>()

    fun open(): Long {
        val next = ++nextGeneration
        generation = next
        return next
    }

    fun close() {
        generation = null
        pending.clear()
    }

    fun begin(generation: Long, action: SessionAction): Ticket? {
        if (generation != this.generation || !pending.add(action)) return null
        return Ticket(generation, action)
    }

    fun finish(ticket: Ticket): Boolean =
        ticket.generation == generation && pending.remove(ticket.action)

}
