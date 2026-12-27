package dev.harw.mobile

/**
 * Own-route observation, not a permission to start, reconfigure or use Tor.
 * A caller may learn only a currently applied, explicitly approved app rule.
 * The Binder adapter must independently capture current Android UID/package/
 * signer facts before invoking this function and recheck them at delivery.
 */
internal data class ApprovedVpnCallerRoute(
    val uid: Int,
    val packageName: String,
    val signer: String,
    val route: VpnRoute,
    val lockdown: Boolean,
)

/** A device-wide default alone is never a grant to retrieve route state.
 * Equality of the freshly resolved and actually applied policies ensures a
 * pending change, replaced app, changed UID or failed rebuild cannot be
 * presented as the current rule. Readiness is independently supplied by the
 * running service, not by an app or a persisted settings flag. */
internal fun approvedVpnCallerRoute(
    policy: VpnProfileSettings?,
    applied: ResolvedVpnSettings?,
    callerUid: Int,
    callerPackages: List<String>,
    sharedUid: Boolean,
    ready: Boolean,
    lockdown: Boolean,
    identity: (String) -> VpnAppIdentity?,
): ApprovedVpnCallerRoute? {
    if (!ready || policy?.enabled != true || applied == null ||
        callerUid <= 0 || sharedUid) return null
    val packageName = callerPackages.singleOrNull()?.takeIf { it.isNotBlank() } ?: return null
    val current = identity(packageName) ?: return null
    if (current.uid != callerUid || !Regex("[0-9a-f]{64}").matches(current.signer) ||
        current.signer.all { it == '0' }) return null
    val rule = policy.rules.singleOrNull { it.packageName == packageName &&
        it.signer == current.signer } ?: return null
    if (packageName !in applied.packages || applied.rules[callerUid] != rule.route ||
        applied.approvedApps[packageName] != current) return null
    val fresh = runCatching { resolveVpnSettings(policy, identity) }.getOrNull() ?: return null
    if (fresh != applied) return null
    // Android lockdown and per-app allowlists cannot be combined by this service.
    if (lockdown && !applied.deviceWide) return null
    return ApprovedVpnCallerRoute(callerUid, packageName, current.signer, rule.route, lockdown)
}
