package app.archdesk

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import app.archdesk.core.Core
import app.archdesk.core.RemoteSession
import app.archdesk.core.ScreenInfo
import app.archdesk.core.SessionListener

/** UI state + the Rust core; callbacks arrive on Rust threads and are posted to the main thread. */
class SessionModel(private val context: Context) : SessionListener {
    enum class Screen { HOME, VIEWER }

    /** Touchpad = relative cursor (phones); Direct = the cursor jumps to the finger. */
    enum class Mode { TOUCHPAD, DIRECT }

    enum class Mod(val scan: Keys.Scan) {
        CTRL(Keys.Scan(Keys.CTRL)),
        ALT(Keys.Scan(Keys.ALT)),
        SHIFT(Keys.Scan(Keys.SHIFT)),
        WIN(Keys.Scan(Keys.WIN, true)),
    }

    /** Sticky modifier: tap = one shot (next key), long press = locked until tapped again. */
    enum class ModState { OFF, ONCE, LOCKED }

    data class ChatLine(val text: String, val mine: Boolean)

    var screen by mutableStateOf(Screen.HOME)
    var busy by mutableStateOf(false)

    /** Session state key: connecting / authenticating / waiting_consent / connected / reconnecting. */
    var state by mutableStateOf("")
    var path by mutableStateOf("")
    var error by mutableStateOf("")
    var canReconnect by mutableStateOf(false)
    var myId by mutableStateOf("")
    var stats by mutableStateOf("")
    var rttMs by mutableStateOf(-1)
    var decoderStats by mutableStateOf("")
    var firstFrame by mutableStateOf("")
    var videoW by mutableStateOf(0)
    var videoH by mutableStateOf(0)
    var hasFrame by mutableStateOf(false)
    var cursorX by mutableStateOf(0.5f)
    var cursorY by mutableStateOf(0.5f)
    var cursorVisible by mutableStateOf(false)
    var hostCaps by mutableStateOf(emptySet<String>())
    var screens by mutableStateOf(emptyList<ScreenInfo>())
    var monitor by mutableStateOf(0)
    var viewOnly by mutableStateOf(false)
    var holdLeft by mutableStateOf(false)
    val mods = mutableStateMapOf<Mod, ModState>()
    val chat = mutableStateListOf<ChatLine>()
    var unreadChat by mutableStateOf(0)
    var peerTyping by mutableStateOf(false)

    /** Short notice shown over the video (clipboard sent, fallbacks). */
    var notice by mutableStateOf("")
    var target by mutableStateOf("")
        private set

    private val main = Handler(Looper.getMainLooper())
    private val prefs = context.getSharedPreferences("archdesk", Context.MODE_PRIVATE)
    private val clipboard = context.getSystemService(ClipboardManager::class.java)
    val book = Book(context)
    private var core: Core? = null
    private var coreServer = ""
    @Volatile private var session: RemoteSession? = null
    private var lastPassword = ""
    private var rememberLast = false
    private var userClosed = false
    private var wasConnected = false
    private var lastLocalMove = 0L
    private var lastClip: String? = null
    private var textHintShown = false

    val decoder = VideoDecoder { s ->
        val text = "decoder ${s.name}${if (s.lowLatency) " (low latency)" else ""}: " +
            "%.1f ms avg, %.1f ms max".format(s.avgMs, s.maxMs)
        main.post { decoderStats = text }
    }

    var server: String
        get() = prefs.getString("server", null)?.ifEmpty { null } ?: BuildConfig.DEFAULT_SERVER
        set(v) = prefs.edit().putString("server", v.trim()).apply()

    var lastId: String
        get() = prefs.getString("last_id", "") ?: ""
        set(v) = prefs.edit().putString("last_id", v).apply()

    private var savedMode: Mode
        get() = if (prefs.getString("mode", "") == "direct") Mode.DIRECT else Mode.TOUCHPAD
        set(v) {
            prefs.edit().putString("mode", if (v == Mode.DIRECT) "direct" else "touchpad").apply()
            modeState = v
        }
    var modeState by mutableStateOf(Mode.TOUCHPAD)
        private set

    var showHud by mutableStateOf(false)
        private set

    fun toggleHud() {
        showHud = !showHud
        prefs.edit().putBoolean("hud", showHud).apply()
    }

