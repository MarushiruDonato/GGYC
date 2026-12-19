package io.ggyc.android

import org.junit.Assert.*
import org.junit.Test

class DecoderSubmissionsTest {
    private val frames = DecoderSubmissions()

    @Test fun repeatedSilentDropsLeaveNoStaleEntriesOrCumulativeFailure() {
        repeat(1000) { i ->
            val pts = i * 30_000L
            frames.submit(1, 100, pts)
            frames.submit(2, 200, pts + 10_000)
            frames.submit(3, 300, pts + 20_000)
            assertEquals(2L, frames.output(pts + 10_000)?.frame)
            assertNull(frames.output(pts))
            assertEquals(2, frames.timeoutMs(pts + 21_000))
            assertEquals(300L, frames.output(pts + 20_000)?.capture)
            assertEquals(35, frames.timeoutMs(pts + 22_000))
        }
    }

    @Test fun lostFinalFrameStopsFastPollingButDoesNotHideARealStall() {
        repeat(48) { i ->
            val pts = i * 1_000_000L
            frames.submit(i.toLong(), 10, pts)
            assertEquals(2, frames.timeoutMs(pts + 1_000))
            assertEquals(35, frames.timeoutMs(pts + 500_000))
        }
        assertThrows(IllegalStateException::class.java) { frames.submit(49, 10, 49_000_000) }
        frames.clear()
        frames.submit(50, 20, 50_000_000)
        assertEquals(50L, frames.output(50_000_000)?.frame)
    }
}
