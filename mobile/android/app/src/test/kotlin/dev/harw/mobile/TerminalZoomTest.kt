package dev.harw.mobile

import junit.framework.TestCase
import uniffi.harw_mobile_ffi.MobileTerminalRow
import uniffi.harw_mobile_ffi.MobileTerminalRowChange
import uniffi.harw_mobile_ffi.MobileTerminalScreenUpdate

class TerminalZoomTest : TestCase() {
    fun testSpreadAndPinchMoveInOppositeDirectionsFromBaseline() {
        assertEquals(100, TerminalDefaultZoom)
        assertEquals(12f, terminalFontSize(TerminalDefaultZoom), 0.001f)
        val spread = TerminalPinch(TerminalDefaultZoom)
        assertEquals(125, spread.update(1.25f))
        assertEquals(100, spread.update(0.8f))
        assertEquals(80, TerminalPinch(TerminalDefaultZoom).update(0.8f))
    }

    fun testSmallDeltasAccumulateAndTheGestureReversesAtEachLimit() {
        val pinch = TerminalPinch(100)
        assertEquals(100, pinch.update(1.01f))
        assertEquals(100, pinch.update(1.01f))
        assertEquals(105, pinch.update(1.01f))
        assertEquals(TerminalMaxZoom, pinch.update(100f))
        assertEquals(180, pinch.update(0.9f))
        assertEquals(TerminalMinZoom, pinch.update(0.01f))
        assertEquals(70, pinch.update(1.08f))
        assertEquals(70, pinch.update(Float.NaN))
        assertEquals(70, pinch.update(0f))
    }

    fun testNewPinchReturnsOnlyAChangeFromItsDisplayedStartingZoom() {
        val pinch = TerminalPinch(100)
        assertNull(pinch.changedPercent)
        assertEquals(125, pinch.update(1.25f))
        assertEquals(125, pinch.changedPercent)
        assertEquals(100, pinch.update(0.8f))
        assertNull(pinch.changedPercent)
    }

    fun testPinchStartingDuringResizeCannotArmWhenItCompletes() {
        val gesture = TerminalPinchGesture()
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val resized = initial.copy(displayEpoch = 8uL)
        assertNull(gesture.update(1.25f, 100, initial, resizePending = true))
        assertTrue(gesture.sawMultiplePointers)
        assertNull(gesture.update(1.25f, 125, resized, resizePending = false))
        assertNull(gesture.currentPinch(resized, resizePending = false))

        val nextGesture = TerminalPinchGesture()
        assertEquals(155, nextGesture.update(1.25f, 125, resized, resizePending = false))
    }

    fun testDisplayChangeCancelsActivePinchBeforeCommit() {
        val gesture = TerminalPinchGesture()
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val resized = initial.copy(displayEpoch = 8uL)
        assertEquals(125, gesture.update(1.25f, 100, initial, resizePending = false))
        assertNull(gesture.currentPinch(resized, resizePending = false))
        assertTrue(gesture.sawMultiplePointers)
        assertNull(gesture.update(1.25f, 100, resized, resizePending = false))
    }

    fun testThirdTouchOrInvalidScaleCannotCommitOrRearmUntilLift() {
        val viewport = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        for ((factor, count) in listOf(1.3f to 3, 0f to 2, Float.POSITIVE_INFINITY to 2, Float.NaN to 2)) {
            val gesture = TerminalPinchGesture()
            assertEquals(125, gesture.update(1.25f, 100, viewport, resizePending = false))
            assertNull(gesture.update(factor, 100, viewport, resizePending = false, pointerCount = count))
            assertTrue(gesture.sawMultiplePointers)
            assertNull(gesture.update(1.25f, 100, viewport, resizePending = false))
            assertNull(gesture.finish(viewport, resizePending = false))
        }
    }

    fun testGridOnlyFitsCompleteColumnsEvenAtRoundingBoundary() {
        // 7.23f is slightly wider than 7.23. A Float quotient rounds to 100.
        assertEquals(TerminalGrid(50u, 99u), TerminalGrid.fit(723, 1000, 7.23f, 20))
        assertEquals(TerminalGrid(50u, 100u), TerminalGrid.fit(724, 1000, 7.23f, 20))
    }

