package app.archdesk.ui

import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.drawscope.Stroke as DrawStroke
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.layout
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.viewinterop.AndroidView
import app.archdesk.Keys
import app.archdesk.R
import app.archdesk.RemoteInputView
import app.archdesk.SessionModel
import app.archdesk.SessionModel.Mod
import app.archdesk.SessionModel.ModState
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlin.math.roundToInt

private enum class Panel { NONE, QUALITY, MONITOR, CLIPBOARD, CHAT }

/**
 * Remote screen: video with local zoom/pan, cursor drawn locally, touch
 * gestures ([remoteGestures]), the ArchDesk toolbar pill, mouse buttons,
 * extra keys and the soft keyboard ([RemoteInputView]).
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ViewerScreen(m: SessionModel) {
    val t = remember { ViewTransform() }
    val followMargin = with(LocalDensity.current) { Size.edge.toPx() }
    t.overscroll = followMargin
    val haptics = LocalHapticFeedback.current
    var panel by remember { mutableStateOf(Panel.NONE) }
    var toolbar by remember { mutableStateOf(true) }
    var keysBar by remember { mutableStateOf(false) }
    var confirm by remember { mutableStateOf(false) }
    var input by remember { mutableStateOf<RemoteInputView?>(null) }
    val imeVisible = WindowInsets.isImeVisible

    BackHandler {
        when {
            panel != Panel.NONE -> panel = Panel.NONE
            else -> confirm = !confirm
        }
    }

    Box(
        Modifier
            .fillMaxSize()
            .background(Palette.video)
            // The picture re-fits above the soft keyboard; cutouts stay clear of controls.
            .imePadding()
            .windowInsetsPadding(WindowInsets.displayCutout)
            .onSizeChanged {
                t.layout(it.width.toFloat(), it.height.toFloat(), m.videoW, m.videoH)
                // The keyboard came up: the place being typed into stays in sight.
                t.follow(m.cursorX, m.cursorY, followMargin)
            },
    ) {
        LaunchedEffect(m.videoW, m.videoH) { t.setVideo(m.videoW, m.videoH) }
        // Video: fitted, then scaled / shifted locally.
        AndroidView(
            factory = { ctx ->
                SurfaceView(ctx).apply {
                    holder.addCallback(object : SurfaceHolder.Callback {
                        override fun surfaceCreated(h: SurfaceHolder) = m.decoder.setSurface(h.surface)
                        override fun surfaceChanged(h: SurfaceHolder, f: Int, w: Int, hh: Int) {}
                        override fun surfaceDestroyed(h: SurfaceHolder) = m.decoder.setSurface(null)
                    })
                }
            },
            update = { v -> if (m.videoW > 0 && m.videoH > 0) v.holder.setFixedSize(m.videoW, m.videoH) },
            modifier = Modifier.layout { measurable, c ->
                val p = measurable.measure(
                    Constraints.fixed(t.w.roundToInt().coerceAtLeast(1), t.h.roundToInt().coerceAtLeast(1)),
                )
                layout(c.maxWidth, c.maxHeight) { p.place(t.ox.roundToInt(), t.oy.roundToInt()) }
            },
        )
        // Gestures + locally drawn cursor.
        Box(
            Modifier
                .fillMaxSize()
                .pointerInput(Unit) { remoteGestures(m, t, haptics) }
                .pointerInput(Unit) { remoteMouse(m, t) },
        ) {
            if (m.cursorVisible && m.hasFrame) {
                Canvas(Modifier.fillMaxSize()) {
                    val o = t.toScreen(m.cursorX, m.cursorY)
                    val s = Size.cursor.toPx()
                    val arrow = Path().apply {
                        moveTo(o.x, o.y)
                        lineTo(o.x, o.y + s)
                        lineTo(o.x + s * 0.3f, o.y + s * 0.72f)
                        lineTo(o.x + s * 0.7f, o.y + s * 0.7f)
                        close()
                    }
                    drawPath(arrow, Palette.cursorFill)
                    drawPath(arrow, Palette.cursorEdge, style = DrawStroke(width = Stroke.hairline.toPx()))
                }
            }
        }
        // Invisible editor for the soft keyboard.
        AndroidView(
            factory = { ctx -> RemoteInputView(ctx, m).also { input = it } },
            modifier = Modifier.size(Stroke.hairline),
        )

        Column(
            Modifier
                .align(Alignment.TopCenter)
                .padding(Space.s8),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(Space.s8),
        ) {
            if (toolbar) {
                Toolbar(
                    m = m,
                    panel = panel,
                    keysBar = keysBar,
                    imeVisible = imeVisible,
                    onPanel = { p -> panel = if (panel == p) Panel.NONE else p },
                    onKeyboard = { if (imeVisible) input?.hide() else input?.show() },
                    onKeys = { keysBar = !keysBar },
                    onFit = { t.reset() },
                    onHide = {
                        toolbar = false
                        panel = Panel.NONE
                    },
                    onDisconnect = { confirm = true },
                )
            } else {
                Box(
                    Modifier
                        .size(Size.handleW, Size.handleH)
                        .hud(Radius.full)
                        .clickable { toolbar = true },
                    contentAlignment = Alignment.Center,
                ) {
                    AdIcon(R.drawable.ic_chevron, Palette.hudMuted, IconSize.s, stringResource(R.string.show_toolbar))
                }
            }
            when (panel) {
                Panel.QUALITY -> QualityPanel(m)
                Panel.MONITOR -> MonitorPanel(m) { panel = Panel.NONE }
                Panel.CLIPBOARD -> ClipboardPanel(m) { panel = Panel.NONE }
                Panel.CHAT -> ChatPanel(m)
                Panel.NONE -> {}
            }
            if (m.showHud && panel == Panel.NONE) Hud(m)
            if (m.viewOnly) Notice(stringResource(R.string.view_only))
        }

        // Status over the video (connecting, waiting for the picture, reconnecting).
        if (!m.hasFrame || m.state == "reconnecting") {
            StatusCard(
                if (m.state == "connected" || m.state.isEmpty()) {
                    stringResource(R.string.st_waiting_video)
                } else {
                    stateText(m.state)
                },
                Modifier.align(Alignment.Center),
            )
        }

        Column(
            Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .padding(Space.s8),
            horizontalAlignment = Alignment.End,
            verticalArrangement = Arrangement.spacedBy(Space.s8),
        ) {
            if (m.notice.isNotEmpty()) {
                LaunchedEffect(m.notice) {
                    delay(NOTICE_MS)
                    m.notice = ""
                }
                Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) { Notice(m.notice) }
            }
            // Side by side where there is room, else one above the other.
            FlowRow(
                Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(Space.s8, Alignment.End),
                verticalArrangement = Arrangement.spacedBy(Space.s8),
            ) {
                ZoomButtons(m, t)
                MouseButtons(m)
            }
            if (keysBar) ExtraKeys(m)
        }

        if (confirm) {
            ModalCard(onDismiss = { confirm = false }) {
                Text(
                    stringResource(R.string.disconnect_q, groupId(m.target)),
                    style = Type.subtitle,
                    color = Palette.text,
                )
                ModalButtons {
                    SecondaryButton(stringResource(R.string.cancel)) { confirm = false }
                    SecondaryButton(stringResource(R.string.disconnect), danger = true) {
                        confirm = false
                        m.disconnect()
                    }
                }
            }
        }
    }
}

private const val NOTICE_MS = 3500L

@Composable
private fun Toolbar(
    m: SessionModel,
    panel: Panel,
    keysBar: Boolean,
    imeVisible: Boolean,
    onPanel: (Panel) -> Unit,
    onKeyboard: () -> Unit,
    onKeys: () -> Unit,
    onFit: () -> Unit,
    onHide: () -> Unit,
    onDisconnect: () -> Unit,
) {
    // Disconnect stays visible; the rest scrolls when the screen is narrow.
    Row(
        Modifier
            .hud(Radius.full)
            .padding(horizontal = Space.s8, vertical = Space.tight),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Row(
            Modifier
                .weight(1f, fill = false)
                .horizontalScroll(rememberScrollState()),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(Space.tight),
        ) {
            ToolbarItems(m, panel, keysBar, imeVisible, onPanel, onKeyboard, onKeys, onFit, onHide)
        }
        HudDivider()
        HudButton(R.drawable.ic_disconnect, stringResource(R.string.disconnect), danger = true, onClick = onDisconnect)
    }
}

@Composable
private fun ToolbarItems(
    m: SessionModel,
    panel: Panel,
    keysBar: Boolean,
    imeVisible: Boolean,
    onPanel: (Panel) -> Unit,
    onKeyboard: () -> Unit,
    onKeys: () -> Unit,
    onFit: () -> Unit,
    onHide: () -> Unit,
) {
    run {
        Latency(m)
        HudDivider()
        val touchpad = m.modeState == SessionModel.Mode.TOUCHPAD
        HudButton(
            if (touchpad) R.drawable.ic_touchpad else R.drawable.ic_touch,
            stringResource(if (touchpad) R.string.mode_touchpad else R.string.mode_direct),
        ) { m.chooseMode(if (touchpad) SessionModel.Mode.DIRECT else SessionModel.Mode.TOUCHPAD) }
        HudButton(R.drawable.ic_keyboard, stringResource(R.string.keyboard), active = imeVisible, onClick = onKeyboard)
        HudButton(R.drawable.ic_input, stringResource(R.string.extra_keys), active = keysBar, onClick = onKeys)
        HudButton(R.drawable.ic_chart, stringResource(R.string.quality), active = panel == Panel.QUALITY) {
            onPanel(Panel.QUALITY)
        }
        HudButton(
            R.drawable.ic_monitor,
            stringResource(R.string.monitor),
            active = panel == Panel.MONITOR,
            enabled = m.screens.size > 1,
        ) { onPanel(Panel.MONITOR) }
        HudButton(R.drawable.ic_clipboard, stringResource(R.string.clipboard), active = panel == Panel.CLIPBOARD) {
            onPanel(Panel.CLIPBOARD)
        }
        HudButton(
            R.drawable.ic_chat,
            stringResource(R.string.chat),
            active = panel == Panel.CHAT,
            badge = m.unreadChat > 0,
        ) { onPanel(Panel.CHAT) }
        HudButton(R.drawable.ic_eye, stringResource(R.string.stats), active = m.showHud) { m.toggleHud() }
        HudButton(R.drawable.ic_fullscreen, stringResource(R.string.fit_screen), onClick = onFit)
        HudButton(R.drawable.ic_close, stringResource(R.string.hide_toolbar), onClick = onHide)
    }
}

/** Round-trip time, coloured like the desktop toolbar's signal indicator. */
@Composable
private fun Latency(m: SessionModel) {
    val ms = m.rttMs
    val c = when {
        ms < 0 -> Palette.hudMuted
        ms < GOOD_RTT -> Palette.success
        ms < FAIR_RTT -> Palette.warning
        else -> Palette.danger
    }
    Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.padding(horizontal = Space.tight)) {
        Box(
            Modifier
                .size(Size.dot)
                .clip(Radius.full)
                .background(c),
        )
        Spacer(Modifier.size(Space.inline))
        Text(if (ms < 0) "—" else stringResource(R.string.unit_ms, ms), style = Type.monoStrong, color = c)
    }
}

