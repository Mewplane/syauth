package com.sy.syauth.android.bg

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ChallengeContextTest {
    private val payload = "syauth-ctx/1\nservice=sudo\nuser=alice\ntty=/dev/pts/3\ncommand=sudo pacman -Syu"

    @Test
    fun parses_the_desktop_encoding() {
        val context = ChallengeContext.parse(payload.toByteArray())
        assertEquals(ChallengeContext("sudo", "alice", "/dev/pts/3", "sudo pacman -Syu"), context)
        assertEquals("sudo for alice", context?.headline())
        assertEquals("sudo pacman -Syu\non /dev/pts/3", context?.detail())
    }

    @Test
    fun reads_the_payload_after_the_challenge_header() {
        val challenge = ByteArray(CHALLENGE_HEADER_BYTES) + payload.toByteArray()
        assertEquals("alice", ChallengeContext.fromChallenge(challenge)?.user)
        assertNull(ChallengeContext.fromChallenge(ByteArray(CHALLENGE_HEADER_BYTES)))
    }

    @Test
    fun rejects_other_payloads() {
        for (bad in listOf(
            "cancel",
            "syauth-ctx/2\nservice=sudo\nuser=a\ntty=\ncommand=",
            "syauth-ctx/1\nservice=sudo\nuser=a\ntty=\ncommand=x\nextra=1",
            "syauth-ctx/1\nuser=a\nservice=sudo\ntty=\ncommand=",
            "syauth-ctx/1\nservice=sudo\nuser=a\ntty=\ncommand=x\u001b[2J",
        )) {
            assertNull(bad, ChallengeContext.parse(bad.toByteArray()))
        }
        assertNull(ChallengeContext.parse(byteArrayOf(0xff.toByte(), 0xfe.toByte())))
    }
}