    fun testChangingLocalViewportCancelsPinchEvenBeforeTheRemoteGridChanges() {
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val gesture = TerminalPinchGesture()
        assertEquals(125, gesture.update(1.25f, 100, initial, resizePending = false))
        assertNull(gesture.currentPinch(initial.copy(height = 800), resizePending = false))
        assertNull(gesture.currentPinch(initial, resizePending = false))
    }

    fun testZoomStepsStayWithinTheSameBoundsAsPinch() {
        assertEquals(105, terminalZoomStep(100, increase = true))
        assertEquals(95, terminalZoomStep(100, increase = false))
        assertNull(terminalZoomStep(TerminalMinZoom, increase = false))
        assertNull(terminalZoomStep(TerminalMaxZoom, increase = true))
    }

    fun testShortWindowKeepsWholeButtonsAndPreservesThePtyScaleBound() {
        for (hasKeys in listOf(false, true)) {
            val keyHeight = if (hasKeys) 56 else 0
            for (height in listOf(96, 97, 102, 103, 104, 111, 112, 120, 600)) {
                val layout = terminalControlsLayout(height + 24 + keyHeight, 24, 48, 4, hasKeys)
                assertEquals(TerminalControlsPlacement.Above, layout.placement)
                assertEquals(keyHeight, layout.keyHeight)
                val inset = minOf(60, layout.insetLimit)
                val padding = terminalControlPadding(inset, 48, 4)
                assertTrue(48 + 2 * padding <= inset)
                val scale = terminalControlsScale(height.toFloat(), inset.toFloat())
                assertTrue(scale >= 0.5f)
                assertEquals(height.toFloat(), inset + height * scale, 0.001f)
            }
        }
        assertEquals(0, terminalControlPadding(48, 48, 4))
        assertEquals(2, terminalControlPadding(52, 48, 4))
        assertEquals(4, terminalControlPadding(60, 48, 4))
    }

    fun testCompactControlsReuseTheKeyRowUntilAnEntireButtonFitsAbove() {
        for (button in listOf(48, 63, 72, 127)) {
            val keys = button + 2 * 5
            val threshold = 31 + keys + 2 * button
            for (height in listOf(0, button, keys, threshold - 1)) {
                val layout = terminalControlsLayout(height, 31, button, 5, hasKeys = true)
                assertEquals(TerminalControlsPlacement.WithKeys, layout.placement)
                assertEquals(minOf(height, keys), layout.keyHeight)
                assertEquals(0, layout.insetLimit)
            }
            val above = terminalControlsLayout(threshold, 31, button, 5, hasKeys = true)
            assertEquals(TerminalControlsPlacement.Above, above.placement)
            assertEquals(button, above.insetLimit)
            assertEquals(keys, above.keyHeight)
        }
    }

    fun testCompactActionsDoNotRequireATapOnAnEmptyTerminal() {
        val covered = terminalControlsLayout(80, 24, 48, 4, hasKeys = true)
        assertEquals(56, covered.keyHeight)
        assertEquals(TerminalControlsPlacement.WithKeys, covered.placement)
        assertTrue(covered.needsRoom)
        for (hasKeys in listOf(false, true)) {
            val reserved = 24 + if (hasKeys) 56 else 0
            assertTrue(terminalControlsLayout(reserved + 47, 24, 48, 4, hasKeys).needsRoom)
            assertFalse(terminalControlsLayout(reserved + 48, 24, 48, 4, hasKeys).needsRoom)
        }
        assertFalse(terminalControlsLayout(80, 24, 48, 4, hasKeys = false).needsRoom)
    }

    fun testReceiptRequiresEveryTextFieldAndTheWholeContainer() {
        val visible = TerminalReceiptField.entries.associateWith { true }
        assertTrue(terminalReceiptVisible(true, visible))
        assertFalse(terminalReceiptVisible(false, visible))
        assertFalse(terminalReceiptVisible(null, visible))
        for (field in TerminalReceiptField.entries) {
            assertFalse(terminalReceiptVisible(true, visible - field))
            assertFalse(terminalReceiptVisible(true, visible + (field to false)))
        }
    }

    fun testReceiptWaitsForEveryScreenRowAndTheReplayBoundary() {
        assertFalse(terminalReplayReady(null, 24u, 70uL, 70uL))
        assertFalse(terminalReplayReady(0, 0u, 70uL, 70uL))
        assertFalse(terminalReplayReady(23, 24u, 70uL, 70uL))
        assertFalse(terminalReplayReady(25, 24u, 70uL, 70uL))
        assertFalse(terminalReplayReady(24, 24u, 69uL, 70uL))
        assertTrue(terminalReplayReady(24, 24u, 70uL, 70uL))
        assertTrue(terminalReplayReady(24, 24u, 71uL, 70uL))
    }