    /** 0 Auto, 1 Speed, 2 Balance, 3 Quality (desktop toolbar presets). */
    var quality by mutableStateOf(0)
        private set

    init {
        modeState = savedMode
        showHud = prefs.getBoolean("hud", false)
        quality = prefs.getInt("quality", 0)
        // Phone -> PC: what the user copies on the phone while a session is open.
        clipboard?.addPrimaryClipChangedListener {
            if (screen != Screen.VIEWER) return@addPrimaryClipChangedListener
            val t = readClip() ?: return@addPrimaryClipChangedListener
            if (t != lastClip) {
                lastClip = t
                session?.clipboard(t)
            }
        }
    }

    /** This phone's ID before the first connect (registers if needed). */
    fun warmUp() {
        if (myId.isNotEmpty() || server.isEmpty()) return
        Thread({
            try {
                val c = core()
                c.deviceId()?.let { id -> main.post { myId = id } }
                val info = c.login()
                Log.i(TAG, "static key ${c.staticKeyHex()}")
                main.post { myId = info.deviceId }
            } catch (e: Exception) {
                Log.w(TAG, "login failed", e)
            }
        }, "login").start()
    }

    private fun core(): Core {
        val s = server
        synchronized(this) {
            core?.takeIf { coreServer == s }?.let { return it }
            core?.destroy()
            val c = Core(s, BuildConfig.DEBUG, IdentityVault(context))
            core = c
            coreServer = s
            return c
        }
    }

    fun connect(id: String, password: String, remember: Boolean) {
        if (busy) return
        busy = true
        error = ""
        canReconnect = false
        state = "connecting"
        firstFrame = ""
        stats = ""
        rttMs = -1
        decoderStats = ""
        hasFrame = false
        hostCaps = emptySet()
        screens = emptyList()
        monitor = 0
        viewOnly = false
        holdLeft = false
        mods.clear()
        chat.clear()
        unreadChat = 0
        userClosed = false
        wasConnected = false
        target = id.filter { it.isDigit() }
        lastId = target
        lastPassword = password
        rememberLast = remember
        Thread({
            try {
                val c = core()
                val info = c.login()
                main.post { myId = info.deviceId }
                Log.i(TAG, "login: id ${info.deviceId}, registration ${info.registeredMs} ms, login ${info.loginMs} ms")
                Log.i(TAG, "static key ${c.staticKeyHex()}")
                val s = c.connect(target, password, hostKey(target), this)
                session = s
                if (quality != 0) s.quality(quality.toUInt())
                main.post { screen = Screen.VIEWER }
            } catch (e: Exception) {
                Log.w(TAG, "connect failed", e)
                main.post {
                    error = e.message ?: e.toString()
                    state = ""
                    busy = false
                }
            }
        }, "connect").start()
    }

    /** Same PC and password as the last session (after a network loss). */
    fun reconnect() {
        if (target.isNotEmpty() && lastPassword.isNotEmpty()) connect(target, lastPassword, rememberLast)
    }

    fun disconnect() {
        userClosed = true
        session?.disconnect()
    }

    // ------------------------------------------------------------ mouse

    private fun norm(v: Float) = (v.coerceIn(0f, 1f) * 65535).toInt().toUInt()

    private fun held(): UInt = if (holdLeft || dragging) 1u else 0u

    private var dragging = false

    /** Moves the remote cursor to a normalized point (0..1). */
    fun moveTo(nx: Float, ny: Float) {
        cursorX = nx.coerceIn(0f, 1f)
        cursorY = ny.coerceIn(0f, 1f)
        cursorVisible = true
        lastLocalMove = SystemClock.uptimeMillis()
        session?.mouse(norm(cursorX), norm(cursorY), held(), 0, 0)
    }

    fun moveBy(dx: Float, dy: Float) = moveTo(cursorX + dx, cursorY + dy)

    /** `button`: 1 left, 2 right, 4 middle; `count` 2 = double click. */
    fun click(button: Int, count: Int = 1) {
        val b = button.toUInt()
        session?.click(norm(cursorX), norm(cursorY), held() and b.inv(), b, count.toUInt())
    }

    fun wheel(notchesY: Int, notchesX: Int) {
        session?.mouse(norm(cursorX), norm(cursorY), held(), notchesY, notchesX)
    }

