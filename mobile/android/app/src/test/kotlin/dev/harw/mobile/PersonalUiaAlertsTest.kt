package dev.harw.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.ServerProfile

class PersonalUiaAlertsTest {
    private val source = PersonalUiaSource(
        ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin"),
        SessionProfileVisit("source", 0), 7L, "phone",
    )
    private val slot = Any()
    private val scope = "1".repeat(64)
    private val baseline = "2".repeat(64)
    private val next = "3".repeat(64)

    @Test
    fun grantLifetimeAccountsForTheFullRoundTripAndClockRegression() {
        assertTrue(remainingPersonalUiaGrant(100L, 1000uL, 110L) == 990L)
        assertTrue(remainingPersonalUiaGrant(100L, 1000uL, 1100L) == 0L)
        assertTrue(remainingPersonalUiaGrant(100L, 1000uL, 99L) == 0L)
        assertTrue(remainingPersonalUiaGrant(0L, ULong.MAX_VALUE, 0L) == Long.MAX_VALUE)
        val consent = PersonalUiaAlertConsent()
        assertFalse(consent.start(source, slot, MobilePersonalUiaAlert(Status.READY, scope, null, 10uL), 100L, 110L))
    }

    @Test
    fun onlyAValidExplicitlyReviewedScopeCanStartAnObservation() {
        val consent = PersonalUiaAlertConsent()
        assertFalse(consent.start(source, slot, MobilePersonalUiaAlert(Status.UNSUPPORTED, null, null, 0uL), 100L, 110L))
        assertFalse(consent.start(source, slot, MobilePersonalUiaAlert(Status.READY, "invalid", null, 90_000uL), 100L, 110L))
        assertTrue(consent.start(source, slot, MobilePersonalUiaAlert(Status.READY, scope, baseline, 90_000uL), 100L, 110L))
        val watch = checkNotNull(consent.enabled.value)
        assertFalse(consent.start(source, slot, MobilePersonalUiaAlert(Status.READY, scope, baseline, 90_000uL), 100L, 110L))
        assertFalse(watch.matches(source.copy(generation = 8L), slot))
        assertFalse(watch.matches(source.copy(deviceNodeId = "other"), slot))
        assertFalse(watch.matches(source, Any()))
        assertTrue(watch.matches(source, slot))
        assertNull(consent.reconcile(watch, MobilePersonalUiaAlert(Status.READY, scope, baseline, 90_000uL)))
        val newMessage = MobilePersonalUiaAlert(Status.READY, scope, next, 90_000uL)
        val visit = checkNotNull(consent.reconcile(watch, newMessage))
        assertSame(visit, consent.reconcile(watch, newMessage))
        val replaced = checkNotNull(consent.reconcile(watch, newMessage.copy(eventDigest = "4".repeat(64))))
        assertNotSame(visit, replaced)
        assertNull(consent.reconcile(watch, newMessage.copy(eventDigest = null)))
        assertNull(consent.latest)
        assertSame(watch, consent.enabled.value)
    }

    @Test
    fun aMissingBaselineReportsWhatIsAlreadyUnread() {
        val unread = MobilePersonalUiaAlert(Status.READY, scope, next, 90_000uL)
        val seen = PersonalUiaAlertConsent()
        assertTrue(seen.start(source, slot, unread, 100L, 110L))
        assertNull(seen.reconcile(checkNotNull(seen.enabled.value), unread))
        assertNull(seen.latest)

        val consent = PersonalUiaAlertConsent()
        assertTrue(consent.start(source, slot, unread, 100L, 110L, baseline = null))
        val watch = checkNotNull(consent.enabled.value)
        assertNull(watch.baseline)
        val visit = checkNotNull(consent.reconcile(watch, unread))
        assertTrue(visit.event == next && !visit.notices)
        assertSame(visit, consent.reconcile(watch, unread))
        // Read elsewhere.
        assertNull(consent.reconcile(watch, unread.copy(eventDigest = null)))
        assertNull(consent.latest)
        assertSame(watch, consent.enabled.value)
    }

    @Test
    fun anotherGrantRevokesOldLinksAndLateCallbacksCannotRearmTheObserver() {
        val consent = PersonalUiaAlertConsent()
        val initial = MobilePersonalUiaAlert(Status.READY, scope, null, 90_000uL)
        val event = initial.copy(eventDigest = next)
        assertTrue(consent.start(source, slot, initial, 100L, 110L))
        val watch = checkNotNull(consent.enabled.value)
        val visit = checkNotNull(consent.reconcile(watch, event))
        val uri = personalUiaAlertLinks.issue(Unit, visit)
        assertFalse(uri.contains(scope) || uri.contains(next) || uri.contains(source.deviceNodeId))
        assertNull(consent.reconcile(watch, event.copy(scopeDigest = "4".repeat(64))))
        assertNull(consent.enabled.value)
        assertNull(personalUiaAlertLinks.consume(uri))
        assertTrue(consent.start(source, slot, initial, 100L, 110L))
        val fresh = checkNotNull(consent.enabled.value)
        assertNotSame(watch, fresh)
        assertNull(consent.reconcile(watch, event))
        consent.stop(watch)
        assertSame(fresh, consent.enabled.value)
        assertNull(consent.reconcile(fresh, MobilePersonalUiaAlert(Status.REVOKED, null, null, 0uL)))
        assertNull(consent.enabled.value)
    }

    @Test
    fun onlyTheReservedEndCountsAsPermanent() {
        assertTrue(personalUiaGrantPermanent("9999-12-30T22:00:00.999999999Z"))
        assertFalse(personalUiaGrantPermanent("9999-12-30T21:59:59Z"))
        assertFalse(personalUiaGrantPermanent("2027-01-01T10:00:00Z"))
        assertFalse(personalUiaGrantPermanent(""))
        assertFalse(personalUiaGrantPermanent("never"))
    }
}