    fun testSideControlsKeepPointerCellsInTheOtherHalfInBothDirections() {
        val window = TerminalScrollViewport(7uL, TerminalGrid(4u, 57u), 411, 80, 20, 7.15f)
        val layout = terminalControlsLayout(window.height + 24, 24, 48, 4, hasKeys = false)
        val beside = layout.placement == TerminalControlsPlacement.Beside
        assertTrue(beside)
        assertEquals(0, layout.insetLimit)
        assertEquals(0, layout.keyHeight)
        val scale = terminalControlsScale(window.height.toFloat(), 0f, beside)
        for (rtl in listOf(false, true)) {
            val left = terminalControlsPivotX(beside, rtl) * window.width * (1f - scale)
            val top = window.height * (1f - scale) / 2f
            if (rtl) assertTrue(left + window.width * scale <= window.width / 2f)
            else assertTrue(left >= window.width / 2f)
            for (row in listOf(0, 3)) {
                val y = top + (row + 0.5f) * window.rowPixels * scale
                assertEquals(row.toUShort(), window.rowAt((y - top) / scale))
            }
            for (col in listOf(0, 56)) {
                val x = left + (col + 0.5f) * window.colPixels * scale
                assertTrue(x >= 0 && x < window.width)
                assertEquals(col.toUShort(), window.colAt((x - left) / scale))
            }
        }
    }

    fun testControlsFitTheWholePtyAndPreservePointerCellsWithoutChangingZoom() {
        val window = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        for (inset in listOf(0f, 10.5f, 37f, 60f, 180f, 440f, 0f)) {
            val scale = terminalControlsScale(window.height.toFloat(), inset)
            assertEquals(880f, inset + window.height * scale, 0.001f)
            val left = (1f - scale) * window.width / 2f
            for (row in listOf(0, 9, 43)) {
                val hitY = inset + (row + 0.5f) * window.rowPixels * scale
                assertTrue(hitY >= inset && hitY < window.height)
                assertEquals(row.toUShort(), window.rowAt((hitY - inset) / scale))
            }
            for (col in listOf(0, 18, 56)) {
                val hitX = left + (col + 0.5f) * window.colPixels * scale
                assertTrue(hitX >= 0f && hitX < window.width)
                assertEquals(col.toUShort(), window.colAt((hitX - left) / scale))
            }
        }
        assertEquals(1f, terminalControlsScale(880f, 0f), 0f)
        assertEquals(1f, terminalControlsScale(0f, 60f), 0f)
        assertEquals(0.5f, terminalControlsScale(1f, 60f), 0f)
    }

    fun testGridUsesWholeRowsAndFractionalCharacterAdvances() {
        assertEquals(TerminalGrid(88u, 57u), TerminalGrid.fit(410, 1060, 7.15f, 12))
        assertEquals(TerminalGrid(88u, 56u), TerminalGrid.fit(407, 1060, 7.15f, 12))
        assertEquals(TerminalGrid(128u, 240u), TerminalGrid.fit(3000, 3000, 7.15f, 12))
        assertNull(TerminalGrid.fit(410, 0, 7.15f, 12))
    }

    fun testMatchingGridAdoptsZoomOnlyWhenTheViewportAndResizeHaveSettled() {
        val displayed = TerminalGrid(44u, 57u)
        val target = TerminalResize(displayed, 105, 410, 880)
        assertEquals(100, target.displayedZoom(displayed, 100, viewportStable = false))
        assertEquals(105, target.displayedZoom(displayed, 100, viewportStable = true))
        assertEquals(
            100,
            target.displayedZoom(displayed.copy(cols = 56u), 100, viewportStable = true),
        )
    }

    fun testShrinkingViewportKeepsTheBottomRowsUntilPtyResize() {
        val full = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        assertEquals(0, full.firstVisibleRow)
        assertEquals(0u.toUShort(), full.rowAt(0f))

        val keyboardOpen = full.copy(height = 491)
        assertEquals(20, keyboardOpen.firstVisibleRow)
        assertEquals(20u.toUShort(), keyboardOpen.rowAt(0f))
        assertEquals(20u.toUShort(), keyboardOpen.rowAt(-30f))
        assertEquals(43u.toUShort(), keyboardOpen.rowAt(490f))

        val confirmed = keyboardOpen.copy(grid = TerminalGrid(24u, 57u))
        assertEquals(0, confirmed.firstVisibleRow)
        assertEquals(23u.toUShort(), confirmed.rowAt(490f))
    }