    fun dragStart() {
        dragging = true
        session?.mouse(norm(cursorX), norm(cursorY), held(), 0, 0)
    }

    fun dragEnd() {
        if (!dragging) return
        dragging = false
        session?.mouse(norm(cursorX), norm(cursorY), held(), 0, 0)
    }

    fun toggleHold() {
        holdLeft = !holdLeft
        session?.mouse(norm(cursorX), norm(cursorY), held(), 0, 0)
    }

    /** Raw buttons from a hardware mouse (absolute position). */
    fun hardwareMouse(nx: Float, ny: Float, buttons: Int) {
        cursorX = nx.coerceIn(0f, 1f)
        cursorY = ny.coerceIn(0f, 1f)
        cursorVisible = true
        lastLocalMove = SystemClock.uptimeMillis()
        session?.mouse(norm(cursorX), norm(cursorY), buttons.toUInt() or held(), 0, 0)
    }

    // --------------------------------------------------------- keyboard

    fun key(scan: Int, extended: Boolean, up: Boolean) {
        session?.key(scan.toUInt(), up, extended)
    }

    /** One key press with the sticky modifiers around it; one-shot modifiers are used up. */
    fun tap(k: Keys.Scan, shift: Boolean = false) {
        val s = session ?: return
        val active = Mod.entries.filter { (mods[it] ?: ModState.OFF) != ModState.OFF }
        val extraShift = shift && Mod.SHIFT !in active
        for (m in active) s.key(m.scan.code.toUInt(), false, m.scan.extended)
        if (extraShift) s.key(Keys.SHIFT.toUInt(), false, false)
        s.key(k.code.toUInt(), false, k.extended)
        s.key(k.code.toUInt(), true, k.extended)
        if (extraShift) s.key(Keys.SHIFT.toUInt(), true, false)
        for (m in active.reversed()) s.key(m.scan.code.toUInt(), true, m.scan.extended)
        for (m in active) if (mods[m] == ModState.ONCE) mods[m] = ModState.OFF
    }

    fun tapMod(m: Mod) {
        mods[m] = if ((mods[m] ?: ModState.OFF) == ModState.OFF) ModState.ONCE else ModState.OFF
    }

    fun lockMod(m: Mod) {
        mods[m] = if (mods[m] == ModState.LOCKED) ModState.OFF else ModState.LOCKED
    }

    private fun anyMod() = mods.values.any { it != ModState.OFF }

    fun special(k: Int) {
        session?.special(k)
    }

    val textSupported: Boolean get() = CAP_TEXT in hostCaps

    /**
     * Text from the soft keyboard: line breaks are Enter key presses; with a
     * sticky modifier or a host without `input.text.v1` the characters go as
     * US-layout scan codes (ASCII only), otherwise as `TextInput` (any language).
     */
    fun typeText(text: String) {
        val s = session ?: return
        val lines = text.replace("\r\n", "\n").split('\n')
        lines.forEachIndexed { i, line ->
            if (line.isNotEmpty()) {
                if (textSupported && !anyMod()) {
                    s.text(line)
                } else {
                    var dropped = false
                    for (c in line) {
                        val t = Keys.ascii(c)
                        if (t != null) tap(t.scan, t.shift) else dropped = true
                    }
                    if (dropped && !textHintShown) {
                        textHintShown = true
                        notice = context.getString(R.string.text_fallback)
                    }
                }
            }
            if (i < lines.size - 1) tap(Keys.enter)
        }
    }

    // -------------------------------------------------------- controls

    fun chooseQuality(preset: Int) {
        quality = preset
        prefs.edit().putInt("quality", preset).apply()
        session?.quality(preset.toUInt())
    }

    fun selectMonitor(index: Int) {
        monitor = index
        session?.selectMonitor(index.toUInt())
    }

    fun chooseMode(m: Mode) {
        savedMode = m
    }

    /** Explicit "send the phone clipboard to the PC". */
    fun sendClipboard(): Boolean {
        val t = readClip() ?: return false
        lastClip = t
        session?.clipboard(t)
        notice = context.getString(R.string.clip_sent)
        return true
    }

