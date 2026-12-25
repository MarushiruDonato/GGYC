package io.ggyc.android

import org.junit.Assert.*
import org.junit.Test
import java.nio.ByteBuffer

class AnnexBTest {
    @Test fun avcHandlesThreeAndFourByteStartCodesAndPreservesInput() {
        val frame = ByteBuffer.allocateDirect(128)
        frame.put(byteArrayOf(9, 9, 0, 0, 1, 9, 0, 0, 0, 1, 103, 1, 2, 0, 0, 1, 104, 3, 0, 0, 1, 101, 7))
        frame.flip()
        frame.position(2)
        val config = AnnexB.config(frame, false)
        assertEquals(2, frame.position())
        assertEquals(23, frame.limit())
        assertEquals(2, config.size)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 103, 1, 2), config[0])
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 104, 3), config[1])
    }

    @Test fun hevcCombinesVpsSpsPpsInCodecOrder() {
        val input = byteArrayOf(0, 0, 1, 68, 3, 0, 0, 1, 64, 1, 0, 0, 1, 66, 2)
        val config = AnnexB.config(ByteBuffer.wrap(input), true)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 64, 1, 0, 0, 0, 1, 66, 2, 0, 0, 0, 1, 68, 3), config.single())
    }

    @Test fun missingParameterSetsAreNotPassedAsConfiguration() {
        for (data in listOf(byteArrayOf(), byteArrayOf(0, 0, 1), byteArrayOf(0, 0, 1, 103, 1))) {
            assertTrue(AnnexB.config(ByteBuffer.wrap(data), false).isEmpty())
        }
    }

    private fun size(sps: String, hevc: Boolean): Pair<Int, Int>? {
        val bytes = sps.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
        val start = byteArrayOf(0, 0, 1)
        val others = if (hevc) listOf(byteArrayOf(64, 1, 12), byteArrayOf(68, 1, 7)) else listOf(byteArrayOf(104, 3))
        val frame = others.fold(start + bytes) { all, unit -> all + start + unit }
        return AnnexB.size(AnnexB.config(ByteBuffer.wrap(frame), hevc).also { assertFalse(it.isEmpty()) }, hevc)
    }

    /** 参数集取自 x264、x265 和 AMD 硬件编码器的真实输出，尺寸和 ffprobe 读到的一致。 */
    @Test fun realParameterSetsGiveTheDisplayedSize() {
        assertEquals(1920 to 1080, size("67640028acd940780227e5c044000003000400000300f03c60c658", false))
        assertEquals(1280 to 720, size("67640020acd940500bbf2e0220000003002000000783e2c5b2c0", false))
        assertEquals(1366 to 768, size("67f40020919b280ac0c3c5f80880000003008000001e078c18cb", false))
        assertEquals(2560 to 1440, size("67640432acd1402800b5bff00010001408000003000800000301e47844232c", false))
        assertEquals(3440 to 1440, size("67640432acd14035c0b5bff00010001408000003000800000301e47844232c", false))
        assertEquals(3840 to 2160, size("420101016000000300b0000003000003009ca001e020021c5cb92429592e3ff000100016a020204080000003008000000f62", true))
        assertEquals(1920 to 1080, size("420101016000000300b0000003000003009ca003c0801107cbcb92429592e3ff000100016a02020408000003000800000300f620", true))
        assertEquals(3440 to 1440, size("4201040160000003009000000300000300960000a001ae2005a1659594aca565924caf016808000003000800000300f040", true))
        // 手工造的：4:2:2、隔行、自带量化表、poc 类型 1，四边都裁
        assertEquals(1910 to 1084, size("677a0028bdd2484a4909492130886924252484a490949212924252484a490949212924252484a4909492129215191a6501e0111b25a0", false))
    }

    @Test fun brokenParameterSetsHaveNoSize() {
        assertNull(AnnexB.size(emptyList(), false))
        assertNull(size("6764", false))
        assertNull(size("67640028ac", false))
        assertNull(size("4201", true))
        assertNull(size("4201010160000003", true))
    }
}
