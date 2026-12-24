package app.archdesk.ui

import androidx.compose.animation.core.animate
import androidx.compose.animation.core.tween
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.PointerInputScope
import androidx.compose.ui.input.pointer.PointerType
import androidx.compose.ui.input.pointer.isPrimaryPressed
import androidx.compose.ui.input.pointer.isSecondaryPressed
import androidx.compose.ui.input.pointer.isTertiaryPressed
import androidx.compose.ui.unit.dp
import android.os.SystemClock
import app.archdesk.SessionModel
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Local zoom and pan of the remote picture (no host request): the video is
 * fitted into the container, then scaled by [zoom] and shifted by
 * ([ox], [oy]) (its top-left corner in container pixels).
 */
@Stable
class ViewTransform {
    var zoom by mutableFloatStateOf(1f)
        private set
    var ox by mutableFloatStateOf(0f)
        private set
    var oy by mutableFloatStateOf(0f)
        private set

    // Observable: the video view takes its size from them and must be measured
    // again when they change (else it stays 1 x 1 px in a recreated activity).
    private var cw by mutableFloatStateOf(0f)
    private var ch by mutableFloatStateOf(0f)
    private var vw by mutableFloatStateOf(16f)
    private var vh by mutableFloatStateOf(9f)

    /** Fitted (zoom 1) size of the picture in the container. */
    val baseW: Float get() = if (cw / ch > vw / vh) ch * vw / vh else cw
    val baseH: Float get() = if (cw / ch > vw / vh) ch else cw * vh / vw
    val w: Float get() = baseW * zoom
    val h: Float get() = baseH * zoom

    fun layout(containerW: Float, containerH: Float, videoW: Int, videoH: Int) {
        if (containerW <= 0f || containerH <= 0f) return
        val changed = containerW != cw || containerH != ch ||
            (videoW > 0 && videoH > 0 && (videoW.toFloat() != vw || videoH.toFloat() != vh))
        cw = containerW
        ch = containerH
        if (videoW > 0 && videoH > 0) {
            vw = videoW.toFloat()
            vh = videoH.toFloat()
        }
        if (changed) clamp()
    }

    fun setVideo(videoW: Int, videoH: Int) = layout(cw, ch, videoW, videoH)

    /** One finger moves the picture instead of the mouse (only while zoomed). */
    var hand by mutableStateOf(false)

    /** Where a running [zoomTo] ends (else the zoom itself). */
    var goal by mutableFloatStateOf(1f)
        private set

    /** How far an edge of the zoomed picture may leave the edge of the screen: out from under the buttons. */
    var overscroll = 0f

    fun reset() {
        zoom = 1f
        goal = 1f
        hand = false
        clamp(center = true)
    }

    /** The zoom at which small icons and buttons of the PC can be hit: about 3/4 dp per PC pixel. */
    fun readable(density: Float): Float = (vw * density * 0.75f / baseW).coerceIn(2f, MAX_ZOOM)

    /** Glides to `target`; the point `at` (normalized, usually the cursor) stays in view. */
    suspend fun zoomTo(target: Float, at: Offset) {
        goal = target.coerceIn(MIN_ZOOM, MAX_ZOOM)
        animate(zoom, goal, animationSpec = tween(Dur.BASE)) { v, _ ->
            zoomBy(v / zoom, toScreen(at.x, at.y))
            follow(at.x, at.y, Float.MAX_VALUE)
        }
    }

    /** Is this remote point on the screen? */
    fun shows(nx: Float, ny: Float): Boolean {
        val p = toScreen(nx, ny)
        return p.x in 0f..cw && p.y in 0f..ch
    }

    /** The remote point in the middle of the screen. */
    fun middle(): Offset {
        val r = toRemote(Offset(cw / 2f, ch / 2f))
        return Offset(r.x.coerceIn(0f, 1f), r.y.coerceIn(0f, 1f))
    }

    /** Container point -> normalized remote point (may lie outside 0..1). */
    fun toRemote(p: Offset) = Offset((p.x - ox) / w, (p.y - oy) / h)

    /** Normalized remote point -> container point. */
    fun toScreen(nx: Float, ny: Float) = Offset(ox + nx * w, oy + ny * h)

    fun zoomBy(factor: Float, focus: Offset) {
        val r = toRemote(focus)
        zoom = (zoom * factor).coerceIn(MIN_ZOOM, MAX_ZOOM)
        if (zoom <= MIN_ZOOM) hand = false
        ox = focus.x - r.x * w
        oy = focus.y - r.y * h
        clamp()
    }

    /** A pinch ended here: the buttons go on from this zoom. */
    fun settle() {
        goal = zoom
    }

    fun panBy(d: Offset) {
        ox += d.x
        oy += d.y
        clamp()
    }

