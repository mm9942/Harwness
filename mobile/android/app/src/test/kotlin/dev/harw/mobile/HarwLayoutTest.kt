package dev.harw.mobile

import androidx.compose.ui.unit.dp
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HarwLayoutTest {
    @Test
    fun pageMarginsScaleWithAvailableWidth() {
        assertEquals(12.dp, harwGutter(320))
        assertEquals(16.dp, harwGutter(360))
        assertEquals(16.dp, harwGutter(412))
        assertEquals(24.dp, harwGutter(600))
        assertEquals(32.dp, harwGutter(900))
    }

    @Test
    fun toolsLeaveSpaceForTypingWhenTheKeyboardShrinksTheWindow() {
        assertEquals(248.dp, chatTrayHeight(800.dp))
        for (height in 0..800) {
            val tray = chatTrayHeight(height.dp)
            assertTrue(tray >= 0.dp && tray <= height.dp * 0.45f)
            if (height >= 88) assertTrue(height.dp - tray >= 88.dp)
        }
    }

    @Test
    fun hideOnlyGestureNavigationWhenTheWindowAndPreferenceAllowIt() {
        assertTrue(hideHarwNavigation(true, false, 24, 0))
        assertFalse(hideHarwNavigation(false, false, 24, 0))
        assertFalse(hideHarwNavigation(true, true, 24, 0))
        assertFalse(hideHarwNavigation(true, false, 24, 48))
        assertFalse(hideHarwNavigation(true, false, 0, 0))
    }
}
