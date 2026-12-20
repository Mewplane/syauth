package com.sy.syauth.android.bg

/** Bytes before the payload in a MAC-stripped challenge: version (1) and nonce (16). */
internal const val CHALLENGE_HEADER_BYTES: Int = 17

/**
 * What the desktop asks the user to approve, decoded from the challenge
 * payload (`syauth_core::AuthContext`). The desktop's PAM module verifies
 * that the signature covers exactly this payload, so the text shown here is
 * the request that gets authorized.
 */
internal data class ChallengeContext(
    val service: String,
    val user: String,
    val tty: String,
    val command: String,
) {
    /** One-line title, e.g. `sudo for alice`. */
    fun headline(): String = "${service.ifEmpty { "login" }} for ${user.ifEmpty { "unknown user" }}"

    /** Multi-line detail for the prompt: the command and the terminal. */
    fun detail(): String = buildString {
        if (command.isNotEmpty()) append(command)
        if (tty.isNotEmpty()) {
            if (isNotEmpty()) append('\n')
            append("on ").append(tty)
        }
    }

    internal companion object {
        private const val MAGIC = "syauth-ctx/1"
        private val KEYS = listOf("service", "user", "tty", "command")

        /**
         * Parse a context payload. Returns `null` for anything else,
         * including payloads with unexpected keys or control characters.
         */
        fun parse(payload: ByteArray): ChallengeContext? {
            val text = runCatching {
                Charsets.UTF_8.newDecoder().decode(java.nio.ByteBuffer.wrap(payload)).toString()
            }.getOrNull() ?: return null
            val lines = text.split('\n')
            if (lines.firstOrNull() != MAGIC || lines.size != KEYS.size + 1) return null
            val values = lines.drop(1).mapIndexed { index, line ->
                val prefix = KEYS[index] + "="
                if (!line.startsWith(prefix)) return null
                val value = line.removePrefix(prefix)
                if (value.any { Character.isISOControl(it) }) return null
                value
            }
            return ChallengeContext(values[0], values[1], values[2], values[3])
        }

        /** Parse the payload of a MAC-stripped challenge (`version || nonce || payload`). */
        fun fromChallenge(challengeBytes: ByteArray): ChallengeContext? =
            if (challengeBytes.size <= CHALLENGE_HEADER_BYTES) {
                null
            } else {
                parse(challengeBytes.copyOfRange(CHALLENGE_HEADER_BYTES, challengeBytes.size))
            }
    }
}
