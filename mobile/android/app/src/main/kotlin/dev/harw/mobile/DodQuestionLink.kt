package dev.harw.mobile

import java.security.MessageDigest
import java.util.Base64
import java.util.UUID

// Navigation only; no answer or authority is carried in the intent.
internal const val OpenDodAction = "dev.harw.mobile.OPEN_DOD"
internal const val ExtraDodScope = "dev.harw.mobile.DOD_SCOPE"
internal const val ExtraDodInbox = "dev.harw.mobile.DOD_INBOX"

internal data class DodSourceScope(val profile: String, val device: String)

internal data class DodAlertScope(val source: DodSourceScope, val generation: Long, val link: ULong) {
    fun token(process: String = DodProcess): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest("harw-dod-alert-v2\n$process\n${source.profile}\n${source.device}\n$generation\n$link".encodeToByteArray())
        return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
    }

    fun tag() = "dod-alert:${token()}"
}

private val DodProcess = UUID.randomUUID().toString()

internal data class DodRoute(val scope: DodAlertScope?, val inbox: Boolean, val visit: UUID = UUID.randomUUID()) {
    fun current(active: DodAlertScope?): Boolean = scope == null || scope == active
}

internal fun notificationDodRoute(
    token: String?, inbox: Boolean, active: DodAlertScope?, process: String = DodProcess,
): DodRoute? = active?.takeIf { token == it.token(process) }?.let { DodRoute(it, inbox) }
