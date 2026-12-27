# Approved app VPN route observation v1

The read-only route observation endpoint is separate from the Android
`VpnService` and from remote job/owner enrollment. It has no command to
start/stop the VPN, configure routes, open sockets, issue grants or invoke
models. It never accepts a caller-selected package, profile, UID or signer.

The synchronous incoming Binder stack captures Android UID and current
installation identity against the explicitly user-configured signer rule
using the existing `IncomingApp` fence. The main-thread observation then
checks the same policy key, running owner, current worker, TUN, desired and
actually applied selection, native Tor-ready event and fresh signer-resolved
policy. The resolved selection now retains the approved identities (not just
UIDs) so a replaced signer on the same UID requires applying a new policy.
Implicit device-wide defaults cannot grant access to this endpoint.

The route generation is revoked before native failure/restart/revocation
handling, and rechecked at response delivery. A nonce-bound response expires
within 1.5 seconds of the actual observation, using Android elapsed realtime.
The client is independently pinned to the current Harw APK signer and checks
package, user, UID and installation identity before and after the Binder
call. It performs no automatic retries.

This is evidence that the Harw VPN service currently reports an explicitly
configured, applied route for the caller. It is not evidence that a later
WebView request cannot escape if the VPN changes; Android lockdown and
separate leak-resistant egress integration must be verified before enabling
Onion navigation. A private profile, a bound service or a persisted settings
flag does not establish anonymity.

## Verification so far

- Pure policy checks and actual Parcel wire round-trip/negative tests passed
  in an Android SDK 35 surrogate consumer, 3 policy and 3 wire tests.
- Browser Kotlin client and settings integration compiled with the shared
  wire/client source. Missing/invalid/unavailable owner pin denies bind.
- The Harw Android owner service and manifest integration are source work:
  full SDK 37.1 Harw app compilation and physical-device Binder and VPN
  behavior remain outstanding. No production route or account was contacted.
