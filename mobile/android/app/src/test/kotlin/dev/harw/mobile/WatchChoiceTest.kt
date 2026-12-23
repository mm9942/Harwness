package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileProjectMemoryBadge
import uniffi.harw_mobile_ffi.MobileProjectMemoryState
import uniffi.harw_mobile_ffi.MobileProjectPage
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.MobileShareInfo
import uniffi.harw_mobile_ffi.MobileShareMode
import uniffi.harw_mobile_ffi.MobileTier
import uniffi.harw_mobile_ffi.MobileWatchSource as WatchSource
import uniffi.harw_mobile_ffi.MonitorGap
import uniffi.harw_mobile_ffi.MonitorJob
import uniffi.harw_mobile_ffi.MonitorSession
import uniffi.harw_mobile_ffi.MonitorSnapshot

class WatchChoiceTest {
    private fun session(id: String, title: String?) = MonitorSession(
        sessionId = id, title = title, state = MobileSessionState.RUNNING, updatedMs = null, model = null,
    )

    private fun job(id: String, chat: String?) = MonitorJob(
        workId = id, kind = "agent", state = "queued", sessionId = chat, submittedMs = 1uL, startedMs = null,
    )

    private fun snapshot(
        vararg gaps: MonitorGap, sessions: List<MonitorSession> = emptyList(), jobs: List<MonitorJob>? = emptyList(),
    ) = MonitorSnapshot(sessions = sessions, jobs = jobs, gaps = gaps.toList(), checkedMs = 1uL)

    private fun project(
        key: String, label: String = "Garden", hint: String? = null, memory: MobileProjectMemoryState? = null,
    ) = MobileProject(
        projectKey = key, label = label, pathHint = hint, sessionCount = 3u, activeCount = 1u,
        lastActivity = "2026-12-01T10:00:00Z", memory = memory?.let { MobileProjectMemoryBadge(it) },
    )

    private fun page(vararg projects: MobileProject, next: String? = null, legacy: Boolean = false) = MobileProjectPage(
        projects = projects.toList(), nextCursor = next,
        share = MobileShareInfo(MobileShareMode.OFF, MobileTier.OPERATOR), legacy = legacy,
    )

    private fun WatchChoiceRead.listed() = this as WatchChoiceRead.Listed

    @Test
    fun aShortenedChatListIsMarked() {
        for (gap in listOf(MonitorGap.SESSIONS_TRUNCATED, MonitorGap.LEGACY_SESSIONS)) {
            assertTrue("$gap", watchChats(snapshot(gap)).listed().partial)
        }
        assertFalse(watchChats(snapshot()).listed().partial)
        assertFalse(watchChats(snapshot(MonitorGap.JOBS_TRUNCATED)).listed().partial)

        val rows = watchChats(snapshot(sessions = listOf(session("a", "Title"), session("b", " ")))).listed().rows
        assertEquals(listOf("a", "b"), rows.map { it.id })
        assertEquals(listOf("Title", null), rows.map { it.title })
        assertEquals(MobileSessionState.RUNNING, rows.first().state)
    }

    @Test
    fun unreadJobsAreNotAnEmptyList() {
        assertSame(WatchChoiceRead.NoList, watchJobs(snapshot(MonitorGap.JOBS_UNSUPPORTED, jobs = null)))
        assertSame(WatchChoiceRead.Failed, watchJobs(snapshot(MonitorGap.JOBS_UNAVAILABLE, jobs = null)))
        assertSame(WatchChoiceRead.Failed, watchJobs(snapshot(jobs = null)))

        val none = watchJobs(snapshot()).listed()
        assertTrue(none.rows.isEmpty())
        assertFalse(none.partial)
        assertTrue(watchJobs(snapshot(MonitorGap.JOBS_TRUNCATED)).listed().partial)
        assertFalse(watchJobs(snapshot(MonitorGap.SESSIONS_TRUNCATED)).listed().partial)
    }

