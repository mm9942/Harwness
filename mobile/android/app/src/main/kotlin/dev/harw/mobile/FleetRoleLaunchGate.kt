package dev.harw.mobile

import java.util.UUID

/** An in-process invitation from the visible Fleet settings screen. */
internal class FleetRoleLaunchGate {
    data class Ticket(val id: String, val origin: String)

    private var ticket: Ticket? = null
    private var claimed = false

    @Synchronized fun offer(origin: String): Ticket? {
        if (ticket != null) return null
        return Ticket(UUID.randomUUID().toString(), origin).also {
            ticket = it
            claimed = false
        }
    }

    @Synchronized fun claim(id: String?): Ticket? {
        val selected = ticket ?: return null
        if (id != selected.id || claimed) return null
        claimed = true
        return selected
    }

    @Synchronized fun owns(selected: Ticket): Boolean = ticket === selected

    @Synchronized fun retire(id: String?): Boolean {
        if (ticket?.id != id || id == null) return false
        ticket = null
        claimed = false
        return true
    }
}