private const val GOOD_RTT = 80
private const val FAIR_RTT = 200

@Composable
private fun Hud(m: SessionModel) {
    Column(
        Modifier
            .hud(Radius.md)
            .padding(horizontal = Space.controlX, vertical = Space.s8),
        verticalArrangement = Arrangement.spacedBy(Space.tight),
    ) {
        Text(stateText(m.state), style = Type.smallStrong, color = Palette.hudText)
        if (m.stats.isNotEmpty()) Text(m.stats, style = Type.monoSm, color = Palette.hudMuted)
        if (m.decoderStats.isNotEmpty()) Text(m.decoderStats, style = Type.monoSm, color = Palette.hudMuted)
        if (m.firstFrame.isNotEmpty()) Text(m.firstFrame, style = Type.monoSm, color = Palette.hudMuted)
    }
}

@Composable
private fun Notice(text: String) {
    Text(
        text,
        style = Type.small,
        color = Palette.hudText,
        modifier = Modifier
            .widthIn(max = Size.panelW)
            .hud(Radius.md)
            .padding(horizontal = Space.controlX, vertical = Space.s8),
    )
}

@Composable
private fun StatusCard(text: String, modifier: Modifier) {
    Row(
        modifier
            .hud()
            .padding(horizontal = Space.s16, vertical = Space.s12),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CircularProgressIndicator(
            modifier = Modifier.size(Size.spinner),
            color = Palette.accent,
            strokeWidth = Stroke.focus,
        )
        Spacer(Modifier.size(Space.s12))
        Text(text, style = Type.bodyStrong, color = Palette.hudText)
    }
}

