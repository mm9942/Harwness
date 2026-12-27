package dev.harw.mobile

import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaLifecycleReview
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerReview
import uniffi.harw_mobile_ffi.MobilePersonalUiaPendingSend
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceipt
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsReview
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaVisit
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbench
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchCommand
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchReview

/** Main thread only. Thread names can return to an old value while native replies are delayed. */
internal class PersonalUiaMemoryReplyGuard {
    private var revision = Any()
    private var retired = false
    var thread: String? = null
        set(value) {
            if (field != value) {
                field = value
                revision = Any()
            }
        }

    fun retire() { retired = true }

    /** Transfer the reply only to the uninterrupted visit that requested it. */
    suspend fun <T> request(
        current: () -> Boolean, send: suspend () -> T, discard: (T) -> Unit,
    ): T? {
        if (retired || !current()) return null
        val requested = revision
        val reply = send()
        var accepted = false
        try {
            currentCoroutineContext().ensureActive()
            if (!retired && revision === requested && current()) {
                accepted = true
                return reply
            }
            return null
        } finally {
            if (!accepted) discard(reply)
        }
    }
}

internal class PersonalUiaAccess(
    private val visit: MobilePersonalUiaVisit,
    private val current: () -> Boolean,
    val recoveredReceipt: MobilePersonalUiaReceipt? = null,
    val recoveryTicket: Long? = null,
    val reopenedSlot: PersonalUiaReopenSlot? = null,
    val recoveredCycle: PersonalUiaSavedCycle? = null,
) {
    // A one-shot foreground request for a currently visible complete message.
    val requestedSuggestion = androidx.compose.runtime.mutableStateOf<String?>(null)

    /** Presence last read on this visit, shared by the header and the activity view. */
    val workPresence = androidx.compose.runtime.mutableStateOf<PersonalUiaWorkPresence?>(null)

    /** Entries for the next message of this visit only. */
    val memoryPicks = PersonalUiaMemoryPicks { if (current()) visit.memoryPicks() else null }

    private val memoryReplies = PersonalUiaMemoryReplyGuard()

    /** The shown named conversation. Null is the main one. It selects and grants nothing. */
    var thread: String?
        get() = memoryReplies.thread
        set(value) { memoryReplies.thread = value }

    fun presentation() = if (current()) visit.presentation() else null

    /** Functions the selected coordinator offers on this visit now. A retired visit offers none. */
    fun offeredFunctions() = if (current()) visit.offeredFunctions() else emptyList()

    /** The view of a reply while it is written. The caller closes it. Null without one. */
    fun liveReply(): uniffi.harw_mobile_ffi.MobilePersonalUiaLive? {
        if (!current()) return null
        val named = thread ?: return visit.liveReply()
        return visit.threadLiveReply(named)
    }

    /** Whether the shown page lacks the newest saved message the live view knows. */
    fun liveReplyMissing(live: uniffi.harw_mobile_ffi.MobilePersonalUiaLive): Boolean =
        current() && visit.liveReplyMissing(live)

    fun reference() = if (current()) visit.selection() else null

    private fun matchesSelection(entry: PersonalUiaEntry) = current() &&
        reference()?.use { it.sameReference(entry.reference) } == true

    fun presents(source: PersonalUiaSource?, entry: PersonalUiaEntry?): Boolean =
        entry != null && entry.nameFor(source) != null && matchesSelection(entry)

    suspend fun inbox(
        entry: PersonalUiaEntry, mark: uniffi.harw_mobile_ffi.MobilePersonalUiaInboxReview? = null,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaInbox? {
        if (!matchesSelection(entry)) return null
        val reply = if (mark == null) visit.inbox() else visit.markInboxRead(mark)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun ownerReview(
        entry: PersonalUiaEntry, command: MobilePersonalUiaOwnerCommand,
        review: MobilePersonalUiaOwnerReview?,
    ): MobilePersonalUiaOwnerPage? {
        if (command.isCloudMemoryRescan()) return memoryReplies.request(
            current = { matchesSelection(entry) },
            send = { visit.ownerReview(command, review) },
            discard = { it.review?.close() },
        )
        if (!matchesSelection(entry)) return null
        val reply = visit.ownerReview(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun defense(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileDefenseCommand,
        review: uniffi.harw_mobile_ffi.MobileDefenseReview?,
    ): uniffi.harw_mobile_ffi.MobileDefensePage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.defenseAssignment(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun contactRules(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileContactCommand,
        review: uniffi.harw_mobile_ffi.MobileContactReview?,
    ): uniffi.harw_mobile_ffi.MobileContactPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.contactRules(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun workbench(
        entry: PersonalUiaEntry, command: MobilePersonalUiaWorkbenchCommand,
        review: MobilePersonalUiaWorkbenchReview?,
    ): MobilePersonalUiaWorkbench? {
        if (!matchesSelection(entry)) return null
        val reply = visit.workbench(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun setup(entry: PersonalUiaEntry) =
        if (matchesSelection(entry)) visit.setup().takeIf { matchesSelection(entry) } else null

    suspend fun recheckSetup(entry: PersonalUiaEntry, step: uniffi.harw_mobile_ffi.MobilePersonalUiaSetupStepId) =
        if (matchesSelection(entry)) visit.recheckSetup(step).takeIf { matchesSelection(entry) } else null

    suspend fun workList(
        entry: PersonalUiaEntry, filter: uniffi.harw_mobile_ffi.MobilePersonalUiaWorkFilter?, after: String?, background: Boolean,
    ) = if (matchesSelection(entry)) visit.workPage(filter, after, background).takeIf { matchesSelection(entry) } else null

    suspend fun workDetail(entry: PersonalUiaEntry, work: String) =
        if (matchesSelection(entry)) visit.workDetail(work).takeIf { matchesSelection(entry) } else null

    suspend fun notices(
        entry: PersonalUiaEntry, unreadOnly: Boolean,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaNotices? {
        if (!matchesSelection(entry)) return null
        val reply = visit.notices(unreadOnly)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun olderNotices(
        entry: PersonalUiaEntry, review: uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeReview,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaNotices? {
        if (!matchesSelection(entry)) return null
        val reply = visit.olderNotices(review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun acknowledgeNotice(
        entry: PersonalUiaEntry, review: uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeReview, id: String,
    ) = if (matchesSelection(entry)) visit.acknowledgeNotice(review, id).takeIf { matchesSelection(entry) } else null

    /** The tools the server reports now. It changes nothing. */
    suspend fun toolInventory(
        entry: PersonalUiaEntry, surface: uniffi.harw_mobile_ffi.MobileAssistantToolSurface,
        next: uniffi.harw_mobile_ffi.MobileAssistantToolsNext?,
    ) = if (matchesSelection(entry)) visit.assistantToolInventory(surface, next).takeIf { matchesSelection(entry) } else null

    suspend fun devices(
        entry: PersonalUiaEntry, after: String?,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaDevices? {
        if (!matchesSelection(entry)) return null
        val reply = visit.devicesPage(after)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** Sends once. Null after the call leaves the outcome unknown. */
    suspend fun revokeDevice(
        entry: PersonalUiaEntry, review: uniffi.harw_mobile_ffi.MobilePersonalUiaDevicesReview, index: UInt,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaDevices? {
        if (!matchesSelection(entry)) return null
        val reply = visit.revokeDevice(review, index)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun resultDecision(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileResultDecisionCommand, review: uniffi.harw_mobile_ffi.MobileResultDecisionReview?,
    ): uniffi.harw_mobile_ffi.MobileResultDecisionPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.resultDecision(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /**
     * What to do with the saved copy of this conversation. Null means that this visit cannot tell.
     * A definite refusal is not checked against the selection again, so it is never lost.
     */
    suspend fun updateTranscript(
        previous: ByteArray?, thread: String?, name: String?,
    ): uniffi.harw_mobile_ffi.MobilePersonalUiaTranscriptStep? =
        if (current()) visit.updateTranscript(previous, thread, name) else null

    val rememberState = PersonalUiaRememberState()

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun rememberFacts(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileRememberCommand,
        review: uniffi.harw_mobile_ffi.MobileRememberReview?,
    ): uniffi.harw_mobile_ffi.MobileRememberPage? = memoryReplies.request(
        current = { matchesSelection(entry) },
        send = { visit.rememberFacts(command, review) },
        discard = { it.review?.close() },
    )

    val proposalsState = PersonalUiaProposalsState()

    /** The proposals of the shown conversation. A switch during the read gives none. */
    suspend fun proposals(entry: PersonalUiaEntry): uniffi.harw_mobile_ffi.MobileProposalsPage? {
        if (!matchesSelection(entry)) return null
        val named = thread
        val reply = if (named == null) visit.proposals() else visit.threadProposals(named)
        if (matchesSelection(entry) && thread == named) return reply
        reply.list?.close()
        return null
    }

    fun proposalsBelow(list: uniffi.harw_mobile_ffi.MobileProposalList, message: String): List<String> =
        if (current()) visit.proposalsBelow(list, message) else emptyList()

    fun proposalSource(list: uniffi.harw_mobile_ffi.MobileProposalList, id: String): String? =
        if (current()) visit.proposalSource(list, id) else null

    /** Changes nothing. */
    suspend fun previewProposal(
        entry: PersonalUiaEntry, list: uniffi.harw_mobile_ffi.MobileProposalList, id: String,
        decision: uniffi.harw_mobile_ffi.MobileProposalDecision,
    ): uniffi.harw_mobile_ffi.MobileProposalAnswer? {
        if (!matchesSelection(entry)) return null
        val reply = visit.previewProposal(list, id, decision)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.close()
        return null
    }

    /** Null after the call leaves the outcome of the decision unknown. */
    suspend fun decideProposal(
        entry: PersonalUiaEntry, review: uniffi.harw_mobile_ffi.MobileProposalReview,
    ): uniffi.harw_mobile_ffi.MobileProposalAnswer? {
        if (!matchesSelection(entry)) return null
        val reply = visit.decideProposal(review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.close()
        return null
    }

    fun followsProposal(request: uniffi.harw_mobile_ffi.MobileProposalRequest) = current() && visit.followsProposal(request)

    suspend fun proposalStatus(
        entry: PersonalUiaEntry, request: uniffi.harw_mobile_ffi.MobileProposalRequest,
    ): uniffi.harw_mobile_ffi.MobileProposalAnswer? {
        if (!matchesSelection(entry)) return null
        val reply = visit.proposalStatus(request)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.takeIf { it !== request }?.close()
        return null
    }

    val workControlState = PersonalUiaWorkControlState()

    fun followsWorkControl(request: uniffi.harw_mobile_ffi.MobileWorkControlRequest) = current() && visit.followsWorkControl(request)

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun workControl(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileWorkControlCommand, review: uniffi.harw_mobile_ffi.MobileWorkControlReview?,
    ): uniffi.harw_mobile_ffi.MobileWorkControlPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.workControl(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.close()
        return null
    }

    suspend fun workControlReceipt(entry: PersonalUiaEntry, request: uniffi.harw_mobile_ffi.MobileWorkControlRequest): uniffi.harw_mobile_ffi.MobileWorkControlPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.workControlReceipt(request)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.let { if (it !== request) it.close() }
        return null
    }

    val sessionsState = PersonalUiaSessionsState()

    fun followsAssistantSession(request: uniffi.harw_mobile_ffi.MobileAssistantSessionRequest) = current() && visit.followsAssistantSession(request)

    /** A change saved by an earlier run of the app. Null if it does not belong to this assistant. */
    fun restoreAssistantSession(document: String): uniffi.harw_mobile_ffi.MobileAssistantSessionRequest? =
        if (current()) visit.restoreAssistantSession(document) else null

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun assistantSessions(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileAssistantSessionsCommand,
        review: uniffi.harw_mobile_ffi.MobileAssistantSessionsReview?,
    ): uniffi.harw_mobile_ffi.MobileAssistantSessionsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.assistantSessions(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.close()
        return null
    }

    suspend fun assistantSessionReceipt(
        entry: PersonalUiaEntry, request: uniffi.harw_mobile_ffi.MobileAssistantSessionRequest,
    ): uniffi.harw_mobile_ffi.MobileAssistantSessionsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.assistantSessionReceipt(request)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.let { if (it !== request) it.close() }
        return null
    }

    fun followsApproval(request: uniffi.harw_mobile_ffi.MobileWorkApprovalRequest) = current() && visit.followsApproval(request)

    fun approvalRequest(review: uniffi.harw_mobile_ffi.MobileWorkApprovalsReview, index: UInt): uniffi.harw_mobile_ffi.MobileWorkApprovalRequest? =
        if (current()) visit.approvalRequest(review, index) else null

    /** Null after the call leaves the outcome of an answer unknown. */
    suspend fun approvals(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileWorkApprovalsCommand,
        review: uniffi.harw_mobile_ffi.MobileWorkApprovalsReview?,
    ): uniffi.harw_mobile_ffi.MobileWorkApprovalsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.approvals(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.close()
        return null
    }

    suspend fun approvalState(entry: PersonalUiaEntry, request: uniffi.harw_mobile_ffi.MobileWorkApprovalRequest): uniffi.harw_mobile_ffi.MobileWorkApprovalsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.approvalState(request)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.request?.let { if (it !== request) it.close() }
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun provisioning(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileProvisioningCommand,
        review: uniffi.harw_mobile_ffi.MobileProvisioningReview?,
    ): uniffi.harw_mobile_ffi.MobileProvisioningPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.provisioning(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun topics(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileTopicsCommand,
        review: uniffi.harw_mobile_ffi.MobileTopicsReview?,
    ): uniffi.harw_mobile_ffi.MobileTopicsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.researchTopics(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun watches(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileWatchesCommand,
        review: uniffi.harw_mobile_ffi.MobileWatchesReview?,
    ): uniffi.harw_mobile_ffi.MobileWatchesPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.watches(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun policy(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobilePolicyCommand,
        review: uniffi.harw_mobile_ffi.MobilePolicyReview?,
    ): uniffi.harw_mobile_ffi.MobilePolicyPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.policy(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun teams(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileTeamsCommand,
        review: uniffi.harw_mobile_ffi.MobileTeamsReview?,
    ): uniffi.harw_mobile_ffi.MobileTeamsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.teams(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        reply.back?.close()
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun personaEditor(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobilePersonaCommand,
        review: uniffi.harw_mobile_ffi.MobilePersonaReview?,
    ): uniffi.harw_mobile_ffi.MobilePersonaPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.personaEditor(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** A local storage key, never a grant. */
    fun conversationOwner(): String? = if (current()) visit.conversationOwner() else null

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun threads(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileThreadsCommand,
        review: uniffi.harw_mobile_ffi.MobileThreadsReview?,
    ): uniffi.harw_mobile_ffi.MobileThreadsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.conversationThreads(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun rememberThread(entry: PersonalUiaEntry, thread: String?): MobilePersonalUiaSettingsStatus =
        if (matchesSelection(entry)) visit.rememberThread(thread) else MobilePersonalUiaSettingsStatus.REFRESH_REQUIRED

    /** Null after the call leaves the outcome of a start unknown. */
    suspend fun assistantProjects(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileAssistantProjectsCommand,
    ): uniffi.harw_mobile_ffi.MobileAssistantProjectsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.assistantProjects(command)
        return reply.takeIf { matchesSelection(entry) }
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun chatSettings(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileChatSettingsCommand,
        review: uniffi.harw_mobile_ffi.MobileChatSettingsReview?,
    ): uniffi.harw_mobile_ffi.MobileChatSettingsPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.chatSettings(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    /** Null after the call leaves the outcome of a change unknown. */
    suspend fun learningControl(
        entry: PersonalUiaEntry, command: uniffi.harw_mobile_ffi.MobileLearningCommand,
        review: uniffi.harw_mobile_ffi.MobileLearningReview?,
    ): uniffi.harw_mobile_ffi.MobileLearningPage? {
        if (!matchesSelection(entry)) return null
        val reply = visit.learningControl(command, review)
        if (matchesSelection(entry)) return reply
        reply.review?.close()
        return null
    }

    suspend fun permissions(entry: PersonalUiaEntry) =
        if (matchesSelection(entry)) visit.permissions().takeIf { matchesSelection(entry) } else null

    suspend fun lifecycle(entry: PersonalUiaEntry) =
        if (matchesSelection(entry)) visit.lifecycle().let {
            if (matchesSelection(entry)) it else {
                it.review?.close()
                null
            }
        } else null

    suspend fun applyLifecycle(entry: PersonalUiaEntry, review: MobilePersonalUiaLifecycleReview, pause: Boolean) =
        if (matchesSelection(entry)) visit.applyLifecycle(review, pause)
        else MobilePersonalUiaSettingsStatus.REFRESH_REQUIRED

    /** Only new work. The review is single-use and shared with [applyLifecycle]. */
    suspend fun applyWorkIntake(entry: PersonalUiaEntry, review: MobilePersonalUiaLifecycleReview, pause: Boolean) =
        if (matchesSelection(entry)) visit.applyWorkIntake(review, pause)
        else MobilePersonalUiaSettingsStatus.REFRESH_REQUIRED

    suspend fun modelSettings(entry: PersonalUiaEntry) =
        if (matchesSelection(entry)) visit.modelSettings().let {
            if (matchesSelection(entry)) it else {
                it.review?.close()
                null
            }
        } else null

    suspend fun applyModelSettings(entry: PersonalUiaEntry, review: MobilePersonalUiaSettingsReview, index: UInt) =
        if (matchesSelection(entry)) visit.applyModelSettings(review, index)
        else MobilePersonalUiaSettingsStatus.REFRESH_REQUIRED

    suspend fun personaRevision(entry: PersonalUiaEntry): ULong? {
        fun matches() = presentation()?.availability == MobilePersonalUiaAvailability.AVAILABLE &&
            reference()?.use { it.sameReference(entry.reference) } == true
        if (!matches()) return null
        return visit.personaRevision().takeIf { matches() }
    }

    fun importActivity(document: ByteArray) = if (current()) visit.importActivity(document) else null

    suspend fun activity(reference: MobilePersonalUiaActivityReference) =
        if (current()) visit.readActivity(reference).takeIf { current() } else null

    suspend fun history(
        older: Boolean, interactive: Boolean, slot: Any, alertEvent: String? = null,
    ): PersonalUiaHistoryView? {
        var succeeded = false
        try {
            if (!current()) return null
            if (alertEvent != null && (interactive || older)) return null
            val named = thread
            // A named conversation has neither alerts nor a read-only page.
            if (named != null && (!interactive || alertEvent != null)) return null
            if (!interactive) {
                val page = if (alertEvent != null) visit.alertHistory(alertEvent) else visit.history(older)
                if (!current() || visit.presentation() == null) return null
                succeeded = true
                return PersonalUiaHistoryView(page, interactive, null, slot)
            }
            val page = if (named != null) visit.threadConversation(named, older) else visit.conversation(older)
            if (!current() || visit.presentation() == null) return null
            val permit = if (!older && page.canSubmit && canSubmitNow()) {
                PersonalUiaComposerPermit(choiceSupported = page.choiceSupported)
            } else null
            succeeded = true
            return PersonalUiaHistoryView(page.history, interactive, permit, slot)
        } finally {
            if (!succeeded) retire()
        }
    }

    suspend fun historyPart(continuation: String, interactive: Boolean): MobilePersonalUiaMessage? {
        if (!current()) return null
        return visit.historyPart(continuation, interactive).takeIf { current() && visit.presentation() != null }
    }

    /** Recreating a foreground visit never brings back a preview or a start proof. */
    fun reopenCycle(entry: PersonalUiaEntry, page: PersonalUiaHistoryView): PersonalUiaCycle? {
        val sender = entry.completedReceipt ?: return null
        val text = page.verifiedCycleRequest(entry.slot) { candidate ->
            current() && visit.resumeCycleRequest(sender.handle, candidate)
        } ?: return null
        return PersonalUiaCycle(sender, text, ::discardCycle)
    }

    fun canPreviewCycle(receipt: MobilePersonalUiaReceipt): Boolean =
        current() && visit.canPreviewCycle(receipt)

    suspend fun previewCycle(receipt: MobilePersonalUiaReceipt): PersonalUiaCycleOffer<MobilePersonalUiaActivityReference> {
        check(canPreviewCycle(receipt))
        val preview = visit.cycleStartPreview(receipt)
        return PersonalUiaCycleOffer(
            preview.previewId, preview.activity, preview.activityDocument,
            preview.readTargets, preview.checks, preview.tokenBudget,
            preview.dueAt, preview.expiresAt, preview.validUntil,
        )
    }

    suspend fun startCycle(id: String) = if (current()) visit.cycleStartConfirm(id) else error("Visit retired")

    fun discardCycle(id: String) = visit.discardCycleStartPreview(id)

    fun canSubmitNow(): Boolean = current() && visit.canSubmit()

    /** A connection that cannot carry the choice refuses it. The message never leaves without it. */
    fun prepareSubmit(
        text: String,
        choice: PersonalUiaTurnChoice,
        files: List<uniffi.harw_mobile_ffi.MobilePersonalUiaFile> = emptyList(),
    ): MobilePersonalUiaPendingSend? = when {
        !canSubmitNow() -> null
        files.isNotEmpty() -> visit.prepareSubmitWithFiles(text, choice.purpose, choice.restriction, files)
        choice.isDefault -> visit.prepareSubmit(text)
        else -> visit.prepareSubmitWith(text, choice.purpose, choice.restriction)
    }

    /** What the server and the selected model take. It sends no file. */
    suspend fun fileOffer() = if (current()) visit.fileOffer().takeIf { current() } else null

    suspend fun uploadFile(file: uniffi.harw_mobile_ffi.MobilePersonalUiaFile) =
        if (current()) visit.uploadFile(file) else null

    /** One attempt. False claims nothing. */
    suspend fun discardFile(file: uniffi.harw_mobile_ffi.MobilePersonalUiaFile): Boolean =
        current() && visit.discardFile(file)

    suspend fun readFile(files: uniffi.harw_mobile_ffi.MobilePersonalUiaMessageFiles, index: UInt) =
        if (current()) visit.readMessageFile(files, index).takeIf { current() } else null

    fun retire() {
        memoryReplies.retire()
        requestedSuggestion.value = null
        workPresence.value = null
        memoryPicks.clear()
        rememberState.clear()
        visit.retire()
    }
}
