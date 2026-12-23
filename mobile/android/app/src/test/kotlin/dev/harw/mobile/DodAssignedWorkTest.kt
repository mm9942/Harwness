package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDefenseAssignment
import uniffi.harw_mobile_ffi.MobileDefenseDuty as Duty
import uniffi.harw_mobile_ffi.MobileDefenseEvidence as Evidence
import uniffi.harw_mobile_ffi.MobileDefenseGrant
import uniffi.harw_mobile_ffi.MobileDefenseProcessor
import uniffi.harw_mobile_ffi.MobileDefenseResult
import uniffi.harw_mobile_ffi.MobileDefenseScope
import uniffi.harw_mobile_ffi.MobileDefenseWorkKind as WorkKind
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodAssignmentDetail
import uniffi.harw_mobile_ffi.MobileDodCandidateState
import uniffi.harw_mobile_ffi.MobileDodPrior
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

class DodAssignedWorkTest {
    private val finding = MobileDodAssignedIncident(
        "finding", "ab".repeat(32), "egress-flow", "instance", "Emily", "cd".repeat(32), 11uL, "sentinel", 9uL,
        1uL, 3uL, 12L, MobileDodAssignmentAdvice.AWAITING_OWNER, null,
    )

    private fun row(
        duties: List<Duty> = emptyList(), rules: List<String> = listOf("egress-flow"), classes: List<String> = emptyList(),
        revision: ULong? = 3uL, model: Boolean = false,
    ) = MobileDefenseAssignment(
        reference = "row", revision = 7uL,
        scope = MobileDefenseScope(rules = rules, classes = classes, sources = emptyList()),
        limits = null,
        processor = if (model) MobileDefenseProcessor("route", "model", "destination") else null,
        expiresAt = null,
        grant = MobileDefenseGrant(duties = duties, expiresAt = null, revision = revision),
    )

    private fun view(vararg rows: MobileDefenseAssignment) = MobileDefenseResult.View(
        assignments = rows.toList(), rules = emptyList(), classes = emptyList(), sources = emptyList(),
        processors = emptyList(), humanOnly = emptyList(), writable = true,
    )

    @Test
    fun onlyOneAssignmentWithTheSameGrantAndRuleIsUsed() {
        val byRule = row()
        assertEquals(byRule, defenseWorkRow(view(byRule), finding))
        val byClass = row(rules = emptyList(), classes = listOf("egress"))
        assertEquals(byClass, defenseWorkRow(view(byClass), finding))
        assertNull(defenseWorkRow(view(row(rules = listOf("structure-drift"))), finding))
        assertNull(defenseWorkRow(view(row(rules = emptyList(), classes = listOf("endpoint"))), finding))
        assertNull(defenseWorkRow(view(row(revision = 4uL)), finding))
        assertNull(defenseWorkRow(view(row(revision = null)), finding))
        assertNull(defenseWorkRow(view(byRule.copy(grant = null)), finding))
        assertNull(defenseWorkRow(view(byRule, byClass), finding))
        assertNull(defenseWorkRow(view(), finding))
        // An unknown rule belongs to no class.
        assertNull(defenseWorkRow(view(byClass), finding.copy(rule = "future-rule")))
    }

    @Test
    fun everyKindOfWorkNeedsItsDuty() {
        val expected = mapOf(
            Duty.ORIENT to listOf(WorkKind.Assess),
            Duty.RECOMMEND to listOf(WorkKind.Recommend),
            Duty.ANALYZE to listOf(WorkKind.Analyze),
            Duty.CUSTODY to listOf(
                WorkKind.Collect(Evidence.FINDING_RECORD), WorkKind.Collect(Evidence.DEFENSE_AUDIT),
            ),
        )
        for (duty in Duty.entries) {
            val granted = row(listOf(duty), model = true)
            assertEquals(duty.name, expected[duty].orEmpty(), defenseWorkKinds(granted))
            assertEquals(duty.name, duty == Duty.ORIENT || duty == Duty.RECOMMEND, defenseMayReview(granted))
        }
        // Without a model nobody could assess it, but another assistant still can.
        assertTrue(defenseWorkKinds(row(listOf(Duty.ORIENT))).isEmpty())
        assertTrue(defenseMayReview(row(listOf(Duty.ORIENT))))
        val withdrawn = row(model = true).copy(grant = null)
        assertTrue(defenseWorkKinds(withdrawn).isEmpty())
        assertFalse(defenseMayReview(withdrawn))
    }

    @Test
    fun anOlderServerARefusalAndALostAnswerDiffer() {
        assertEquals(R.string.uia_defense_work_not_available, defenseWorkNotice(Status.UNSUPPORTED, false))
        assertEquals(R.string.uia_defense_work_refused, defenseWorkNotice(Status.DENIED, false))
        assertEquals(R.string.uia_defense_not_shared, defenseWorkNotice(Status.REVOKED, false))
        assertEquals(R.string.uia_defense_work_lost, defenseWorkNotice(Status.UNCONFIRMED, true))
        assertEquals(managementNotice(Status.UNAVAILABLE, null), defenseWorkNotice(Status.UNAVAILABLE, false))
    }

    @Test
    fun theFindingIsPassedOnUnchanged() {
        val sent = finding.defenseFinding()
        assertEquals(finding.findingId, sent.findingId)
        assertEquals(finding.sentinel, sent.sentinel)
        assertEquals(finding.sequence, sent.sequence)
        assertEquals(finding.recordDigest, sent.recordDigest)
        assertEquals(finding.rule, sent.rule)
        assertEquals(finding.grantRevision, sent.grantRevision)
    }

    @Test
    fun aServerThatDoesNotReportStoredWorkLeavesItUnknown() {
        val detail = MobileDodAssignmentDetail(
            "sentinel", 9uL, 8L, MobileDodCandidateState.NoneStored, emptyList(), emptyList(), false, emptyList(),
            MobileDodPrior.NotGranted,
        )
        assertNull(detail.work)
    }
}