@Composable
private fun QualityPanel(m: SessionModel) {
    HudPanel(stringResource(R.string.quality)) {
        Segmented(
            listOf(
                stringResource(R.string.q_auto),
                stringResource(R.string.q_speed),
                stringResource(R.string.q_balance),
                stringResource(R.string.q_quality),
            ),
            m.quality,
        ) { m.chooseQuality(it) }
    }
}

@Composable
private fun MonitorPanel(m: SessionModel, onDone: () -> Unit) {
    HudPanel(stringResource(R.string.monitor)) {
        for (s in m.screens) {
            val on = s.index.toInt() == m.monitor
            val primary = if (s.primary) " · ${stringResource(R.string.monitor_primary)}" else ""
            Row(
                Modifier
                    .fillMaxWidth()
                    .height(Size.default)
                    .clip(Radius.md)
                    .background(if (on) Palette.accentSoft else Palette.control)
                    .clickable {
                        m.selectMonitor(s.index.toInt())
                        onDone()
                    }
                    .padding(horizontal = Space.controlX),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                AdIcon(R.drawable.ic_monitor, if (on) Palette.accent else Palette.hudText, IconSize.s)
                Spacer(Modifier.size(Space.inline))
                Text(
                    stringResource(R.string.monitor_n, s.index.toInt() + 1) + primary,
                    style = Type.bodyStrong,
                    color = if (on) Palette.accent else Palette.hudText,
                    modifier = Modifier.weight(1f),
                )
                Text("${s.width}×${s.height}", style = Type.monoSm, color = Palette.hudMuted)
            }
        }
    }
}

