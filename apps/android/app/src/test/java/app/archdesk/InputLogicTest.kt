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

    @Test
    fun gopBufferReplaysAWholeRunOrNothing() {
        fun f(n: Int) = ByteArray(10) { n.toByte() }
        val g = GopBuffer(maxFrames = 3, maxBytes = 1000)
        g.add(f(1), key = false)
        assertEquals("no keyframe yet", 0, g.frames().size)
        g.add(f(2), key = true)
        g.add(f(3), key = false)
        assertEquals(listOf(2, 3), g.frames().map { it[0].toInt() })
        g.add(f(4), key = false)
        g.add(f(5), key = false)
        assertEquals("over the limit: dropped as a whole", 0, g.frames().size)
        g.add(f(6), key = false)
        assertEquals("no run without its keyframe", 0, g.frames().size)
        g.add(ByteArray(5000) { 7 }, key = true)
        assertEquals("a big keyframe alone is kept", 1, g.frames().size)
        g.add(f(8), key = false)
        assertEquals(0, g.frames().size)
    }

    @Test
    fun coreReasonsAreRecognised() {
        // Texts of crates/signal, crates/session, crates/proto, crates/mobile and the server.
        assertEquals(Reason.WRONG_PASSWORD, Reason.of("wrong password"))
        assertEquals(Reason.LOCKED_OUT, Reason.of("locked out for 30 s after wrong passwords"))
        assertEquals(Reason.LOCKED_OUT, Reason.of("too many wrong passwords"))
        assertEquals(Reason.OFFLINE, Reason.of("the remote device is offline"))
        assertEquals(Reason.DECLINED, Reason.of("declined by the remote user"))
        assertEquals(Reason.NO_ANSWER, Reason.of("the remote user did not answer"))
        assertEquals(Reason.NO_ANSWER, Reason.of("timed out waiting for the remote side"))
        assertEquals(Reason.LIMITED, Reason.of("too many connect requests (retry in 5 s)"))
        assertEquals(Reason.BAD_ID, Reason.of("the ID contains a typo (check digit mismatch)"))
        assertEquals(Reason.KEY_CHANGED, Reason.of("the remote PC presented a different key than before; session stopped"))
        assertEquals(Reason.LOST, Reason.of("signaling connection lost"))
        assertEquals(Reason.NO_SERVER, Reason.of("cannot resolve example.org: no address"))
        assertNull(Reason.of("something new"))
    }
}
