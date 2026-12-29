package dev.harw.mobile

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class HarwOperationLifetimeTest {
    @Test fun cancellationBetweenProbeAndCommitPreventsWrite() {
        val lifetime = HarwOperationLifetime({}, {})
        var writes = 0
        lifetime.whileActive({ error("unexpected rejection") }) {
            lifetime.cancel()
            assertFalse(lifetime.commitIfActive { writes++; true })
        }
        assertEquals(0, writes)
        lifetime.close()
    }

    @Test fun commitAndCancellationShareOneLinearizationPoint() {
        val events = java.util.Collections.synchronizedList(mutableListOf<String>())
        val lifetime = HarwOperationLifetime({ events.add("cancel") }, {})
        val started = java.util.concurrent.CountDownLatch(1)
        val cancel = Thread {
            started.countDown()
            lifetime.cancel()
        }
        assertTrue(lifetime.commitIfActive {
            assertTrue(Thread.holdsLock(lifetime))
            cancel.start()
            assertTrue(started.await(5, java.util.concurrent.TimeUnit.SECONDS))
            events.add("applied")
            true
        })
        cancel.join(5000)
        assertFalse(cancel.isAlive)
        assertEquals(listOf("applied", "cancel"), events)
        assertFalse(lifetime.commitIfActive { error("replayed commit") })
        lifetime.close()
    }

    @Test fun closeDuringCallDefersDisposalAndRejectsFurtherWork() {
        val events = mutableListOf<String>()
        val lifetime = HarwOperationLifetime({ events.add("cancel") }, { events.add("dispose") })
        lifetime.whileActive({ error("unexpected rejection") }) {
            lifetime.close()
            lifetime.close()
            assertEquals(listOf("cancel"), events)
            assertFalse(lifetime.whileActive({ false }) { true })
            events.add("return")
        }
        lifetime.cancel()
        assertEquals(listOf("cancel", "return", "dispose"), events)
    }

    @Test fun cancelledResultIsDiscarded() {
        var disposals = 0
        val lifetime = HarwOperationLifetime({}, { disposals++ })
        assertThrows(CancellationException::class.java) {
            runBlocking {
                lifetime.onIo {
                    lifetime.cancel()
                    "late"
                }
            }
        }
        assertEquals(0, disposals)
        lifetime.close()
        assertEquals(1, disposals)
    }

    @Test fun cancellationFailureStillClosesExactlyOnce() {
        var disposals = 0
        val lifetime = HarwOperationLifetime({ error("failed") }, { disposals++ })
        assertThrows(IllegalStateException::class.java) { lifetime.close() }
        lifetime.close()
        assertEquals(1, disposals)
    }
}