    @Test
    fun aJobHasOnlyTheTitleOfItsOwnChat() {
        val rows = watchJobs(
            snapshot(
                sessions = listOf(session("a", "Title"), session("b", " ")),
                jobs = listOf(job("one", "a"), job("two", "b"), job("three", "elsewhere"), job("four", null)),
            ),
        ).listed().rows
        assertEquals(listOf("one", "two", "three", "four"), rows.map { it.id })
        assertEquals(listOf("Title", null, null, null), rows.map { it.title })
        assertEquals("agent", rows.first().jobKind)
        assertEquals("queued", rows.first().jobState)
        // The state of the chat is not the state of its job.
        assertNull(rows.first().state)
    }

    @Test
    fun onlyProjectsTheHostAcceptsAreOffered() {
        val refused = MobileProjectMemoryState.entries.filter { it != MobileProjectMemoryState.ORDINARY }
        val rows = watchProjects(
            listOf(
                project(NoProjectKey), project("plain", hint = "~/garden"),
                project("ordinary", label = " ", hint = " ", memory = MobileProjectMemoryState.ORDINARY),
                project("plain"),
            ) + refused.map { project(it.name, memory = it) },
        )
        assertEquals(listOf("plain", "ordinary"), rows.map { it.id })
        assertEquals(listOf("Garden", "ordinary"), rows.map { it.title })
        assertEquals(listOf("~/garden", null), rows.map { it.hint })
        assertEquals(3u, rows.first().chats)
        assertEquals(1u, rows.first().active)
    }

    @Test
    fun projectPagesAreBoundedAndAnOlderHostHasNone() {
        val asked = mutableListOf<String?>()
        val complete = watchProjectPages { cursor ->
            asked += cursor
            if (cursor == null) page(project("one"), next = "more") else page(project("two"))
        }.listed()
        assertEquals(listOf("one", "two"), complete.rows.map { it.id })
        assertFalse(complete.partial)
        assertEquals(listOf(null, "more"), asked)

        var reads = 0
        val repeated = watchProjectPages {
            reads++
            page(project("one"), next = "again")
        }.listed()
        assertEquals(2, reads)
        assertEquals(1, repeated.rows.size)
        assertTrue(repeated.partial)

        reads = 0
        val endless = watchProjectPages {
            reads++
            page(project("p$reads"), next = "c$reads")
        }.listed()
        assertEquals(8, reads)
        assertEquals(8, endless.rows.size)
        assertTrue(endless.partial)

        assertSame(WatchChoiceRead.NoList, watchProjectPages { page(project("one"), legacy = true) })
        assertSame(
            WatchChoiceRead.NoList,
            watchProjectPages { cursor -> page(project("one"), next = "more", legacy = cursor != null) },
        )
    }

    @Test
    fun onlyAListedEntryCanBeChosen() {
        val ready = WatchListing.Ready(listOf(WatchChoice("chat", "Title")), partial = true, node = "worker")
        assertEquals(WatchSource.Session("worker", "chat"), watchSource(WatchKind.SESSION, "chat", "", ready))
        assertNull(watchSource(WatchKind.SESSION, "other", "", ready))
        for (listing in listOf(WatchListing.Loading, WatchListing.Failed, WatchListing.Old)) {
            assertNull(watchSource(WatchKind.SESSION, "chat", "", listing))
        }
        // Only a host without such a list lets the owner type an id.
        assertEquals(
            WatchSource.Session(null, "chat"), watchSource(WatchKind.SESSION, "chat", "", WatchListing.NoList),
        )
    }

    @Test
    fun aWatchCountsOnlyForThisServer() {
        val chat = MonitorWatchSubject.Chat("id", null)
        val garden = MonitorWatchSubject.Project("id", "Garden")
        for (subject in listOf(chat, garden)) {
            for (node in listOf(null, "server")) assertTrue(subject.isWatched(subject.source(node), "server"))
            assertFalse(subject.isWatched(subject.source("other"), "server"))
        }
        assertFalse(chat.isWatched(WatchSource.Session(null, "different"), "server"))
        // The same id of another kind.
        assertFalse(chat.isWatched(garden.source(null), "server"))
        assertFalse(garden.isWatched(chat.source(null), "server"))
    }
}