    fun testScrollDragDiscardsOldDisplacementAndTheReflowEvent() {
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val drag = TerminalScrollDrag(initial)
        assertEquals(0, drag.move(initial, 18f, touchSlop = 8f))
        assertTrue(drag.dragging)

        val resized = initial.copy(displayEpoch = 8uL, rowPixels = 12)
        assertEquals(0, drag.move(resized, 4f, touchSlop = 8f))
        assertTrue(drag.dragging)
        assertEquals(0, drag.move(resized, 11f, touchSlop = 8f))
        assertEquals(1, drag.move(resized, 1f, touchSlop = 8f))
    }

    fun testScrollDragRebasesOnLocalMetricChangesEvenWithTheSameEpoch() {
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val drag = TerminalScrollDrag(initial)
        assertEquals(0, drag.move(initial, -18f, touchSlop = 8f))

        val reflowed = initial.copy(height = 800, rowPixels = 16)
        assertEquals(0, drag.move(reflowed, 0f, touchSlop = 8f))
        assertEquals(0, drag.move(reflowed, -15f, touchSlop = 8f))
        assertEquals(-1, drag.move(reflowed, -1f, touchSlop = 8f))
    }

    fun testHorizontalSwipeSuppressesTapWithoutScrollingThePty() {
        val viewport = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val drag = TerminalScrollDrag(viewport)
        assertEquals(0, drag.move(viewport, 3f, touchSlop = 8f, horizontalDelta = 5f))
        assertFalse(drag.dragging)
        assertEquals(0, drag.move(viewport, 2f, touchSlop = 8f, horizontalDelta = 5f))
        assertTrue(drag.dragging)
        assertEquals(0, drag.move(viewport, 40f, touchSlop = 8f))
    }

    fun testWheelScrollAccumulatesTicksOnlyWithinTheCurrentViewport() {
        val initial = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val wheel = TerminalScrollWheel()
        assertEquals(0, wheel.move(initial, -0.5f).toInt())
        assertEquals(3, wheel.move(initial, -0.5f).toInt())
        assertEquals(0, wheel.move(initial, 0.5f).toInt())

        val resized = initial.copy(displayEpoch = 8uL)
        assertEquals(0, wheel.move(resized, 0.5f).toInt())
        assertEquals(-3, wheel.move(resized, 0.5f).toInt())
        assertEquals(-48, wheel.move(resized, 1000f).toInt())
        assertEquals(0, wheel.move(resized, Float.NaN).toInt())
    }

    fun testReattachDisplaysThePendingZoomOnlyWhenItsGridWasApplied() {
        val originalGrid = TerminalGrid(44u, 57u)
        val pendingGrid = TerminalGrid(35u, 45u)
        val saved = TerminalZoomResume(
            targetPercent = 140,
            displayedPercent = 100,
            pending = TerminalResize(pendingGrid, 125),
        )

        assertEquals(100, saved.displayedAt(originalGrid))
        assertEquals(125, saved.displayedAt(pendingGrid))
        assertEquals(140, saved.targetPercent)
    }

    fun testOpenConfirmationRequiresTheGridFromTheCurrentViewport() {
        val portrait = requireNotNull(TerminalGrid.fit(420, 900, 7f, 16))
        val landscape = requireNotNull(TerminalGrid.fit(900, 420, 7f, 16))
        assertTrue(portrait.matchesOpenViewport(portrait.copy()))
        assertFalse(portrait.matchesOpenViewport(landscape))
        assertFalse(portrait.matchesOpenViewport(null))
        assertFalse(landscape.matchesOpenViewport(portrait))
        assertTrue(landscape.matchesOpenViewport(landscape.copy()))
    }

    fun testResizeReceiptMatchesTheExactRequestAndIntent() {
        val grid = TerminalGrid(44u, 57u)
        val intent = TerminalResize(grid, 110, 410, 1060)
        val pending = PendingTerminalResize(2uL, intent)
        assertEquals(TerminalResizeCompletion.Applied, pending.completion(2uL, grid, true))
        assertEquals(TerminalResizeCompletion.Refused, pending.completion(2uL, grid, false))
        assertEquals(TerminalResizeCompletion.Discarded, pending.completion(2uL, grid, null))
        assertNull(pending.completion(1uL, grid, true))
        assertNull(pending.completion(2uL, TerminalGrid(44u, 56u), false))
        assertFalse(intent == intent.copy(width = 411))
        assertFalse(intent == intent.copy(zoomPercent = 115))
        assertEquals(intent, intent.copy())
    }

