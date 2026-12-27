package dev.harw.mobile

import android.content.Context
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

private const val RoomPrefs = "local_uia_rooms"

internal object LocalUiaVaultReset {
    private val guard = Any()
    private val sessions = mutableSetOf<LocalUiaDevSession>()
    private var resetting: LocalUiaProfile? = null

    /** [uia] selects the private room of one phone UIA after the unlock; null is the anonymous room. */
    fun open(
        app: HarwApplication, profile: LocalUiaProfile, access: VaultAccess = VaultAccess.Vault,
        uia: LocalPersonalUiaChoice? = null,
    ): LocalUiaDevSession? {
        require(uia == null || access == VaultAccess.Vault)
        return synchronized(guard) {
            if (resetting == profile) return null
            LocalUiaDevSession(app, profile, access, uia).also { session ->
                sessions.add(session)
                session.lifetime.invokeOnCompletion { synchronized(guard) { sessions.remove(session) } }
            }
        }
    }

    /** Raised before a reset deletes anything, so that work planned for the old rooms is recognizable. */
    fun epoch(context: Context, profile: String): Long =
        context.getSharedPreferences(RoomPrefs, Context.MODE_PRIVATE).getLong(epochKey(profile), 0L)

    private fun epochKey(profile: String) = "epoch_$profile"

    private fun raiseEpoch(context: Context, profile: String): Boolean =
        context.getSharedPreferences(RoomPrefs, Context.MODE_PRIVATE).edit()
            .putLong(epochKey(profile), epoch(context, profile) + 1).commit()

    suspend fun erase(app: HarwApplication, profile: LocalUiaProfile): Boolean {
        val active = synchronized(guard) {
            if (resetting != null || readAppPinProfile(app) == profile) return false
            resetting = profile
            sessions.filter { it.profile == profile }
        }
        return try {
            if (withContext(Dispatchers.IO) { LocalUiaDevCapability.current(app) } != profile) return false
            active.forEach { it.close() }
            if (withTimeoutOrNull(10_000L) {
                    PrivateAssistantAttemptAdmission.stopForVaultReset(profile)
                    active.map { it.lifetime }.joinAll()
                    true
                } != true
            ) return false
            withContext(Dispatchers.IO) {
                if (LocalUiaDevCapability.current(app) != profile) return@withContext false
                val retired = synchronized(anonymousRoomModelLock) {
                    if (!raiseEpoch(app, profile.key)) false else {
                        AnonymousRoomModelPreference(app, profile).erase()
                        true
                    }
                }
                if (!retired) return@withContext false
                AndroidVaultPinStateStore.localProfiles(app).eraseVault(profile) {
                    AndroidVaultPinStateStore.eraseScope(app, it)
                }
                true
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            false
        } finally {
            synchronized(guard) { resetting = null }
        }
    }

    fun setAppPin(app: HarwApplication, profile: LocalUiaProfile?, authorized: LocalUiaProfile): Boolean =
        synchronized(guard) {
            val current = readAppPinProfile(app)
            if (resetting == authorized || (current != null && current != authorized) ||
                (profile != null && profile != authorized)
            ) return false
            app.getSharedPreferences(PinPrefs, 0).edit().putString(AppPinProfile, profile?.key).commit()
        }
}
