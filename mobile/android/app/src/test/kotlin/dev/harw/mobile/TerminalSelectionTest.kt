package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileTerminalRow
import uniffi.harw_mobile_ffi.MobileTerminalText
import uniffi.harw_mobile_ffi.MobileTerminalTextRow

class TerminalSelectionTest {
    private fun row(text: String, wrapped: Boolean = false) =
        TerminalTextRow(MobileTerminalRow(text, emptyList()), wrapped)

    private fun frozen(vararg rows: TerminalTextRow, firstVisibleRow: Int = 0) =
        TerminalFrozenText(rows.toList(), firstVisibleRow, alternateScreen = false, complete = true)

    private fun position(row: Int, offset: Int) = TerminalTextPosition(row, offset)

    private fun selection(startRow: Int, start: Int, endRow: Int, end: Int) =
        TerminalSelection(position(startRow, start), position(endRow, end))

    private fun page(from: UInt, total: Int, size: Int = 64, epoch: ULong = 9uL) = MobileTerminalText(
        rows = (from.toInt() until minOf(total, from.toInt() + size)).map {
            MobileTerminalTextRow(it.toUInt(), MobileTerminalRow("row $it  ", emptyList()), false)
        },
        firstRow = (total - 24).toUInt(),
        visibleRows = 24u,
        totalRows = total.toUInt(),
        epoch = epoch,
        displayEpoch = 4uL,
        alternateScreen = false,
        complete = false,
    )

    @Test
    fun everyPageOfOneSnapshotIsRead() {
        val requests = mutableListOf<Pair<UInt, ULong?>>()
        val text = readTerminalText { from, snapshot ->
            requests += from to snapshot
            page(from, total = 150)
        }
        requireNotNull(text)
        assertEquals(listOf(0u to null, 64u to 9uL, 128u to 9uL), requests)
        assertEquals(150, text.rows.size)
        assertEquals("row 149", text.rows.last().content)
        assertEquals(126, text.firstVisibleRow)
        assertFalse(text.complete)
    }

    @Test
    fun anInconsistentPageNeverGivesAShortenedText() {
        fun second(result: (UInt) -> MobileTerminalText?) = readTerminalText { from, snapshot ->
            if (snapshot == null) page(from, total = 100) else result(from)
        }
        assertEquals(100, second { page(it, total = 100) }?.rows?.size)
        assertNull(second { null })
        assertNull(second { page(it, total = 100, epoch = 10uL) })
        assertNull(second { page(it, total = 101) })
        assertNull(second { page(it + 1u, total = 100) })
        assertNull(second { page(it, total = 100, size = 0) })
        assertNull(readTerminalText { _, _ -> null })
    }

    @Test
    fun copyJoinsSoftWrapsAndDropsOnlyThePadding() {
        val text = frozen(row("cd /very/lo", wrapped = true), row("ng path    "), row("    "), row("end   "))
        val all = requireNotNull(text.selectAll())
        assertEquals("cd /very/long path\n\nend", text.selectedText(all))
        val spaced = frozen(row("one  ", wrapped = true), row("two  "))
        assertEquals("one  two", spaced.selectedText(requireNotNull(spaced.selectAll())))
        assertEquals("ry/lo" + "ng", text.selectedText(selection(0, 6, 1, 2)))
        assertEquals("path\n", text.selectedText(selection(1, 3, 2, 0)))
    }

    @Test
    fun selectAllIncludesTheScrollbackButNoTrailingBlankRows() {
        val text = frozen(row("oldest"), row("middle"), row("last "), row("  "), firstVisibleRow = 2)
        assertEquals(selection(0, 0, 2, 4), text.selectAll())
        assertNull(frozen(row("  "), row("")).selectAll())
    }

    @Test
    fun aHandleCanCrossTheOtherButNeverEmptiesTheSelection() {
        val before = selection(2, 3, 4, 1)
        val crossed = before.moved(position(1, 5))
        assertEquals(position(1, 5), crossed.start)
        assertEquals(position(2, 3), crossed.end)
        assertEquals(before, before.moved(position(2, 3)))
    }

