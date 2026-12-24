package app.archdesk

import androidx.compose.ui.geometry.Offset
import app.archdesk.ui.Two
import app.archdesk.ui.ViewTransform
import app.archdesk.ui.twoFingers
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ZoomTest {
    private fun fingers(now: Two, spread: Float, move: Float) = twoFingers(now, spread, move, slop = 8f, pinchSlop = 16f)

    /** One finger rests, the other one moves away: the middle moves half as far. */
    @Test
    fun oneRestingFingerIsAPinchNotAScroll() {
        var two = Two.NONE
        for (d in 0..40) two = fingers(two, d.toFloat(), d / 2f)
        assertEquals(Two.PINCH, two)
    }

    @Test
    fun parallelFingersScroll() {
        var two = Two.NONE
        for (d in 0..40) two = fingers(two, d / 6f, d.toFloat())
        assertEquals(Two.SCROLL, two)
        assertEquals("a clear pinch wins later", Two.PINCH, fingers(two, 60f, 5f))
        assertEquals("a tap is neither", Two.NONE, fingers(Two.NONE, 6f, 5f))
    }

    private fun view() = ViewTransform().apply {
        overscroll = 100f
        layout(1000f, 2000f, 1920, 1080)
    }

    @Test
    fun zoomKeepsThePointUnderTheFingers() {
        val t = view()
        val focus = Offset(400f, 1000f)
        val before = t.toRemote(focus)
        t.zoomBy(5f, focus)
        val after = t.toRemote(focus)
        assertEquals(before.x, after.x, 0.001f)
        assertEquals(before.y, after.y, 0.001f)
        t.zoomBy(100f, focus)
        assertEquals(ViewTransform.MAX_ZOOM, t.zoom, 0f)
    }

    /** A corner of the PC's screen can be moved out from under the buttons, but not further. */
    @Test
    fun cornersComeOutFromUnderTheButtons() {
        val t = view()
        t.zoomBy(6f, Offset(500f, 1000f))
        t.panBy(Offset(-99_999f, -99_999f))
        val corner = t.toScreen(1f, 1f)
        assertEquals(900f, corner.x, 0.5f)
        assertEquals(1900f, corner.y, 0.5f)
        t.reset()
        assertEquals(0f, t.ox, 0f)
        assertEquals(1f, t.goal, 0f)
    }

    @Test
    fun theCursorIsKnownToBeOutOfSight() {
        val t = view()
        assertTrue(t.shows(0.9f, 0.9f))
        t.zoomBy(6f, Offset(0f, 1000f))
        assertFalse(t.shows(0.9f, 0.5f))
        val c = t.middle()
        assertTrue(t.shows(c.x, c.y))
        t.follow(0.9f, 0.5f, 100f)
        assertTrue(t.shows(0.9f, 0.5f))
    }

    /** Portrait phone, 2.75 px per dp: a 16 px icon becomes about 12 dp. */
    @Test
    fun readableZoomFitsTheScreen() {
        val t = view()
        assertEquals(1920 * 2.75f * 0.75f / 1000f, t.readable(2.75f), 0.01f)
        t.layout(2400f, 1080f, 1920, 1080)
        assertEquals(2.06f, t.readable(2.75f), 0.01f)
        t.hand = true
        t.zoomBy(0.1f, Offset.Zero)
        assertFalse("the whole screen is there: one finger is the mouse again", t.hand)
    }
}
