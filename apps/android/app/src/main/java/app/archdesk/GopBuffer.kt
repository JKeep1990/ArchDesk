package app.archdesk

/**
 * The frames since the last keyframe, so a restarted decoder shows the
 * picture at once. Hosts send keyframes only on demand, so this can be a long
 * run: past the limits it is dropped as a whole (a run with a hole would
 * decode to garbage) and the decoder asks for a new keyframe instead.
 */
class GopBuffer(private val maxFrames: Int, private val maxBytes: Int) {
    private val frames = ArrayList<ByteArray>()
    private var bytes = 0

    fun add(data: ByteArray, key: Boolean) {
        if (key) {
            clear()
        } else if (frames.isEmpty()) {
            return // no keyframe to start from (or the run was dropped)
        } else if (frames.size >= maxFrames || bytes + data.size > maxBytes) {
            clear()
            return
        }
        frames.add(data)
        bytes += data.size
    }

    /** Keyframe first, no gaps; empty = nothing usable. */
    fun frames(): List<ByteArray> = frames

    fun clear() {
        frames.clear()
        bytes = 0
    }
}
