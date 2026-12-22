package dev.harw.mobile

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileTerminalStreamIssue

class RemoteTerminalInputTest {
    @Test fun everyTerminalKeyAndStreamNoticeHasADistinctAccessibleLabel() {
        val keyLabels = TerminalKey.entries.map { it.terminalKeyDescription() }
        val issues = MobileTerminalStreamIssue.entries.map { it.label() }
        assertEquals(keyLabels.size, keyLabels.distinct().size)
        assertEquals(issues.size, issues.distinct().size)
        assertEquals(R.string.shell_input_unconfirmed, MobileTerminalStreamIssue.INPUT_UNCONFIRMED.label())
        assertEquals(R.string.shell_key_delete, TerminalKey.Delete.terminalKeyDescription())
        assertEquals(R.string.shell_key_backspace, TerminalKey.Backspace.terminalKeyDescription())
    }

    @Test fun rotatedPresenterDoesNotInheritTheWriterOrLoseItToALatePause() {
        val presentation = TerminalPresentationOwner()
        val input = RemoteTerminalInputGate<Any>()
        val oldActivity = Any()
        val newActivity = Any()
        val sameTerminal = Any()

        presentation.bind(oldActivity)
        assertTrue(presentation.focus(oldActivity, true))
        val oldTicket = input.focus(sameTerminal, 7uL, 10uL)
        assertTrue(input.displayed(oldTicket))

        assertTrue(presentation.release(oldActivity))
        input.clear(oldTicket)
        presentation.bind(newActivity)
        assertFalse(presentation.focused)
        assertFalse(presentation.focus(oldActivity, true))
        assertTrue(presentation.focus(newActivity, true))
        val nextTicket = input.focus(sameTerminal, 7uL, 11uL)

        assertFalse(presentation.release(oldActivity))
        assertSame(newActivity, presentation.presenter)
        assertFalse(input.displayed(oldTicket))
        assertFalse(input.permits(nextTicket))
        assertTrue(input.displayed(nextTicket))
        assertTrue(input.permits(nextTicket))
    }

    @Test fun anImeRebindDiscardsTheOldCompositionAndRejectsLateClose() {
        val sessions = TerminalImeSessions()
        val old = sessions.bind()
        old.composing = "old editor"
        val active = sessions.bind()
        active.composing = "current editor"

        assertFalse(sessions.owns(old))
        assertEquals("", old.composing)
        sessions.retire(old)
        assertTrue(sessions.owns(active))
        assertTrue(active.submit { text -> text == "current editor" })
        assertEquals("", active.composing)

        active.composing = "discard on focus loss"
        sessions.retire()
        assertFalse(sessions.owns(active))
        assertEquals("", active.composing)
    }

    @Test fun rejectedImeCommitRetainsTheExactBoundedDraftUntilAcceptedOrRetired() {
        val sessions = TerminalImeSessions()
        val draft = sessions.bind()
        draft.composing = "unfinished"

        assertFalse(draft.submit("確定") { false })
        assertEquals("確定", draft.composing)
        assertTrue(draft.submit { text -> text == "確定" })
        assertEquals("", draft.composing)

        assertFalse(draft.submit("x".repeat(TerminalImeCompositionLimit + 1)) { false })
        assertEquals("", draft.composing)
        assertFalse(draft.submit("another draft") { false })
        assertEquals("another draft", draft.composing)
        sessions.retire()
        assertEquals("", draft.composing)
    }

    @Test fun delayedImeCommitCannotEnterAnotherTabOrWriterEpoch() {
        val gate = RemoteTerminalInputGate<Any>()
        val first = Any()
        val second = Any()
        val old = gate.focus(first, 1uL, 10uL)
        assertFalse(gate.permits(old))
        assertTrue(gate.displayed(old))
        assertTrue(gate.permits(old))
        gate.clear()
        val next = gate.focus(second, 2uL, 11uL)
        assertFalse(gate.displayed(old))
        assertFalse(gate.permits(old))
        assertTrue(gate.displayed(next))
        assertTrue(gate.permits(next))
        gate.clear(next)
        assertFalse(gate.permits(next))
    }

    @Test fun enterAndDeleteDuringCompositionNeverFallThroughToBareTerminalKeys() {
        val draft = TerminalImeSessions().bind()
        draft.composing = "確定"
        val edits = mutableListOf<Pair<Int, Int>>()
        var submissions = 0
        fun handle(key: TerminalKey, rejected: Boolean = false): Boolean? = draft.handleKey(
            key, rejected,
            submit = {
                submissions++
                false
            },
            delete = { before, after -> edits.add(before to after) },
        )

        assertEquals(false, handle(TerminalKey.Enter))
        assertEquals(1, submissions)
        assertEquals("確定", draft.composing)
        assertEquals(true, handle(TerminalKey.Backspace))
        assertEquals(true, handle(TerminalKey.Delete))
        assertEquals(listOf(1 to 0, 0 to 1), edits)
        assertNull(handle(TerminalKey.Left))

        draft.composing = ""
        assertNull(handle(TerminalKey.Enter))
        assertNull(handle(TerminalKey.Backspace))
        assertEquals(true, handle(TerminalKey.Backspace, rejected = true))
        assertEquals(2, edits.size)
    }

