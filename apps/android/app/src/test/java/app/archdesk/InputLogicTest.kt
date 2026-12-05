package app.archdesk

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class InputLogicTest {
    @Test
    fun composingWordChangesBecomeBackspacesAndNewText() {
        assertEquals(0 to "р", TextDiff.diff("п", "пр"))
        assertEquals(1 to "", TextDiff.diff("пр", "п"))
        assertEquals(1 to "ивет", TextDiff.diff("пре", "привет"))
        assertEquals(0 to "", TextDiff.diff("same", "same"))
        // An emoji is one character on the PC: one Backspace.
        assertEquals(1 to "", TextDiff.diff("a👋", "a"))
        // A shared high surrogate is not split.
        assertEquals(1 to "😀", TextDiff.diff("👋", "😀"))
    }

    @Test
    fun asciiMapsToUsLayoutScanCodes() {
        assertEquals(Keys.Typed(Keys.Scan(0x1E), false), Keys.ascii('a'))
        assertEquals(Keys.Typed(Keys.Scan(0x1E), true), Keys.ascii('A'))
        assertEquals(Keys.Typed(Keys.Scan(0x0B), false), Keys.ascii('0'))
        assertEquals(Keys.Typed(Keys.Scan(0x02), true), Keys.ascii('!'))
        assertEquals(Keys.Typed(Keys.Scan(0x0A), true), Keys.ascii('('))
        assertEquals(Keys.Typed(Keys.Scan(0x0B), true), Keys.ascii(')'))
        assertEquals(Keys.Typed(Keys.Scan(0x28), true), Keys.ascii('"'))
        assertEquals(Keys.Typed(Keys.Scan(Keys.SPACE), false), Keys.ascii(' '))
        assertNull(Keys.ascii('ж'))
    }
}
