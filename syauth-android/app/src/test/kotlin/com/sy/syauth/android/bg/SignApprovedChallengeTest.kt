package com.sy.syauth.android.bg

import java.security.KeyPairGenerator
import java.security.Signature
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SignApprovedChallengeTest {
    private val keys = KeyPairGenerator.getInstance("Ed25519").generateKeyPair()

    private fun issued(): Signature = Signature.getInstance("Ed25519").apply { initSign(keys.private) }

    @Test
    fun a_result_from_a_replaced_prompt_does_not_sign_the_new_challenge() {
        val previous = issued()
        val current = issued()
        assertNull(signApprovedChallenge(previous, current, byteArrayOf(1, 2, 3)))
        assertNull(signApprovedChallenge(null, current, byteArrayOf(1, 2, 3)))
    }

    @Test
    fun the_issued_signature_signs_its_own_challenge() {
        val current = issued()
        val signature = signApprovedChallenge(current, current, byteArrayOf(1, 2, 3))
        assertEquals(64, signature?.size)
        val verifier = Signature.getInstance("Ed25519").apply { initVerify(keys.public) }
        verifier.update(byteArrayOf(1, 2, 3))
        assertEquals(true, verifier.verify(signature))
    }
}
