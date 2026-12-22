package app.archdesk

import android.content.Context

/** Why a connection failed or ended: the core reports English text, the app shows its own language. */
enum class Reason(val text: Int, private vararg val marks: String) {
    // Order matters: the first match wins ("locked out ... after wrong passwords").
    LOCKED_OUT(R.string.err_locked_out, "locked out", "too many wrong passwords"),
    WRONG_PASSWORD(R.string.err_wrong_password, "wrong password"),
    KEY_CHANGED(R.string.err_key_changed, "different key"),
    IMPERSONATION(R.string.err_impersonation, "prove the password"),
    BAD_ID(R.string.err_bad_id, "check digit", "exactly 9 digits", "this ID is reserved", "connect to yourself"),
    OFFLINE(R.string.err_offline, "remote device is offline"),
    BUSY(R.string.err_busy, "remote device is busy"),
    DECLINED(R.string.err_declined, "declined"),
    NO_ANSWER(R.string.err_no_answer, "did not answer", "timed out waiting"),
    LIMITED(R.string.err_limited, "rate limited", "too many", "slow down", "temporarily blocked", "HTTP 429"),
    INCOMPATIBLE(R.string.err_incompatible, "incompatible versions", "please update"),
    NO_PATH(R.string.err_no_path, "no network path"),
    LOST(R.string.err_lost, "connection lost"),
    CLOSED_REMOTELY(R.string.err_closed_remotely, "closed by the remote side"),
    NO_SERVER(
        R.string.err_no_server,
        "cannot resolve", "cannot connect to", "no address for", "TLS with", "HTTP send", "HTTP read",
        "WebSocket handshake", "server closed the connection",
    ),
    ;

    companion object {
        fun of(message: String): Reason? =
            entries.firstOrNull { r -> r.marks.any { message.contains(it, ignoreCase = true) } }

        /** Localized text; an unknown reason is shown as it came. */
        fun text(context: Context, message: String): String =
            of(message)?.let { context.getString(it.text) } ?: message
    }
}
