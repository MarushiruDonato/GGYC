package io.ggyc.android

import android.media.MediaCodec
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.DataInputStream
import java.nio.ByteOrder
import kotlin.math.sqrt

/** 丢包时要靠系统的解码器补声音，看它是否真的补得上。 */
@RunWith(AndroidJUnit4::class)
class OpusConcealTest {
    /** 440 Hz 正弦，每包 10 ms，和电脑端用同样的编码设置。 */
    private val packets = DataInputStream(InstrumentationRegistry.getInstrumentation().context.assets.open("tone.opus-packets"))
        .use { data -> List(60) { ByteArray(data.readUnsignedShort()).also(data::readFully) } }

    /** 每 10 ms 的响度（左声道）。 */
    private fun decode(input: List<ByteArray>): List<Double> {
        val decoder = OpusAudio.decoder()
        val info = MediaCodec.BufferInfo()
        val pcm = ArrayList<Short>()
        try {
            var next = 0
            val end = System.nanoTime() + 5_000_000_000
            while (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0 && System.nanoTime() < end) {
                if (next <= input.size) {
                    val index = decoder.dequeueInputBuffer(5_000)
                    if (index >= 0) {
                        val packet = input.getOrNull(next)
                        packet?.let { decoder.getInputBuffer(index)!!.apply { clear() }.put(it) }
                        val flags = if (packet == null) MediaCodec.BUFFER_FLAG_END_OF_STREAM else 0
                        decoder.queueInputBuffer(index, 0, packet?.size ?: 0, ++next * 10_000L, flags)
                    }
                }
                val index = decoder.dequeueOutputBuffer(info, 5_000)
                if (index < 0) continue
                val samples = decoder.getOutputBuffer(index)!!.order(ByteOrder.nativeOrder())
                samples.position(info.offset).limit(info.offset + info.size)
                val shorts = samples.asShortBuffer()
                while (shorts.remaining() >= 2) { pcm += shorts.get(); shorts.get() }
                decoder.releaseOutputBuffer(index, false)
            }
        } finally {
            decoder.release()
        }
        return pcm.chunked(480).filter { it.size == 480 }.map { block -> sqrt(block.sumOf { it.toDouble() * it } / 480) }
    }

    @Test fun aMissingPacketIsReplacedWithSimilarSound() {
        val lost = setOf(30, 40, 41)
        val clean = decode(packets)
        val patched = decode(packets.mapIndexed { i, p -> if (i in lost) byteArrayOf((p[0].toInt() and 0xfc).toByte()) else p })
        assertEquals("补上以后总时长不变", clean.size, patched.size)
        val normal = clean[35]
        assertTrue("$normal", normal > 1000)
        for ((i, loudness) in patched.withIndex().drop(20)) {
            assertTrue("第 $i 段响度 $loudness，正常 $normal", loudness > normal * .5 && loudness < normal * 1.5)
        }
    }
}
