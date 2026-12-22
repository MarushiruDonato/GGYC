package io.ggyc.android

import org.junit.Assert.assertThrows
import org.junit.Test

class DecoderStallsTest {
    private val stalls = DecoderStalls()

    /** 每次积压都会请求关键帧并重建同一个解码器，计数必须跨过重建累计。 */
    @Test fun reopeningTheSameDecoderStillReachesTheFallback() {
        repeat(3) {
            stalls.opened("hw")
            stalls.stalled()
        }
        stalls.opened("hw")
        assertThrows(IllegalStateException::class.java) { stalls.stalled() }
    }

    @Test fun fallbackDecoderGetsItsOwnBudget() {
        stalls.opened("hw")
        repeat(3) { stalls.stalled() }
        assertThrows(IllegalStateException::class.java) { stalls.stalled() }
        stalls.opened("sw")
        repeat(3) { stalls.stalled() }
        assertThrows(IllegalStateException::class.java) { stalls.stalled() }
    }

    @Test fun acceptedInputClearsTheCount() {
        stalls.opened("hw")
        repeat(10) {
            repeat(3) { stalls.stalled() }
            stalls.accepted()
        }
    }
}