    @Test
    fun rowRangesCoverWholeRowsBetweenTheEnds() {
        val selected = selection(1, 2, 3, 0)
        assertNull(selected.rangeIn(0, "before"))
        assertEquals(TerminalTextSpan(2, 5), selected.rangeIn(1, "start"))
        assertEquals(TerminalTextSpan(0, 0), selected.rangeIn(2, ""))
        assertNull(selected.rangeIn(3, "after"))
    }

    @Test
    fun aWordContinuesAcrossSoftWrapsInBothDirections() {
        val text = frozen(
            row("open /usr/", wrapped = true), row("share/doc/", wrapped = true), row("file now  "), row("next"),
        )
        val word = selection(0, 5, 2, 4)
        assertEquals(word, text.wordAt(1, 3))
        assertEquals(word, text.wordAt(0, 6))
        assertEquals(word, text.wordAt(2, 0))
        assertEquals("/usr/share/doc/file", text.selectedText(word))
        assertEquals(selection(3, 0, 3, 4), text.wordAt(3, 0))
        assertEquals(selection(0, 0, 0, 3), frozen(row("one", wrapped = true), row(" two")).wordAt(0, 1))
    }

    @Test
    fun aPressOnBlankSpaceSelectsTheNearestText() {
        val text = frozen(row("   "), row("a line  "), row(""), row("   "), row("below"))
        assertEquals(selection(1, 0, 1, 6), text.wordAt(1, 1))
        assertEquals(selection(1, 0, 1, 6), text.wordAt(1, 40))
        assertEquals(selection(1, 0, 1, 6), text.wordAt(3, 0))
        assertEquals(selection(1, 0, 1, 6), text.wordAt(0, 0))
        assertNull(frozen(row("  "), row("")).wordAt(0, 0))
    }

    @Test
    fun positionsStayInsideTheTextAndNeverSplitASurrogatePair() {
        val text = frozen(row("a🙂b  "))
        assertEquals(position(0, 1), text.snap(position(0, 2)))
        assertEquals(position(0, 3), text.snap(position(0, 3)))
        assertEquals(position(0, 4), text.snap(position(7, 90)))
        assertEquals(position(0, 0), text.snap(position(-1, -4)))
        assertEquals(selection(0, 0, 0, 4), text.wordAt(0, 2))
    }

    @Test
    fun outputBeforeTheFreezeMovesTheTouchedRow() {
        val screen = listOf("one", "two", "", "").map { MobileTerminalRow(it, emptyList()) }
        val same = frozen(row("old"), row("one "), row("two "), row(" "), row(" "), firstVisibleRow = 1)
        assertEquals(0, same.anchorShift(screen, 1))
        val moved = frozen(row("old"), row("one"), row("two"), row(""), row(""), row("new"), firstVisibleRow = 2)
        assertEquals(1, moved.anchorShift(screen, 0))
        assertEquals(1, moved.anchorShift(screen, 1))
        assertEquals(0, frozen(row("cleared"), row("screen")).anchorShift(screen, 1))
        assertEquals(0, same.anchorShift(screen, 9))
    }

    @Test
    fun autoScrollGrowsBeyondBothEdgesAndStaysBounded() {
        fun speed(y: Float) = terminalAutoScrollRowsPerSecond(y, height = 1_000f, edge = 100f)
        assertEquals(0f, speed(500f), 0f)
        assertEquals(0f, speed(100f), 0f)
        assertEquals(0f, speed(900f), 0f)
        assertTrue(speed(99f) < 0f && speed(901f) > 0f)
        assertTrue(speed(0f) < speed(50f) && speed(-100f) < speed(0f))
        assertTrue(speed(1_000f) > speed(950f) && speed(1_100f) > speed(1_000f))
        assertEquals(60f, speed(50_000f), 0f)
        assertEquals(-60f, speed(-50_000f), 0f)
        assertEquals(speed(1_050f), -speed(-50f), 0.01f)
        // A low area keeps a quiet middle.
        assertEquals(0f, terminalAutoScrollRowsPerSecond(50f, height = 100f, edge = 100f), 0f)
        assertEquals(0f, terminalAutoScrollRowsPerSecond(Float.NaN, height = 100f, edge = 10f), 0f)
        assertEquals(0f, terminalAutoScrollRowsPerSecond(5f, height = 0f, edge = 10f), 0f)
    }
}
