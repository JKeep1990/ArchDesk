package app.archdesk

import android.os.Bundle
import android.view.InputDevice
import android.view.KeyEvent
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.enableEdgeToEdge
import androidx.activity.compose.setContent
import androidx.compose.runtime.LaunchedEffect
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import app.archdesk.ui.ArchDeskTheme
import app.archdesk.ui.HomeScreen
import app.archdesk.ui.ViewerScreen

class MainActivity : ComponentActivity() {
    private lateinit var model: SessionModel

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // configChanges in the manifest: rotation does not recreate the activity.
        model = SessionModel(applicationContext)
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

    /** Closing the app (not rotating) ends the session at once instead of leaving the PC waiting. */
    override fun onDestroy() {
        if (isFinishing) model.disconnect()
        super.onDestroy()
    }

    /** During a session: screen stays on, system bars hidden (swipe shows them). */
    private fun viewing(on: Boolean) {
        val c = WindowInsetsControllerCompat(window, window.decorView)
        if (on) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            c.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            c.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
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
            if (physical && s != null && event.keyCode != KeyEvent.KEYCODE_BACK &&
                (event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP)
            ) {
                model.key(s.code, s.extended, event.action == KeyEvent.ACTION_UP)
                return true
            }
        }
        return super.dispatchKeyEvent(event)
    }
}