    /** Keeps a remote point inside the view with a margin (touchpad mode when zoomed). */
    fun follow(nx: Float, ny: Float, margin: Float) {
        if (zoom <= 1f) return
        val p = toScreen(nx, ny)
        val m = margin.coerceAtMost(minOf(cw, ch) / 4f)
        if (p.x < m) ox += m - p.x
        if (p.x > cw - m) ox -= p.x - (cw - m)
        if (p.y < m) oy += m - p.y
        if (p.y > ch - m) oy -= p.y - (ch - m)
        clamp()
    }

    private fun clamp(center: Boolean = false) {
        if (cw <= 0f) return
        val o = overscroll * ((zoom - 1f) * 2f).coerceIn(0f, 1f)
        ox = if (w <= cw || center) (cw - w) / 2f else ox.coerceIn(cw - w - o, o)
        oy = if (h <= ch || center) (ch - h) / 2f else oy.coerceIn(ch - h - o, o)
    }

    companion object {
        const val MIN_ZOOM = 1f
        const val MAX_ZOOM = 10f

        /** One press of + or -. */
        const val STEP = 1.5f
    }
}

/** Gesture thresholds (dp / ms). */
private object G {
    val slop = 8.dp
    val pinchSlop = 16.dp
    val scrollStep = 12.dp
    val followMargin = 64.dp
    const val TAP_MS = 250L
    const val LONG_MS = 450L

    /** WHEEL_DELTA / 4 per scroll step: smooth enough, still moves classic list boxes. */
    const val WHEEL_STEP = 30

    /** Touchpad speed: fraction of the picture width per finger pixel at zoom 1, plus acceleration. */
    const val GAIN = 1.0f
    const val ACCEL = 0.6f
    const val ACCEL_MAX = 2.5f
}

/**
 * Touch and mouse on the video. Touchpad: one finger moves the cursor
 * relatively, tap = left click (two quick taps = double click), two-finger
 * tap = right click, two-finger drag = wheel / horizontal wheel, long press
 * then move = drag with the left button held, pinch = zoom. Direct: the
 * cursor jumps to the finger, tap = click there, drag = drag with the left
 * button, long press = right click, two fingers = pinch / wheel as above.
 * With [ViewTransform.hand] one finger moves the zoomed picture; a tap still
 * clicks. A hardware mouse (Bluetooth, DeX) maps straight to the remote cursor.
 */
suspend fun PointerInputScope.remoteGestures(
    m: SessionModel,
    t: ViewTransform,
    haptics: HapticFeedback,
) {
    val slop = G.slop.toPx()
    val pinchSlop = G.pinchSlop.toPx()
    val scrollStep = G.scrollStep.toPx()
    val margin = G.followMargin.toPx()
    awaitEachGesture {
        val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Main)
        // A hardware mouse is handled by [remoteMouse].
        if (down.type == PointerType.Mouse) return@awaitEachGesture
        val direct = m.modeState == SessionModel.Mode.DIRECT
        val hand = t.hand
        val start = down.position
        val t0 = down.uptimeMillis
        var last = start
        var maxPointers = 1
        var moved = false
        var dragging = false
        var longDone = false
        var two = Two.NONE
        var startSpread = 0f
        var lastSpread = 0f
        var lastCentroid = Offset.Zero
        var lifted = false
        var scrollX = 0f
        var scrollY = 0f
        down.consume()
        if (direct && !hand) {
            val r = t.toRemote(start)
            m.moveTo(r.x, r.y)
        }
        while (true) {
            val waitLong = !hand && !moved && !dragging && !longDone && maxPointers == 1
            val left = G.LONG_MS - (SystemClock.uptimeMillis() - t0)
            val ev = when {
                !waitLong -> awaitPointerEvent()
                left <= 0 -> null
                else -> withTimeoutOrNull(left) { awaitPointerEvent() }
            }
            if (ev == null) {
                // Long press without movement.
                longDone = true
                haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                if (direct) {
                    m.click(BUTTON_RIGHT)
                } else {
                    dragging = true
                    m.dragStart()
                }
                continue
            }
            ev.changes.forEach { it.consume() }
            val pressed = ev.changes.filter { it.pressed }
            if (pressed.isEmpty()) break
            maxPointers = maxOf(maxPointers, pressed.size)
            if (pressed.size >= 2) {
                val a = pressed[0].position
                val b = pressed[1].position
                val centroid = (a + b) / 2f
                val spread = hypot(a.x - b.x, a.y - b.y)
                if (lifted) {
                    // One finger was lifted and put down elsewhere: go on from here without a jump.
                    lifted = false
                    startSpread = spread
                    lastSpread = spread
                    lastCentroid = centroid
                }
                if (two == Two.NONE && startSpread == 0f) {
                    startSpread = spread
                    lastSpread = spread
                    lastCentroid = centroid
                    // A drag that already started ends before the two-finger gesture.
                    if (dragging) {
                        m.dragEnd()
                        dragging = false
                    }
                }
                val before = two
                two = twoFingers(two, abs(spread - startSpread), (centroid - lastCentroid).getDistance(), slop, pinchSlop)
                if (hand && two == Two.SCROLL) two = Two.PINCH
                if (two == Two.PINCH && before != Two.PINCH) lastCentroid = centroid // no jump at the start
                when (two) {
                    Two.PINCH -> {
                        if (lastSpread > 0f) t.zoomBy(spread / lastSpread, centroid)
                        t.panBy(centroid - lastCentroid)
                        lastCentroid = centroid
                    }
                    Two.SCROLL -> {
                        val d = centroid - lastCentroid
                        lastCentroid = centroid
                        scrollY += d.y
                        scrollX += d.x
                        val ny = (scrollY / scrollStep).toInt()
                        val nx = (scrollX / scrollStep).toInt()
                        if (ny != 0 || nx != 0) {
                            scrollY -= ny * scrollStep
                            scrollX -= nx * scrollStep
                            // Fingers down = content down = wheel up (natural scrolling).
                            m.wheel(ny * G.WHEEL_STEP, -nx * G.WHEEL_STEP)
                        }
                    }
                    Two.NONE -> {}
                }
                lastSpread = spread
                moved = true
                continue
            }
            if (maxPointers > 1) { // the rest of a two-finger gesture
                lifted = true
                continue
            }
            val p = pressed[0].position
            if (!moved && (p - start).getDistance() > slop) {
                moved = true
                if (direct && !longDone && !hand) {
                    dragging = true
                    m.dragStart()
                }
            }
            if (moved || dragging) {
                if (hand) {
                    t.panBy(p - last)
                } else if (direct) {
                    val r = t.toRemote(p)
                    m.moveTo(r.x, r.y)
                } else {
                    val d = p - last
                    val speed = (d.getDistance() / slop).coerceAtMost(G.ACCEL_MAX)
                    val k = G.GAIN * (1f + G.ACCEL * speed)
                    m.moveBy(d.x * k / t.w, d.y * k / t.h)
                    t.follow(m.cursorX, m.cursorY, margin)
                }
            }
            last = p
        }
        if (two == Two.PINCH) t.settle()
        // Touchpad: the cursor comes along to what the user zoomed in on. Else the
        // next move would throw the picture back, and a tap would click out of sight.
        if (!direct && !m.holdLeft && (two == Two.PINCH || hand && moved) && !t.shows(m.cursorX, m.cursorY)) {
            val c = t.middle()
            m.moveTo(c.x, c.y)
        }
        if (direct && hand && maxPointers == 1 && !moved) {
            val r = t.toRemote(start)
            m.moveTo(r.x, r.y)
        }
        val dur = SystemClock.uptimeMillis() - t0
        when {
            dragging -> m.dragEnd()
            longDone -> {}
            maxPointers == 1 && !moved && dur < G.TAP_MS + G.LONG_MS -> m.click(BUTTON_LEFT)
            maxPointers == 2 && two == Two.NONE -> m.click(BUTTON_RIGHT)
        }
    }
}

