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
}
