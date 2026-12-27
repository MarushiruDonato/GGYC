package io.ggyc.android

import android.graphics.Color
import android.media.MediaCodec
import android.media.MediaFormat
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit

/** 真的解码、显示、截图，看屏幕上的灰阶和电脑上的是否一致。 */
@RunWith(AndroidJUnit4::class)
class VideoColorTest {
    /** 从左到右五条灰阶，640×360，标为 BT.709。分别由 x264、x265 编出。 */
    private val gray = listOf(0, 28, 64, 128, 200)
    private val avc = "000000016742c01edc0a02ff966a020202800000030080000019078b17c00000000168ce0f2c8000000165888404bc98a00038a3272727" +
        "27272727262800094449c9c9c9c9c9c9c98a00026a1272727272727272628000afd49c9c9c9c9c9c9c98a0002d85272727272727275d75" +
        "d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d7" +
        "5d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d" +
        "75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75" +
        "d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d7" +
        "5d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d" +
        "75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75" +
        "d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d7" +
        "5d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d" +
        "75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75" +
        "d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d7" +
        "5d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d" +
        "75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d75d780"
    private val hevc = "0000000140010c01ffff0408000003009fa800000300003fba0240000000014201010408000003009fa800000300003fa00502016965ba" +
        "924cae6a02020208000003000800000300c840000000014401c172b062400000012801af731a83cd2ca8ebaefbfffc5b655f2b05c506f9" +
        "50c9afe7f59a50f105e8be57e0760d2944e94f5ec15f18ed29e02da0a66535768e4800a33d2e000003000b08930443fcb7100000030000" +
        "0301e98703b8cd800000030000286000127a6b000003000019f00bc000b90123fe000003000003000003000003000003001450"

    @Test fun desktopGraysKeepTheirBrightness() {
        for ((mime, clip) in listOf(MediaFormat.MIMETYPE_VIDEO_AVC to avc, MediaFormat.MIMETYPE_VIDEO_HEVC to hevc)) {
            ActivityScenario.launch(MainActivity::class.java).use { scenario ->
                val ready = ArrayBlockingQueue<Surface>(1)
                scenario.onActivity { activity ->
                    activity.setContentView(SurfaceView(activity).apply {
                        holder.addCallback(object : SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: SurfaceHolder) { ready.offer(holder.surface) }
                            override fun surfaceChanged(holder: SurfaceHolder, format: Int, w: Int, h: Int) = Unit
                            override fun surfaceDestroyed(holder: SurfaceHolder) = Unit
                        })
                    })
                }
                val frame = ByteBuffer.wrap(clip.chunked(2).map { it.toInt(16).toByte() }.toByteArray())
                AnnexB.markSrgb(frame, mime == MediaFormat.MIMETYPE_VIDEO_HEVC)
                val shown = play(mime, frame, checkNotNull(ready.poll(5, TimeUnit.SECONDS)))
                gray.zip(shown).forEach { (want, got) -> assertTrue("$mime 应为 $gray，实际 $shown", got in want - 4..want + 4) }
            }
        }
    }

    private fun play(mime: String, frame: ByteBuffer, surface: Surface): List<Int> {
        val codec = MediaCodec.createDecoderByType(mime)
        try {
            codec.configure(MediaFormat.createVideoFormat(mime, 640, 360), surface, null, 0)
            codec.start()
            val info = MediaCodec.BufferInfo()
            val end = System.nanoTime() + 5_000_000_000
            // 只有一帧，标记结束后解码器才不会等着后面的帧
            val input = codec.dequeueInputBuffer(5_000_000)
            checkNotNull(codec.getInputBuffer(input)).put(frame.duplicate())
            codec.queueInputBuffer(input, 0, frame.limit(), 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
            var shown = false
            while (!shown && System.nanoTime() < end) {
                val output = codec.dequeueOutputBuffer(info, 10_000)
                if (output >= 0) {
                    shown = info.size > 0
                    codec.releaseOutputBuffer(output, shown)
                }
            }
            assertTrue("没有解出画面", shown)
            Thread.sleep(500)
            val shot = InstrumentationRegistry.getInstrumentation().uiAutomation.takeScreenshot()
            return gray.indices.map { Color.red(shot.getPixel((shot.width * (it + .5f) / gray.size).toInt(), shot.height / 2)) }
        } finally {
            codec.release()
        }
    }
}
