package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HarwDialogGestureBarTest {
    @Test
    fun onlyAFullWindowWithOptedInGestureNavigationHidesItsBar() {
        fun allowed(
            enabled: Boolean = true,
            multiWindow: Boolean = false,
            bottomGestures: Int = 24,
            buttonInsets: Int = 0,
            touchExploration: Boolean = false,
            imeVisible: Boolean = false,
        ) = hideHarwDialogNavigation(
            enabled, multiWindow, bottomGestures, buttonInsets, touchExploration, imeVisible,
        )

        assertTrue(allowed())
        assertFalse(allowed(enabled = false))
        assertFalse(allowed(multiWindow = true))
        assertFalse(allowed(bottomGestures = 0))
        assertFalse(allowed(buttonInsets = 48))
        assertFalse(allowed(touchExploration = true))
        assertFalse(allowed(imeVisible = true))
    }

    @Test
    fun aDialogRestoresOnlyItsOwnChangeAndLeavesUserSwipesAlone() {
        fun action(
            allowed: Boolean = true,
            focused: Boolean = true,
            visible: Boolean = true,
            owned: Boolean = false,
            gainedFocus: Boolean = false,
        ) = dialogGestureBarAction(allowed, focused, visible, owned, gainedFocus)

        assertEquals(DialogGestureBarAction.Hide, action())
        assertEquals(DialogGestureBarAction.None, action(focused = false))
        assertEquals(DialogGestureBarAction.None, action(visible = false))
        assertEquals(DialogGestureBarAction.None, action(owned = true))
        assertEquals(DialogGestureBarAction.Hide, action(owned = true, gainedFocus = true))
        assertEquals(DialogGestureBarAction.None, action(allowed = false, visible = false))
        assertEquals(DialogGestureBarAction.Restore, action(allowed = false, visible = false, owned = true))
    }
}