    @Test fun keyboardModifiersAndCursorModesProduceExactTerminalBytes() {
        assertArrayEquals(byteArrayOf(3), remoteTerminalInput("c", ctrl = true))
        assertArrayEquals(byteArrayOf(27, 9), remoteTerminalInput("\t", alt = true))
        assertArrayEquals(byteArrayOf(127), remoteTerminalInput("\u007f"))
        assertEquals("\u001bOA", remoteTerminalKey(TerminalKey.Up, applicationCursor = true))
        assertEquals("\u001b[A", remoteTerminalKey(TerminalKey.Up, applicationCursor = false))
        assertNull(remoteTerminalInput("あ", ctrl = true))
        assertNull(remoteTerminalInput("x".repeat(16_385)))
    }

    @Test fun controlSpaceSendsNulFromTypedInput() {
        assertArrayEquals(byteArrayOf(0), terminalTypedText(" ", TerminalModifiers(ctrl = true)))
        assertArrayEquals(byteArrayOf(27, 0), terminalTypedText(" ", TerminalModifiers(ctrl = true, alt = true)))
        assertArrayEquals(byteArrayOf(32), terminalTypedText(" ", TerminalModifiers()))
    }

    @Test fun hardwareKeyboardLayoutAppliesLocksShiftAndAltGrOnce() {
        val locks = KeyEvent.META_CAPS_LOCK_ON or KeyEvent.META_NUM_LOCK_ON
        val capsShift = terminalHardwareCharacter(locks, TerminalModifiers(shift = true)) { state ->
            assertEquals(locks or KeyEvent.META_SHIFT_ON, state)
            'a'.code
        }
        assertArrayEquals(byteArrayOf(97), terminalTypedText("a", capsShift.modifiers))
        assertEquals('a'.code, capsShift.codePoint)

        val rightAlt = KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON
        val layout = terminalHardwareCharacter(rightAlt, TerminalModifiers()) { state ->
            if (state == rightAlt) '@'.code else 'q'.code
        }
        assertEquals('@'.code, layout.codePoint)
        assertEquals(TerminalModifiers(), layout.modifiers)
        assertTrue(terminalHardwareCharacter(rightAlt, TerminalModifiers()) { 'q'.code }.modifiers.alt)
    }

    @Test fun hardwareKeyboardRetainsTerminalControlAndAltEncoding() {
        val caps = KeyEvent.META_CAPS_LOCK_ON
        val leftAlt = KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON
        val character = terminalHardwareCharacter(caps or KeyEvent.META_CTRL_ON or leftAlt, TerminalModifiers()) { state ->
            assertEquals(caps, state)
            'C'.code
        }
        val text = String(Character.toChars(character.codePoint))
        assertArrayEquals(byteArrayOf(27, 3), terminalTypedText(text, character.modifiers))
    }

    @Test fun deadKeyConsumesOneAccentAndKeepsBothCharactersWhenTheyCannotCombine() {
        val acute = '´'.code
        val deadKey = TerminalDeadKey { accent, base ->
            if (accent == acute && base == 'e'.code) 'é'.code else 0
        }
        assertEquals("", deadKey.accent(acute))
        assertEquals("é", deadKey.character('e'.code))
        assertEquals("e", deadKey.character('e'.code))
        assertEquals("", deadKey.accent(acute))
        assertEquals("´x", deadKey.character('x'.code))
        assertEquals("", deadKey.accent(acute))
        assertEquals("´", deadKey.accent(acute))
        assertEquals("", deadKey.accent(acute))
        assertTrue(deadKey.clear())
        assertEquals("e", deadKey.character('e'.code))
    }

    @Test fun imeDeletionKeepsKeyOrderAndConsumesModifiersOnce() {
        val keys = TerminalModifiers(ctrl = true, alt = true)
        assertArrayEquals("\u001b\b".toByteArray(), terminalImeDeletion(1, 0, keys))
        assertArrayEquals("\u001b\b\u007f\u001b[3~\u001b[3~".toByteArray(), terminalImeDeletion(2, 2, keys))
        assertArrayEquals("\u001b[3;7~\u001b[3~".toByteArray(), terminalImeDeletion(0, 2, keys))
        assertNull(terminalImeDeletion(-1, 0, keys))
    }

    @Test fun imeDeletionKeepsTheExistingBoundsInOneBlock() {
        val expected = "\u007f".repeat(32) + "\u001b[3~".repeat(32)
        assertArrayEquals(expected.toByteArray(), terminalImeDeletion(Int.MAX_VALUE, Int.MAX_VALUE, TerminalModifiers()))
    }

