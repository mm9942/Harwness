package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class VpnApprovedRouteTest {
    private val signer = "a".repeat(64)
    private val other = "b".repeat(64)
    private val packageName = "dev.harwbrowse"
    private val identity: (String) -> VpnAppIdentity? = {
        when (it) {
            packageName -> VpnAppIdentity(1234, signer)
            "other.app" -> VpnAppIdentity(5678, other)
            else -> null
        }
    }
    private val policy = VpnProfileSettings(enabled = true,
        rules = listOf(VpnAppRule(packageName, signer, VpnRoute.InternetAndOnion)))
    private val applied = resolveVpnSettings(policy, identity)

    private fun report(p: VpnProfileSettings? = policy, a: ResolvedVpnSettings? = applied,
                       uid: Int = 1234, names: List<String> = listOf(packageName),
                       shared: Boolean = false, ready: Boolean = true, lockdown: Boolean = false,
                       lookup: (String) -> VpnAppIdentity? = identity) =
        approvedVpnCallerRoute(p, a, uid, names, shared, ready, lockdown, lookup)

    @Test fun onlyExactApprovedAppliedAndReadyRuleIsVisible() {
        assertEquals(ApprovedVpnCallerRoute(1234, packageName, signer, VpnRoute.InternetAndOnion, false), report())
        assertNull(report(ready = false))
        assertNull(report(p = policy.copy(enabled = false)))
        assertNull(report(a = null))
        assertNull(report(p = policy.copy(rules = listOf(VpnAppRule(packageName, signer, VpnRoute.OnionOnly)))))
        assertNull(report(lockdown = true))
    }

    @Test fun signerUidSharedUidAndPolicyChangesAreRejected() {
        assertNull(report(uid = 5678))
        assertNull(report(shared = true))
        assertNull(report(names = listOf(packageName, "other.app")))
        assertNull(report(lookup = { VpnAppIdentity(1234, other) }))
        assertNull(report(lookup = { VpnAppIdentity(1235, signer) }))
        assertNull(report(p = policy.copy(rules = policy.rules + policy.rules)))
        // A newly configured certificate on the same UID is not the applied
        // policy. Wait until the VPN has rebuilt with the new exact identity.
        val resigned = policy.copy(rules = listOf(VpnAppRule(packageName, other, VpnRoute.InternetAndOnion)))
        val newIdentity: (String) -> VpnAppIdentity? = { VpnAppIdentity(1234, other) }
        assertNull(report(p = resigned, lookup = newIdentity))
        assertEquals(other, report(p = resigned, a = resolveVpnSettings(resigned, newIdentity),
            lookup = newIdentity)?.signer)

    }

    @Test fun deviceWideDefaultCannotAuthorizeObservation() {
        val implicit = VpnProfileSettings(enabled = true, deviceWide = true)
        assertNull(report(p = implicit, a = resolveVpnSettings(implicit, identity), lockdown = true))
        val explicit = policy.copy(deviceWide = true)
        assertEquals(VpnRoute.InternetAndOnion,
            report(p = explicit, a = resolveVpnSettings(explicit, identity), lockdown = true)?.route)
        assertNull(report(p = explicit, a = resolveVpnSettings(explicit, identity),
            uid = 5678, names = listOf("other.app"), lockdown = true))
    }
}
