package dev.harw.mobile

import java.util.UUID

/** An in-process invitation from the visible Fleet settings screen. */
internal class FleetRoleLaunchGate {
    data class Ticket(val id: String, val origin: String)

    enum class Completion { NO_NATIVE_OWNER, NATIVE_JOINED }

    private enum class Native { NONE, STARTING, OWNED, UNCONFIRMED }

    private var ticket: Ticket? = null
    private var claimed = false
    private var stopping = false
    private var native = Native.NONE

    @Synchronized fun offer(origin: String): Ticket? {
        if (ticket != null) return null
        return Ticket(UUID.randomUUID().toString(), origin).also {
            ticket = it
            claimed = false
            stopping = false
            native = Native.NONE
        }
    }

    @Synchronized fun claim(id: String?): Ticket? {
        val selected = ticket ?: return null
        if (id != selected.id || claimed) return null
        claimed = true
        return selected
    }

    @Synchronized fun owns(selected: Ticket): Boolean = ticket === selected

    @Synchronized fun active(selected: Ticket): Boolean = owns(selected) && claimed && !stopping

    @Synchronized fun requestStop(selected: Ticket): Boolean {
        if (!owns(selected)) return false
        stopping = true
        return true
    }

    @Synchronized fun beginNativeStart(selected: Ticket): Boolean {
        if (!active(selected) || native != Native.NONE) return false
        native = Native.STARTING
        return true
    }

    @Synchronized fun nativeStartReturned(selected: Ticket, owner: Boolean): Boolean {
        if (!owns(selected) || native != Native.STARTING) return false
        native = if (owner) Native.OWNED else Native.NONE
        return true
    }

    @Synchronized fun markUnconfirmed(selected: Ticket): Boolean {
        if (!owns(selected) || native == Native.NONE) return false
        stopping = true
        native = Native.UNCONFIRMED
        return true
    }

    @Synchronized fun finish(selected: Ticket, completion: Completion): Boolean {
        val expected = when (completion) {
            Completion.NO_NATIVE_OWNER -> Native.NONE
            Completion.NATIVE_JOINED -> Native.OWNED
        }
        if (!owns(selected) || native != expected) return false
        ticket = null
        return true
    }
}
