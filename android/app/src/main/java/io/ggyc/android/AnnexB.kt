package io.ggyc.android

import java.nio.ByteBuffer

/** GStreamer 发来的是带起始码的 access unit。保留原始帧，只抽取解码配置。 */
internal object AnnexB {
    fun config(frame: ByteBuffer, hevc: Boolean): List<ByteArray> {
        val wanted = if (hevc) listOf(32, 33, 34) else listOf(7, 8)
        val units = mutableMapOf<Int, ByteArray>()
        val end = frame.limit()
        var start = -1
        var zeroes = 0
        fun take(stop: Int) {
            if (start < 0 || start >= stop) return
            val first = frame.get(start).toInt()
            val type = if (hevc) (first ushr 1) and 63 else first and 31
            if (type !in wanted || stop - start > 65536) return
            val nalu = ByteArray(4 + stop - start)
            nalu[3] = 1
            frame.duplicate().apply { position(start); get(nalu, 4, stop - start) }
            units[type] = nalu
        }
        for (i in frame.position() until end) {
            val byte = frame.get(i).toInt()
            if (byte == 1 && zeroes >= 2) {
                take(i - zeroes)
                if (units.size == wanted.size) break
                start = i + 1
            }
            zeroes = if (byte == 0) zeroes + 1 else 0
        }
        if (units.size != wanted.size) take(end)
        if (units.size != wanted.size) return emptyList()
        val sorted = wanted.map { units.getValue(it) }
        return if (hevc) listOf(sorted.reduce { bytes, unit -> bytes + unit }) else sorted
    }
}