    @Test fun imeEnterKeepsCompositionAndReturnInOneBlock() {
        assertArrayEquals("あ\r".toByteArray(), terminalImeEnter("あ", TerminalModifiers()))
        val keys = TerminalModifiers(ctrl = true, alt = true)
        assertArrayEquals("\u001b\u0003\r".toByteArray(), terminalImeEnter("c", keys))
        assertArrayEquals("\u001b\r".toByteArray(), terminalImeEnter("", keys))
        assertNull(terminalImeEnter("ab", keys))
    }

    @Test fun imeEnterFitsReturnInsideTheInputLimit() {
        val composing = "x".repeat(16_383)
        assertArrayEquals((composing + '\r').toByteArray(), terminalImeEnter(composing, TerminalModifiers()))
        assertNull(terminalImeEnter(composing + "x", TerminalModifiers()))
    }

    @Test fun aQuickSecondTapLocksAModifierUntilTheNextTap() {
        for (modifier in TerminalModifier.entries) {
            val once = TerminalModifierLatch().tapped(modifier, 1_000L)
            assertEquals(TerminalModifierState.Once, once.state(modifier))
            for (other in TerminalModifier.entries - modifier) assertEquals(TerminalModifierState.Off, once.state(other))
            val locked = once.tapped(modifier, 1_000L + TerminalModifierLockMillis)
            assertEquals(TerminalModifierState.Locked, locked.state(modifier))
            assertEquals(TerminalModifierState.Off, locked.tapped(modifier, 1_600L).state(modifier))
            assertEquals(
                TerminalModifierState.Off,
                once.tapped(modifier, 1_001L + TerminalModifierLockMillis).state(modifier),
            )
        }
    }

    @Test fun anotherTapOrKeyBetweenTwoTapsDoesNotLock() {
        val interrupted = TerminalModifierLatch()
            .tapped(TerminalModifier.Ctrl, 1_000L)
            .tapped(TerminalModifier.Alt, 1_100L)
            .tapped(TerminalModifier.Ctrl, 1_200L)
        assertEquals(TerminalModifierState.Off, interrupted.ctrl)
        assertEquals(TerminalModifierState.Once, interrupted.alt)

        val typed = TerminalModifierLatch().tapped(TerminalModifier.Ctrl, 1_000L).consumed()
            .tapped(TerminalModifier.Ctrl, 1_100L)
        assertEquals(TerminalModifierState.Once, typed.ctrl)
    }

    @Test fun anAcceptedKeyUsesUpOnlyThePendingModifier() {
        val latch = TerminalModifierLatch().locked(TerminalModifier.Ctrl).tapped(TerminalModifier.Shift, 1_000L)
        assertEquals(TerminalModifiers(ctrl = true, shift = true), latch.keys)
        assertEquals(TerminalModifiers(ctrl = true), latch.consumed().keys)
        assertEquals(TerminalModifierState.Locked, latch.consumed().consumed().ctrl)
        assertEquals(TerminalModifiers(), TerminalModifierLatch().keys)
    }

    @Test fun lockedModifiersApplyToEveryKeyOfAnImeEdit() {
        val ctrl = TerminalModifiers(ctrl = true)
        assertArrayEquals("\b\b\u001b[3;5~".toByteArray(), terminalImeDeletion(2, 1, ctrl, held = ctrl))
        assertArrayEquals("\u001b[3;5~\u001b[3;5~".toByteArray(), terminalImeDeletion(0, 2, ctrl, held = ctrl))
        val both = TerminalModifiers(ctrl = true, alt = true)
        assertArrayEquals("\u001b\b\b".toByteArray(), terminalImeDeletion(2, 0, both, held = ctrl))
        val alt = TerminalModifiers(alt = true)
        assertArrayEquals("\u001bx\u001b\r".toByteArray(), terminalImeEnter("x", alt, held = alt))
    }

    @Test fun aLongerLockedReturnStillFitsTheInputLimit() {
        val alt = TerminalModifiers(alt = true)
        val fits = "x".repeat(16_382)
        assertArrayEquals((fits + "\u001b\r").toByteArray(), terminalImeEnter(fits, TerminalModifiers(), held = alt))
        assertNull(terminalImeEnter(fits + "x", TerminalModifiers(), held = alt))
    }

    @Test fun onlyMovementAndDeletionKeysRepeatWhileHeld() {
        assertEquals(
            setOf(
                TerminalKey.Up, TerminalKey.Down, TerminalKey.Left, TerminalKey.Right,
                TerminalKey.Backspace, TerminalKey.Delete, TerminalKey.PageUp, TerminalKey.PageDown,
            ),
            TerminalKey.entries.filter { it.repeats }.toSet(),
        )
    }
}
