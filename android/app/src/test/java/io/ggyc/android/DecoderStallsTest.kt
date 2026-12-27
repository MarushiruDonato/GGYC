package io.ggyc.android

import org.junit.Assert.assertThrows
import org.junit.Test

class DecoderStallsTest {
    private val stalls = DecoderStalls()

    private fun stallsOut(name: String, from: Long) {
        // 每次积压都会请求关键帧并重建同一个解码器，计数必须跨过重建累计
        repeat(3) {
            stalls.opened(name)
            stalls.stalled(from + it * 800L)
        }
        stalls.opened(name)
        assertThrows(IllegalStateException::class.java) { stalls.stalled(from + 2_400) }
    }

    @Test fun reopeningTheSameDecoderStillReachesTheFallback() = stallsOut("hw", 1_000_000)

    @Test fun plainParametersAndOtherDecodersGetTheirOwnBudget() {
        stallsOut("hw · 低延迟", 1_000_000)
        stallsOut("hw", 1_003_000)
        stallsOut("sw", 1_006_000)
    }

    @Test fun occasionalStallsNeverAddUp() {
        stalls.opened("hw")
        repeat(20) { round ->
            val start = 1_000_000 + round * 10_000L
            repeat(3) { stalls.stalled(start + it * 500L) }
        }
    }
}