enum class Two { NONE, PINCH, SCROLL }

/**
 * What two fingers do: `spread` = how much their distance changed, `move` =
 * how far their middle went. The larger one decides: with one finger resting
 * and the other one moving, the middle moves too, but only half as far. A
 * scroll that turns into a clear pinch becomes one.
 */
fun twoFingers(now: Two, spread: Float, move: Float, slop: Float, pinchSlop: Float): Two = when {
    now == Two.PINCH -> now
    now == Two.SCROLL -> if (spread > 3 * pinchSlop) Two.PINCH else now
    spread > pinchSlop && spread > move -> Two.PINCH
    move > slop && move > spread -> Two.SCROLL
    else -> now
}

private const val BUTTON_LEFT = 1
private const val BUTTON_RIGHT = 2

/** Hardware mouse (Bluetooth, DeX): absolute position incl. hover, real buttons, wheel. */
suspend fun PointerInputScope.remoteMouse(m: SessionModel, t: ViewTransform) {
    awaitPointerEventScope {
        var last = -1
        while (true) {
            val ev = awaitPointerEvent(PointerEventPass.Initial)
            val c = ev.changes.firstOrNull { it.type == PointerType.Mouse } ?: continue
            ev.changes.forEach { it.consume() }
            val r = t.toRemote(c.position)
            if (ev.type == PointerEventType.Scroll) {
                val s = c.scrollDelta
                m.wheel(-(s.y * WHEEL_DELTA).roundToInt(), (s.x * WHEEL_DELTA).roundToInt())
                continue
            }
            var b = 0
            if (ev.buttons.isPrimaryPressed) b = b or BUTTON_LEFT
            if (ev.buttons.isSecondaryPressed) b = b or BUTTON_RIGHT
            if (ev.buttons.isTertiaryPressed) b = b or BUTTON_MIDDLE
            if (ev.type == PointerEventType.Exit) continue
            if (ev.type == PointerEventType.Move && b == last && b == 0 && !m.cursorVisible) continue
            last = b
            m.hardwareMouse(r.x, r.y, b)
        }
    }
}

private const val BUTTON_MIDDLE = 4
private const val WHEEL_DELTA = 120