    private fun readClip(): String? = try {
        clipboard?.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)?.toString()
            ?.takeIf { it.isNotEmpty() }
    } catch (e: Exception) {
        null
    }

    fun sendChat(text: String) {
        val t = text.trim()
        if (t.isEmpty()) return
        session?.chat(t)
        chat.add(ChatLine(t, true))
    }

    fun chatTyping() {
        session?.chatTyping()
    }

    fun chatSeen() {
        unreadChat = 0
    }

    private fun hostKey(id: String): ByteArray =
        prefs.getString("hostkey_$id", null)?.let { hex ->
            ByteArray(hex.length / 2) { hex.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
        } ?: ByteArray(0)

    // ------------------------------------------------- SessionListener

    override fun onState(state: String, detail: String) {
        Log.i(TAG, "state $state $detail")
        main.post {
            when (state) {
                "first_frame" -> firstFrame = detail
                "connected" -> {
                    this.state = "connected"
                    path = detail
                    busy = false
                    error = ""
                    if (!wasConnected) {
                        wasConnected = true
                        book.used(target, lastPassword, rememberLast)
                    }
                }
                "view_only" -> viewOnly = true
                "ended", "error" -> {
                    session = null
                    busy = false
                    this.state = ""
                    val unexpected = !userClosed && detail != "closed"
                    error = if (unexpected) detail else ""
                    canReconnect = unexpected && wasConnected
                    screen = Screen.HOME
                    cursorVisible = false
                    holdLeft = false
                    dragging = false
                    decoder.reset()
                }
                else -> this.state = state
            }
        }
    }

    override fun onStats(path: String, rttMs: UInt, kbps: UInt, fps: UInt, dropped: UInt) {
        val text = "$path  rtt $rttMs ms  $fps fps  $kbps kbit/s  lost $dropped"
        main.post {
            stats = text
            this.rttMs = rttMs.toInt()
            this.path = path
            if (state == "reconnecting") state = "connected"
        }
    }

    override fun onVideoConfig(codec: UInt, width: UInt, height: UInt, fps: UInt) {
        Log.i(TAG, "video config codec $codec ${width}x$height @$fps")
        if (codec != 1u) {
            onState("error", context.getString(R.string.err_tile_codec))
            session?.disconnect()
            return
        }
        decoder.configure(width.toInt(), height.toInt())
        main.post {
            videoW = width.toInt()
            videoH = height.toInt()
        }
    }

    override fun onFrame(data: ByteArray, key: Boolean, frameId: UInt) {
        decoder.feed(data, key)
        if (!hasFrame) main.post { hasFrame = true }
    }

    override fun onCursor(x: UInt, y: UInt, visible: Boolean) {
        main.post {
            // The finger leads while it moves; the host's position wins afterwards.
            if (SystemClock.uptimeMillis() - lastLocalMove > LOCAL_LEAD_MS) {
                cursorX = x.toFloat() / 65535f
                cursorY = y.toFloat() / 65535f
            }
            cursorVisible = visible
        }
    }

    override fun onHostKey(key: ByteArray) {
        val hex = key.joinToString("") { "%02x".format(it) }
        prefs.edit().putString("hostkey_$target", hex).apply()
    }

    override fun onCaps(caps: List<String>) {
        Log.i(TAG, "host caps $caps")
        main.post { hostCaps = caps.toSet() }
    }

    override fun onScreens(screens: List<ScreenInfo>) {
        main.post {
            this.screens = screens
            if (screens.none { it.index.toInt() == monitor }) monitor = screens.firstOrNull()?.index?.toInt() ?: 0
        }
    }

    override fun onClipboard(text: String) {
        main.post {
            lastClip = text
            try {
                clipboard?.setPrimaryClip(ClipData.newPlainText("ArchDesk", text))
            } catch (e: Exception) {
                Log.w(TAG, "clipboard", e)
            }
        }
    }

    override fun onChat(text: String, typing: Boolean) {
        main.post {
            if (typing) {
                peerTyping = true
                main.removeCallbacks(typingOff)
                main.postDelayed(typingOff, TYPING_MS)
            } else {
                peerTyping = false
                chat.add(ChatLine(text, false))
                unreadChat++
            }
        }
    }

    private val typingOff = Runnable { peerTyping = false }

    companion object {
        private const val TAG = "ArchDesk"
        const val CAP_TEXT = "input.text.v1"
        private const val LOCAL_LEAD_MS = 250L
        private const val TYPING_MS = 3000L
    }
}
