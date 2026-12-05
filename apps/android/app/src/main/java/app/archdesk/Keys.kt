package app.archdesk

import android.view.KeyEvent

/** PC set-1 scan codes (what `KeyEvent.scancode` carries) for Android key codes and ASCII. */
object Keys {
    data class Scan(val code: Int, val extended: Boolean = false)

    /** A character on the US layout: its key and whether Shift is needed. */
    data class Typed(val scan: Scan, val shift: Boolean)

    const val ESC = 0x01
    const val TAB = 0x0F
    const val ENTER = 0x1C
    const val BACKSPACE = 0x0E
    const val SPACE = 0x39
    const val CTRL = 0x1D
    const val ALT = 0x38
    const val SHIFT = 0x2A
    const val WIN = 0x5B

    val esc = Scan(ESC)
    val tab = Scan(TAB)
    val enter = Scan(ENTER)
    val backspace = Scan(BACKSPACE)
    val del = Scan(0x53, true)
    val ins = Scan(0x52, true)
    val home = Scan(0x47, true)
    val end = Scan(0x4F, true)
    val pgUp = Scan(0x49, true)
    val pgDn = Scan(0x51, true)
    val up = Scan(0x48, true)
    val down = Scan(0x50, true)
    val left = Scan(0x4B, true)
    val right = Scan(0x4D, true)

    /** F1..F12. */
    val f = listOf(0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58).map { Scan(it) }

    /** `SpecialKey.Key` values. */
    const val SPECIAL_CTRL_ALT_DEL = 1
    const val SPECIAL_WIN = 2
    const val SPECIAL_ALT_TAB = 3
    const val SPECIAL_PRINT_SCREEN = 4

    private val letters = intArrayOf(
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    )
    private val digits = intArrayOf(0x0B, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A)

    /** US-layout punctuation: char -> (scan, shift). */
    private val punct: Map<Char, Typed> = buildMap {
        fun k(code: Int, plain: Char, shifted: Char) {
            put(plain, Typed(Scan(code), false))
            put(shifted, Typed(Scan(code), true))
        }
        k(0x29, '`', '~')
        k(0x0C, '-', '_')
        k(0x0D, '=', '+')
        k(0x1A, '[', '{')
        k(0x1B, ']', '}')
        k(0x2B, '\\', '|')
        k(0x27, ';', ':')
        k(0x28, '\'', '"')
        k(0x33, ',', '<')
        k(0x34, '.', '>')
        k(0x35, '/', '?')
        "!@#$%^&*()".forEachIndexed { i, c -> put(c, Typed(Scan(digits[(i + 1) % 10]), true)) }
        put(' ', Typed(Scan(SPACE), false))
    }

    /** How to type an ASCII character by scan codes (hosts without `input.text.v1`). */
    fun ascii(c: Char): Typed? = when (c) {
        in 'a'..'z' -> Typed(Scan(letters[c - 'a']), false)
        in 'A'..'Z' -> Typed(Scan(letters[c - 'A']), true)
        in '0'..'9' -> Typed(Scan(digits[c - '0']), false)
        else -> punct[c]
    }

    fun scan(keyCode: Int): Scan? = when (keyCode) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> Scan(letters[keyCode - KeyEvent.KEYCODE_A])
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> Scan(digits[keyCode - KeyEvent.KEYCODE_0])
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> f[keyCode - KeyEvent.KEYCODE_F1]
        KeyEvent.KEYCODE_SPACE -> Scan(SPACE)
        KeyEvent.KEYCODE_ENTER -> enter
        KeyEvent.KEYCODE_NUMPAD_ENTER -> Scan(ENTER, true)
        KeyEvent.KEYCODE_DEL -> backspace
        KeyEvent.KEYCODE_FORWARD_DEL -> del
        KeyEvent.KEYCODE_INSERT -> ins
        KeyEvent.KEYCODE_MOVE_HOME -> home
        KeyEvent.KEYCODE_MOVE_END -> end
        KeyEvent.KEYCODE_PAGE_UP -> pgUp
        KeyEvent.KEYCODE_PAGE_DOWN -> pgDn
        KeyEvent.KEYCODE_ESCAPE -> esc
        KeyEvent.KEYCODE_TAB -> tab
        KeyEvent.KEYCODE_SHIFT_LEFT -> Scan(SHIFT)
        KeyEvent.KEYCODE_SHIFT_RIGHT -> Scan(0x36)
        KeyEvent.KEYCODE_CTRL_LEFT -> Scan(CTRL)
        KeyEvent.KEYCODE_CTRL_RIGHT -> Scan(CTRL, true)
        KeyEvent.KEYCODE_ALT_LEFT -> Scan(ALT)
        KeyEvent.KEYCODE_ALT_RIGHT -> Scan(ALT, true)
        KeyEvent.KEYCODE_META_LEFT -> Scan(WIN, true)
        KeyEvent.KEYCODE_META_RIGHT -> Scan(0x5C, true)
        KeyEvent.KEYCODE_CAPS_LOCK -> Scan(0x3A)
        KeyEvent.KEYCODE_DPAD_UP -> up
        KeyEvent.KEYCODE_DPAD_DOWN -> down
        KeyEvent.KEYCODE_DPAD_LEFT -> left
        KeyEvent.KEYCODE_DPAD_RIGHT -> right
        KeyEvent.KEYCODE_GRAVE -> Scan(0x29)
        KeyEvent.KEYCODE_MINUS -> Scan(0x0C)
        KeyEvent.KEYCODE_EQUALS -> Scan(0x0D)
        KeyEvent.KEYCODE_LEFT_BRACKET -> Scan(0x1A)
        KeyEvent.KEYCODE_RIGHT_BRACKET -> Scan(0x1B)
        KeyEvent.KEYCODE_BACKSLASH -> Scan(0x2B)
        KeyEvent.KEYCODE_SEMICOLON -> Scan(0x27)
        KeyEvent.KEYCODE_APOSTROPHE -> Scan(0x28)
        KeyEvent.KEYCODE_COMMA -> Scan(0x33)
        KeyEvent.KEYCODE_PERIOD -> Scan(0x34)
        KeyEvent.KEYCODE_SLASH -> Scan(0x35)
        else -> null
    }
}