    fun testMeasuringAnotherGridDoesNotForgetTheRejectedIntent() {
        val displayed = TerminalGrid(44u, 57u)
        val rejected = TerminalResize(TerminalGrid(40u, 50u), 110, 410, 1060)
        val temporary = rejected.copy(grid = TerminalGrid(36u, 50u), height = 950)
        assertTrue(temporary.needsUpdate(displayed, rejected))
        assertFalse(rejected.needsUpdate(displayed, rejected))

        val alreadyFits = rejected.copy(grid = displayed, zoomPercent = 100)
        assertTrue(alreadyFits.needsUpdate(displayed, rejected))
        assertFalse(alreadyFits.needsUpdate(displayed, null))
    }

    fun testViewportJitterDoesNotResendARefusedRemoteGrid() {
        val displayed = TerminalGrid(44u, 57u)
        val refused = TerminalResize(TerminalGrid(40u, 50u), 110, 410, 1060)
        val jittered = refused.copy(width = 411, height = 1059)
        assertTrue(jittered.matchesRejectedGrid(refused))
        assertFalse(jittered.needsUpdate(displayed, refused))
        assertFalse(jittered.copy(zoomPercent = 115).needsUpdate(displayed, refused))
        assertTrue(jittered.copy(grid = TerminalGrid(40u, 51u)).needsUpdate(displayed, refused))
    }

    fun testAnExplicitZoomCanRetryTheRefusedGridWithoutAllowingViewportJitter() {
        val displayed = TerminalGrid(44u, 57u)
        val refused = TerminalResize(TerminalGrid(40u, 50u), 110, 410, 1060)
        assertFalse(refused.needsUpdate(displayed, refused))
        assertFalse(refused.copy(width = 411).needsUpdate(displayed, refused))
        assertTrue(terminalZoomRequestAllowed(110, 110, refused))
        assertTrue(refused.needsUpdate(displayed, rejected = null))
        assertFalse(terminalZoomRequestAllowed(110, 110, null))
        assertFalse(terminalZoomRequestAllowed(110, 110, refused.copy(zoomPercent = 105)))
        assertTrue(terminalZoomRequestAllowed(115, 110, refused))
        assertFalse(terminalZoomRequestAllowed(205, 110, refused))
    }

    fun testCompletedPinchMatchesOnlyItsZoomAndViewport() {
        val pinch = TerminalPinchCommit(110, 410, 1060)
        val resize = TerminalResize(TerminalGrid(44u, 57u), 110, 410, 1060)
        assertTrue(pinch.matches(resize))
        assertFalse(pinch.matches(resize.copy(width = 411)))
        assertFalse(pinch.matches(resize.copy(height = 1059)))
        assertFalse(pinch.matches(resize.copy(zoomPercent = 115)))
        assertFalse(pinch.matches(null))
    }

    fun testZoomBadgeDistinguishesTheGestureRequestAndDisplayedZoom() {
        assertEquals(TerminalZoomBadge(80, TerminalZoomBadge.Phase.Preview), terminalZoomBadge(80, 100, true, false))
        assertEquals(TerminalZoomBadge(80, TerminalZoomBadge.Phase.Requested), terminalZoomBadge(80, 100, false, false))
        assertEquals(TerminalZoomBadge(100, TerminalZoomBadge.Phase.Retained), terminalZoomBadge(80, 100, false, true))
        assertEquals(TerminalZoomBadge(80, TerminalZoomBadge.Phase.Displayed), terminalZoomBadge(80, 80, false, false))
    }

    fun testZoomBadgeWaitsForItsResizeBeforeDismissing() {
        val pinch = terminalZoomBadge(80, 100, pinching = true, refused = false)
        val requested = terminalZoomBadge(80, 100, pinching = false, refused = false)
        val applied = terminalZoomBadge(80, 80, pinching = false, refused = false)
        val retained = terminalZoomBadge(80, 100, pinching = false, refused = true)

        assertNull(pinch.dismissAfterMillis(waitingForResize = false))
        assertNull(requested.dismissAfterMillis(waitingForResize = true))
        assertEquals(750L, requested.dismissAfterMillis(waitingForResize = false))
        assertEquals(750L, applied.dismissAfterMillis(waitingForResize = false))
        assertEquals(750L, retained.dismissAfterMillis(waitingForResize = false))
    }