@Composable
private fun ClipboardPanel(m: SessionModel, onDone: () -> Unit) {
    HudPanel(stringResource(R.string.clipboard)) {
        Text(stringResource(R.string.clip_auto), style = Type.small, color = Palette.hudMuted)
        val empty = stringResource(R.string.clip_empty)
        PrimaryButton(stringResource(R.string.clip_send), icon = R.drawable.ic_clipboard) {
            if (!m.sendClipboard()) m.notice = empty
            onDone()
        }
    }
}

@Composable
private fun ChatPanel(m: SessionModel) {
    var text by remember { mutableStateOf("") }
    // A hardware keyboard types here, not on the PC, while the chat is open.
    DisposableEffect(Unit) {
        m.releaseKeys()
        m.typingLocally = true
        onDispose { m.typingLocally = false }
    }
    val list = rememberLazyListState()
    LaunchedEffect(m.chat.size) {
        m.chatSeen()
        if (m.chat.isNotEmpty()) list.animateScrollToItem(m.chat.size - 1)
    }
    HudPanel(stringResource(R.string.chat) + if (m.peerTyping) " · ${stringResource(R.string.chat_typing)}" else "") {
        if (m.chat.isEmpty()) {
            Text(stringResource(R.string.chat_empty), style = Type.small, color = Palette.hudMuted)
        } else {
            LazyColumn(
                state = list,
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(max = Size.panelMaxH / 2),
                verticalArrangement = Arrangement.spacedBy(Space.tight),
            ) {
                items(m.chat) { line ->
                    Box(Modifier.fillMaxWidth(), contentAlignment = if (line.mine) Alignment.CenterEnd else Alignment.CenterStart) {
                        Text(
                            line.text,
                            style = Type.body,
                            color = if (line.mine) Palette.onAccent else Palette.text,
                            modifier = Modifier
                                .clip(Radius.md)
                                .background(if (line.mine) Palette.accent else Palette.control)
                                .padding(horizontal = Space.controlX, vertical = Space.tight),
                        )
                    }
                }
            }
        }
        val send = {
            m.sendChat(text)
            text = ""
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(Space.inline)) {
            Box(
                Modifier
                    .weight(1f)
                    .height(Size.default)
                    .clip(Radius.md)
                    .background(Palette.inputInset)
                    .border(Stroke.hairline, Palette.border, Radius.md)
                    .padding(horizontal = Space.controlX),
                contentAlignment = Alignment.CenterStart,
            ) {
                if (text.isEmpty()) Text(stringResource(R.string.chat_hint), style = Type.body, color = Palette.text5)
                BasicTextField(
                    value = text,
                    onValueChange = {
                        text = it
                        m.chatTyping()
                    },
                    singleLine = true,
                    textStyle = Type.body.copy(color = Palette.text),
                    cursorBrush = SolidColor(Palette.accent),
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                    keyboardActions = KeyboardActions(onSend = { send() }),
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            HudButton(R.drawable.ic_arrow, stringResource(R.string.send), active = text.isNotBlank()) { send() }
        }
    }
}

/**
 * Zoom out / in around the cursor; the number between them switches between
 * the whole screen and a size at which small icons can be hit. While zoomed:
 * one finger moves the picture ([ViewTransform.hand]).
 */
@Composable
private fun ZoomButtons(m: SessionModel, t: ViewTransform) {
    val scope = rememberCoroutineScope()
    val density = LocalDensity.current.density
    var job by remember { mutableStateOf<Job?>(null) }
    fun go(target: Float) {
        val cursor = Offset(m.cursorX, m.cursorY)
        val at = if (m.cursorVisible && t.shows(cursor.x, cursor.y)) cursor else t.middle()
        job?.cancel()
        job = scope.launch { t.zoomTo(target, at) }
    }
    val zoomed = t.zoom > ViewTransform.MIN_ZOOM
    Row(
        Modifier
            .hud(Radius.full)
            .padding(horizontal = Space.s8, vertical = Space.tight),
        horizontalArrangement = Arrangement.spacedBy(Space.tight),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        HudButton(R.drawable.ic_minus, stringResource(R.string.zoom_out), enabled = zoomed) {
            go(t.goal / ViewTransform.STEP)
        }
        val label = stringResource(if (zoomed) R.string.fit_screen else R.string.zoom_small)
        Box(
            Modifier
                .height(Size.default)
                .widthIn(min = Size.pill)
                .clip(Radius.md)
                .clickable(onClickLabel = label) {
                    go(if (zoomed) ViewTransform.MIN_ZOOM else t.readable(density))
                },
            contentAlignment = Alignment.Center,
        ) {
            Text(
                "×" + "%.1f".format(t.zoom).removeSuffix(".0").removeSuffix(",0"),
                style = Type.monoStrong,
                color = if (zoomed) Palette.accent else Palette.hudText,
                maxLines = 1,
            )
        }
        HudButton(
            R.drawable.ic_plus,
            stringResource(R.string.zoom_in),
            enabled = t.zoom < ViewTransform.MAX_ZOOM,
        ) { go(t.goal * ViewTransform.STEP) }
        if (zoomed) {
            HudButton(R.drawable.ic_move, stringResource(R.string.move_picture), active = t.hand) { t.hand = !t.hand }
        }
    }
}

/** Left / double / right click at the cursor and "hold left" for drags. */
@Composable
private fun MouseButtons(m: SessionModel) {
    Row(
        Modifier
            .hud(Radius.full)
            .padding(horizontal = Space.s8, vertical = Space.tight),
        horizontalArrangement = Arrangement.spacedBy(Space.tight),
    ) {
        HudButton(R.drawable.ic_mouse_left, stringResource(R.string.left_click)) { m.click(1) }
        HudButton(R.drawable.ic_mouse_double, stringResource(R.string.double_click)) { m.click(1, 2) }
        HudButton(R.drawable.ic_mouse_right, stringResource(R.string.right_click)) { m.click(2) }
        HudButton(R.drawable.ic_mouse_hold, stringResource(R.string.hold_left), active = m.holdLeft) { m.toggleHold() }
    }
}

/** Esc, Tab, sticky Ctrl/Alt/Shift/Win, arrows, navigation, F1-F12, Ctrl+Alt+Del, Alt+Tab, PrtSc. */
@Composable
private fun ExtraKeys(m: SessionModel) {
    Row(
        Modifier
            .fillMaxWidth()
            .hud()
            .horizontalScroll(rememberScrollState())
            .padding(Space.tight),
        horizontalArrangement = Arrangement.spacedBy(Space.tight),
    ) {
        KeyChip("Esc") { m.tap(Keys.esc) }
        KeyChip("Tab") { m.tap(Keys.tab) }
        ModChip("Ctrl", m, Mod.CTRL)
        ModChip("Alt", m, Mod.ALT)
        ModChip("Shift", m, Mod.SHIFT)
        ModChip("Win", m, Mod.WIN)
        KeyChip("←") { m.tap(Keys.left) }
        KeyChip("↑") { m.tap(Keys.up) }
        KeyChip("↓") { m.tap(Keys.down) }
        KeyChip("→") { m.tap(Keys.right) }
        KeyChip("Home") { m.tap(Keys.home) }
        KeyChip("End") { m.tap(Keys.end) }
        KeyChip("PgUp") { m.tap(Keys.pgUp) }
        KeyChip("PgDn") { m.tap(Keys.pgDn) }
        KeyChip("Ins") { m.tap(Keys.ins) }
        KeyChip("Del") { m.tap(Keys.del) }
        Keys.f.forEachIndexed { i, k -> KeyChip("F${i + 1}") { m.tap(k) } }
        KeyChip("Ctrl+Alt+Del", danger = true) { m.special(Keys.SPECIAL_CTRL_ALT_DEL) }
        KeyChip("Alt+Tab") { m.special(Keys.SPECIAL_ALT_TAB) }
        KeyChip("PrtSc") { m.special(Keys.SPECIAL_PRINT_SCREEN) }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun KeyChip(
    label: String,
    state: ModState = ModState.OFF,
    danger: Boolean = false,
    onLongClick: (() -> Unit)? = null,
    onClick: () -> Unit,
) {
    val bg = when (state) {
        ModState.OFF -> if (danger) Palette.dangerSoft else Palette.control
        ModState.ONCE -> Palette.accentSoft
        ModState.LOCKED -> Palette.accent
    }
    val fg = when (state) {
        ModState.OFF -> if (danger) Palette.danger else Palette.hudText
        ModState.ONCE -> Palette.accent
        ModState.LOCKED -> Palette.onAccent
    }
    Column(
        Modifier
            .height(Size.key)
            .widthIn(min = Size.key)
            .clip(Radius.md)
            .background(bg)
            // One shot: accent ring (visible also with high-contrast text); locked: filled.
            .border(
                if (state == ModState.ONCE) Stroke.focus else Stroke.hairline,
                if (state == ModState.ONCE) Palette.accent else Palette.hudBorder,
                Radius.md,
            )
            .combinedClickable(onClick = onClick, onLongClick = onLongClick)
            .padding(horizontal = Space.controlX),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Text(label, style = Type.smallStrong, color = fg, maxLines = 1)
        // Locked: a bar under the label (also readable without colour).
        if (state == ModState.LOCKED) {
            Box(
                Modifier
                    .size(Size.check, Stroke.focus)
                    .clip(Radius.full)
                    .background(Palette.onAccent),
            )
        }
    }
}

/**
 * Sticky modifier: tap = one shot (accent outline), long press = locked
 * (filled, with a bar); Win tapped again while one-shot = the Win key itself
 * (Start menu).
 */
@Composable
private fun ModChip(label: String, m: SessionModel, mod: Mod) {
    val st = m.mods[mod] ?: ModState.OFF
    KeyChip(label, state = st, onLongClick = { m.lockMod(mod) }) {
        if (mod == Mod.WIN && st == ModState.ONCE) {
            m.mods[mod] = ModState.OFF
            m.special(Keys.SPECIAL_WIN)
        } else {
            m.tapMod(mod)
        }
    }
}
