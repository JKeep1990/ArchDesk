package app.archdesk.ui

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

    fun reset() {
        zoom = 1f
        clamp(center = true)
    }

    /** Container point -> normalized remote point (may lie outside 0..1). */
    fun toRemote(p: Offset) = Offset((p.x - ox) / w, (p.y - oy) / h)

    /** Normalized remote point -> container point. */
    fun toScreen(nx: Float, ny: Float) = Offset(ox + nx * w, oy + ny * h)

    fun zoomBy(factor: Float, focus: Offset) {
        val r = toRemote(focus)
        zoom = (zoom * factor).coerceIn(MIN_ZOOM, MAX_ZOOM)
        ox = focus.x - r.x * w
        oy = focus.y - r.y * h
        clamp()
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
        ox = if (w <= cw || center) (cw - w) / 2f else ox.coerceIn(cw - w, 0f)
        oy = if (h <= ch || center) (ch - h) / 2f else oy.coerceIn(ch - h, 0f)
    }

    companion object {
        const val MIN_ZOOM = 1f
        const val MAX_ZOOM = 6f
    }
}

/** Gesture thresholds (dp / ms). */
private object G {
    val slop = 8.dp
    val pinchSlop = 24.dp
    val scrollStep = 12.dp
    val followMargin = 48.dp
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
 * A hardware mouse (Bluetooth, DeX) maps straight to the remote cursor.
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
        var scrollX = 0f
        var scrollY = 0f
        down.consume()
        if (direct) {
            val r = t.toRemote(start)
            m.moveTo(r.x, r.y)
        }
        while (true) {
            val waitLong = !moved && !dragging && !longDone && maxPointers == 1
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
                if (two == Two.NONE) {
                    if (abs(spread - startSpread) > pinchSlop) two = Two.PINCH
                    else if ((centroid - lastCentroid).getDistance() > slop) two = Two.SCROLL
                }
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
            if (maxPointers > 1) continue // the rest of a two-finger gesture
            val p = pressed[0].position
            if (!moved && (p - start).getDistance() > slop) {
                moved = true
                if (direct && !longDone) {
                    dragging = true
                    m.dragStart()
                }
            }
            if (moved || dragging) {
                if (direct) {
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
        val dur = SystemClock.uptimeMillis() - t0
        when {
            dragging -> m.dragEnd()
            longDone -> {}
            maxPointers == 1 && !moved && dur < G.TAP_MS + G.LONG_MS -> m.click(BUTTON_LEFT)
            maxPointers == 2 && two == Two.NONE -> m.click(BUTTON_RIGHT)
        }
    }
}

private enum class Two { NONE, PINCH, SCROLL }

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
