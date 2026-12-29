package io.ggyc.android

import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class SessionStateTest {
    private val initial = SessionState(Target("测试"), Preset(), ControlMode.Pad)

    @Test fun onlyFirstFrameMarksAnActiveWindowConnected() {
        assertEquals(DevicePresence.CONNECTING, initial.copy(route = "局域网直连").devicePresence())
        assertEquals(DevicePresence.CONNECTED, initial.playing(1920, 1080).devicePresence())
        assertEquals(DevicePresence.RECONNECTING, initial.copy(phase = Phase.Reconnecting).devicePresence())
        assertNull(initial.copy(phase = Phase.Failed).devicePresence())
        assertNull(initial.copy(phase = Phase.Ended).devicePresence())
    }

    @Test fun deviceStatusWireNamesAndUnknownVersions() {
        assertEquals(DevicePresence.NOT_PAIRED, DevicePresence.fromWire("not_paired"))
        assertEquals(DevicePresence.REVOKED, DevicePresence.fromWire("revoked"))
        assertFalse(DevicePresence.REVOKED.reachable)
        assertTrue(DevicePresence.REVOKED.pairingNotice!!.contains("对方已取消"))
        assertFalse(DevicePresence.NOT_PAIRED.pairingNotice!!.contains("对方已取消"))
        assertEquals(DevicePresence.CONTROLLER_ONLY, DevicePresence.fromWire("controller_only"))
        assertNull(DevicePresence.LOCAL_UNAVAILABLE.pairingNotice)
        assertNull(DevicePresence.UNREACHABLE.pairingNotice)
        assertEquals(DevicePresence.LOCAL_UNAVAILABLE, DevicePresence.fromWire("local_unavailable"))
        assertTrue(DevicePresence.fromWire("testing").reachable)
        assertTrue(DevicePresence.fromWire("busy").reachable)
        assertFalse(DevicePresence.fromWire("unreachable").reachable)
        assertEquals(DevicePresence.UNKNOWN, DevicePresence.fromWire("unknown_v3"))
        assertEquals("离线", DevicePresence.fromWire("unsupported").label)
        assertEquals(StatusTone.GOOD, DevicePresence.CONTROLLER_ONLY.group.tone)
        assertEquals(StatusTone.ATTENTION, DevicePresence.RETRYING.group.tone)
    }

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

    @Test fun reconnectingInTheBackgroundRestoresTheRetries() {
        val again = initial.copy(phase = Phase.Reconnecting, retry = 2)
        // 只连上还没收到数据，可能马上又断，不能清零
        assertEquals(2, again.received(background = true, rxMbps = 0.0).retry)
        assertEquals(0, again.received(background = true, rxMbps = 1.5).retry)
        // 前台仍以出画面为准
        assertEquals(2, again.received(background = false, rxMbps = 1.5).retry)
    }

    @Test fun aSlowLinkThatStillDeliversDataDoesNotEndTheSession() {
        val wait = FrameWait(0)
        assertEquals(FrameStep.Wait, wait.poll(11_999))
        assertEquals(FrameStep.Keyframe, wait.poll(12_000))
        wait.starved(19_000)
        assertEquals("数据还在到，时限要重新算", FrameStep.Wait, wait.poll(20_000))
        assertEquals(FrameStep.Keyframe, wait.poll(31_000))
        wait.starved(38_000)
        assertEquals(FrameStep.Wait, wait.poll(49_999))
    }

    @Test fun aLinkThatStopsDeliveringStillEndsTheSession() {
        val wait = FrameWait(0)
        wait.starved(30_000)
        assertEquals(FrameStep.Keyframe, wait.poll(42_000))
        assertEquals(FrameStep.Wait, wait.poll(49_999))
        assertEquals(FrameStep.Expire, wait.poll(50_000))
    }

    @Test fun unverifiedUnplayedAndTerminalSessionsDoNotRetry() {
        assertNull(initial.nextRetry(verified = true, streamed = false))
        assertNull(initial.playing(1920, 1080).nextRetry(verified = false, streamed = true))
        for (phase in listOf(Phase.Failed, Phase.Ended)) {
            assertNull(initial.copy(phase = phase).nextRetry(verified = true, streamed = true))
        }
    }
}
