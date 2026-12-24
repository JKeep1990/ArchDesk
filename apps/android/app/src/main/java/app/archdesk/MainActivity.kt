package app.archdesk

import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.view.InputDevice
import android.view.KeyEvent
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.enableEdgeToEdge
import androidx.activity.compose.setContent
import androidx.activity.viewModels
import androidx.compose.runtime.LaunchedEffect
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import app.archdesk.ui.ArchDeskTheme
import app.archdesk.ui.HomeScreen
import app.archdesk.ui.ViewerScreen

class MainActivity : ComponentActivity() {
    private val model: SessionModel by viewModels {
        viewModelFactory { initializer { SessionModel(applicationContext) } }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Edge to edge: screens pad themselves (system bars, IME insets).
        enableEdgeToEdge()
        setContent {
            ArchDeskTheme {
                when (model.screen) {
                    SessionModel.Screen.HOME -> HomeScreen(model)
                    SessionModel.Screen.VIEWER -> ViewerScreen(model)
                }
                LaunchedEffect(model.screen) { viewing(model.screen == SessionModel.Screen.VIEWER) }
            }
        }
    }

    /** Keeps the Wi-Fi radio awake while viewing: power save adds up to 100 ms of delay in bursts. */
    private val wifi: WifiManager.WifiLock? by lazy {
        @Suppress("DEPRECATION")
        val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            WifiManager.WIFI_MODE_FULL_LOW_LATENCY
        } else {
            WifiManager.WIFI_MODE_FULL_HIGH_PERF
        }
        applicationContext.getSystemService(WifiManager::class.java)
            ?.createWifiLock(mode, "archdesk:viewer")
            ?.apply { setReferenceCounted(false) }
    }

    override fun onStart() {
        super.onStart()
        model.foreground()
    }

    override fun onStop() {
        // A recreated activity comes right back.
        if (!isChangingConfigurations) model.background()
        super.onStop()
    }

    override fun onDestroy() {
        if (wifi?.isHeld == true) wifi?.release()
        super.onDestroy()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) model.releaseKeys()
    }

    /** During a session: screen stays on, system bars hidden (swipe shows them). */
    private fun viewing(on: Boolean) {
        val c = WindowInsetsControllerCompat(window, window.decorView)
        if (on) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            wifi?.acquire()
            c.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            c.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            if (wifi?.isHeld == true) wifi?.release()
            c.show(WindowInsetsCompat.Type.systemBars())
        }
    }

    /** Hardware keyboard (Bluetooth, DeX) -> remote key presses while viewing. */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (model.screen == SessionModel.Screen.VIEWER) {
            // A mouse's right button arrives as BACK when unhandled: never leave the session for it.
            if (event.keyCode == KeyEvent.KEYCODE_BACK && event.isFromSource(InputDevice.SOURCE_MOUSE)) return true
            val physical = event.device?.let { !it.isVirtual } ?: false
            val s = Keys.scan(event.keyCode)
            if (physical && !model.typingLocally && s != null && event.keyCode != KeyEvent.KEYCODE_BACK &&
                (event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP)
            ) {
                model.key(s, event.action == KeyEvent.ACTION_UP)
                return true
            }
        }
        return super.dispatchKeyEvent(event)
    }
}
