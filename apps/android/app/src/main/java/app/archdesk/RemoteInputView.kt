package app.archdesk

import android.content.Context
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager

/**
 * An invisible editor that takes the soft keyboard's output and forwards it
 * to the remote PC without keeping any text: committed text and changes of
 * the composing word become `typeText` (new characters) and Backspace presses
 * (removed ones); Enter, Backspace and other keys stay key presses.
 */
class RemoteInputView(context: Context, private val model: SessionModel) : View(context) {
    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(out: EditorInfo): InputConnection {
        out.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        out.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE or
            // What is typed on the PC (passwords too) must not teach the phone's keyboard.
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        out.initialSelStart = 0
        out.initialSelEnd = 0
        return Conn()
    }

    fun show() {
        requestFocus()
        context.getSystemService(InputMethodManager::class.java)?.showSoftInput(this, 0)
    }

    fun hide() {
        context.getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(windowToken, 0)
    }

    private inner class Conn : BaseInputConnection(this@RemoteInputView, false) {
        /** The word the keyboard is composing, as already typed on the PC. */
        private var composing = ""

        private fun replace(old: String, new: String) {
            val (back, add) = TextDiff.diff(old, new)
            repeat(back) { model.tap(Keys.backspace) }
            if (add.isNotEmpty()) model.typeText(add)
        }

        override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
            replace(composing, text?.toString() ?: "")
            composing = ""
            return true
        }

        override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val t = text?.toString() ?: ""
            replace(composing, t)
            composing = t
            return true
        }

        override fun finishComposingText(): Boolean {
            composing = ""
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            repeat(beforeLength.coerceAtMost(MAX_DELETE)) { model.tap(Keys.backspace) }
            repeat(afterLength.coerceAtMost(MAX_DELETE)) { model.tap(Keys.del) }
            return true
        }

        override fun performEditorAction(actionCode: Int): Boolean {
            model.tap(Keys.enter)
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (event.action != KeyEvent.ACTION_DOWN) return true
            when (event.keyCode) {
                KeyEvent.KEYCODE_DEL -> {
                    composing = ""
                    model.tap(Keys.backspace)
                }
                KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> {
                    composing = ""
                    model.tap(Keys.enter)
                }
                else -> {
                    val c = event.unicodeChar
                    val s = Keys.scan(event.keyCode)
                    when {
                        s != null -> model.tap(s, event.isShiftPressed)
                        c > 0 -> model.typeText(String(Character.toChars(c)))
                    }
                }
            }
            return true
        }
    }

    private companion object {
        const val MAX_DELETE = 64
    }
}

/** What to send when the composing text changes from `old` to `new`. */
object TextDiff {
    /** (Backspaces for the removed characters, text to type). Counts code points (an emoji = one Backspace). */
    fun diff(old: String, new: String): Pair<Int, String> {
        var p = 0
        val n = minOf(old.length, new.length)
        while (p < n && old[p] == new[p]) p++
        // Never split a surrogate pair.
        if (p > 0 && Character.isHighSurrogate(old[p - 1])) p--
        val removed = old.codePointCount(p, old.length)
        return removed to new.substring(p)
    }
}
