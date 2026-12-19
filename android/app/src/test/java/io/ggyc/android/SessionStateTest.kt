package io.ggyc.android

import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class SessionStateTest {
    private val initial = SessionState(Target("测试"), Preset(), ControlMode.Pad)

    @Test fun aCancelledAttemptCannotReportALateFailureToTheNextSession() = runBlocking {
        var failure: String? = null
        val old = launch {
            attempt({ failure = it }) {
                cancel()
                error("任务已结束")
            }
        }
        old.join()
        assertTrue(old.isCancelled)
        assertNull(failure)
    }

    @Test fun eachSuccessfulFirstFrameRestoresAllThreeRetries() {
        var state = initial.playing(1920, 1080)
        repeat(5) {
            for (attempt in 1..3) {
                assertEquals(attempt, state.nextRetry(verified = true, streamed = true))
                state = state.copy(phase = Phase.Reconnecting, retry = attempt)
            }
            assertNull(state.nextRetry(verified = true, streamed = true))
            state = state.playing(1280, 720)
            assertTrue(state.connected)
            assertEquals(0, state.retry)
        }
    }

    @Test fun unverifiedUnplayedAndTerminalSessionsDoNotRetry() {
        assertNull(initial.nextRetry(verified = true, streamed = false))
        assertNull(initial.playing(1920, 1080).nextRetry(verified = false, streamed = true))
        for (phase in listOf(Phase.Failed, Phase.Ended)) {
            assertNull(initial.copy(phase = phase).nextRetry(verified = true, streamed = true))
        }
    }
}