    fun testPreviewScalesTheTextOnlyUntilTheZoomIsDecided() {
        fun badge(phase: TerminalZoomBadge.Phase) = TerminalZoomBadge(125, phase)
        assertEquals(1.25f, terminalPreviewScale(badge(TerminalZoomBadge.Phase.Preview), 100), 0.001f)
        assertEquals(1.25f, terminalPreviewScale(badge(TerminalZoomBadge.Phase.Requested), 100), 0.001f)
        assertEquals(1f, terminalPreviewScale(badge(TerminalZoomBadge.Phase.Displayed), 100), 0f)
        assertEquals(1f, terminalPreviewScale(badge(TerminalZoomBadge.Phase.Retained), 100), 0f)
        assertEquals(1f, terminalPreviewScale(null, 100), 0f)
        assertEquals(1f, terminalPreviewScale(badge(TerminalZoomBadge.Phase.Preview), 0), 0f)
    }

    fun testOnlyAVerticalDragCanCarryOnAsAFling() {
        val viewport = TerminalScrollViewport(7uL, TerminalGrid(44u, 57u), 410, 880, 20, 7.15f)
        val vertical = TerminalScrollDrag(viewport)
        assertFalse(vertical.verticalDrag)
        vertical.move(viewport, 18f, touchSlop = 8f)
        assertTrue(vertical.verticalDrag)
        val horizontal = TerminalScrollDrag(viewport)
        horizontal.move(viewport, 2f, touchSlop = 8f, horizontalDelta = 18f)
        assertTrue(horizontal.dragging)
        assertFalse(horizontal.verticalDrag)
    }

    private fun rows(vararg text: String) = text.map { MobileTerminalRow(it, emptyList()) }

    fun testScrollingByOneRowMovesTheRowIdentities() {
        val before = rows("a", "b", "c", "d")
        assertEquals(listOf(1, 2, 3, 0), terminalRowIds(rows("b", "c", "d", "e"), before, listOf(0, 1, 2, 3)))
        assertEquals(listOf(8, 5, 6, 7), terminalRowIds(rows("z", "a", "b", "c"), before, listOf(5, 6, 7, 8)))
    }

    fun testTypingUpdatesTheRowInPlace() {
        val before = rows("$ l", "", "")
        assertEquals(listOf(4, 2, 9), terminalRowIds(rows("$ ls", "", ""), before, listOf(4, 2, 9)))
    }

    fun testEqualBlankRowsKeepUniqueIdentities() {
        val ids = terminalRowIds(rows("b", "", "", "", "new"), rows("a", "b", "", "", ""), listOf(0, 1, 2, 3, 4))
        assertEquals(1, ids[0])
        assertEquals(listOf(2, 3), ids.subList(2, 4))
        assertEquals(5, ids.distinct().size)
    }

    fun testRowIdentitiesFollowAGrowingAndShrinkingScreen() {
        assertEquals(listOf(3, 7, 8, 9), terminalRowIds(rows("a", "b", "c", "d"), rows("a", "b"), listOf(3, 7)))
        assertEquals(listOf(7, 8), terminalRowIds(rows("b", "c"), rows("a", "b", "c"), listOf(3, 7, 8)))
        assertEquals(listOf(0, 1), terminalRowIds(rows("a", "b"), emptyList(), emptyList()))
    }

    fun testScrolledScreenReusesTheRowsThatAreAlreadyLaidOut() {
        val previous = RemoteTerminalVisit.Screen(rows("a", "b", "c"), 0u, 4uL)
        val changed = rows("b", "c", "d").mapIndexed { index, row -> MobileTerminalRowChange(index.toUShort(), row) }
        val update = MobileTerminalScreenUpdate(false, emptyList(), 0u, false, 4uL).copy(changed = changed)
        val next = RemoteTerminalVisit.Screen.applyUpdate(update, previous)
        assertSame(previous.rows[1], next.rows[0])
        assertSame(previous.rows[2], next.rows[1])
        assertEquals(listOf(0, 1, 2), previous.rowIds)
        assertEquals(listOf(1, 2, 0), next.rowIds)
    }
}
