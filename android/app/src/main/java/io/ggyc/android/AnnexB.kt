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

    /**
     * 把参数里标的 BT.709 传输曲线原地改成 sRGB。电脑桌面本来就是 sRGB，编码器却一律标成 BT.709，
     * 手机会照着多换算一次，暗处变亮、整个画面发灰。
     *
     * 只认“有颜色说明”标记后面连着的三个 1（基色、传输曲线、矩阵都是 BT.709）。这 25 位里没有两个
     * 连续的零字节，不会夹着防竞争字节；13 只比 1 多两个置 1 的位，改完也不会冒出起始码。
     */
    fun markSrgb(frame: ByteBuffer, hevc: Boolean) {
        var zeroes = 0
        var sps = false
        var window = 0
        for (i in frame.position() until frame.limit()) {
            val byte = frame.get(i).toInt() and 255
            if (byte == 1 && zeroes >= 2) {
                // 参数集都在图像前面，出了 SPS 还没找到就是没标
                if (sps || i + 1 == frame.limit()) return
                val next = frame.get(i + 1).toInt()
                sps = if (hevc) (next ushr 1) and 63 == 33 else next and 31 == 7
            }
            zeroes = if (byte == 0) zeroes + 1 else 0
            if (!sps) continue
            for (bit in 7 downTo 0) {
                window = (window shl 1) or ((byte ushr bit) and 1)
                if (window and 0x1FFFFFF != 0x1010101) continue
                // 传输曲线的最低位在当前位往前 8 位，要置 1 的两位再往前 2、3 位
                for (back in 10..11) {
                    val at = i * 8 + 7 - bit - back
                    frame.put(at / 8, (frame.get(at / 8).toInt() or (128 ushr at % 8)).toByte())
                }
                return
            }
        }
    }

    /** 从 [config] 取出的参数里读画面的实际宽高（已去掉裁剪的边）。读不出来返回 null。 */
    fun size(config: List<ByteArray>, hevc: Boolean): Pair<Int, Int>? = runCatching {
        val sps = config.firstNotNullOf { sps(it, hevc) }
        val (width, height) = if (hevc) hevcSize(sps) else avcSize(sps)
        (width to height).takeIf { width in 16..16384 && height in 16..16384 }
    }.getOrNull()

    private fun sps(units: ByteArray, hevc: Boolean): Bits? {
        for (i in 0 until units.size - 4) {
            if (units[i].toInt() != 0 || units[i + 1].toInt() != 0 || units[i + 2].toInt() != 0 || units[i + 3].toInt() != 1) continue
            val first = units[i + 4].toInt()
            if (hevc && (first ushr 1) and 63 == 33) return Bits(units, i + 6)
            if (!hevc && first and 31 == 7) return Bits(units, i + 5)
        }
        return null
    }

    /** 按位读参数，跳过防止误认起始码而插入的 3。 */
    private class Bits(private val data: ByteArray, private var next: Int) {
        private var current = 0
        private var left = 0
        private var zeroes = 0

        fun bit(): Int {
            if (left == 0) {
                if (zeroes >= 2 && data[next].toInt() == 3) { next++; zeroes = 0 }
                current = data[next++].toInt() and 255
                zeroes = if (current == 0) zeroes + 1 else 0
                left = 8
            }
            return (current ushr --left) and 1
        }
        fun flag() = bit() == 1
        fun skip(count: Int) = repeat(count) { bit() }
        fun bits(count: Int): Int = (0 until count).fold(0) { value, _ -> (value shl 1) or bit() }
        fun ue(): Int {
            var zeros = 0
            while (bit() == 0) check(++zeros < 31)
            return (1 shl zeros) - 1 + bits(zeros)
        }
        fun se(): Int = ue().let { if (it and 1 == 1) (it + 1) / 2 else -(it / 2) }
    }

    /** H.264 7.3.2.1.1，只读到裁剪信息为止。 */
    private fun avcSize(b: Bits): Pair<Int, Int> {
        val profile = b.bits(8)
        b.skip(16)
        b.ue()
        var chroma = 1
        var separate = false
        if (profile in setOf(100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135)) {
            chroma = b.ue()
            if (chroma == 3) separate = b.flag()
            b.ue(); b.ue(); b.skip(1)
            if (b.flag()) repeat(if (chroma == 3) 12 else 8) { list ->
                if (b.flag()) {
                    var last = 8
                    var next = 8
                    repeat(if (list < 6) 16 else 64) {
                        if (next != 0) next = (last + b.se()) and 255
                        if (next != 0) last = next
                    }
                }
            }
        }
        b.ue()
        when (b.ue()) {
            0 -> b.ue()
            1 -> { b.skip(1); b.se(); b.se(); repeat(b.ue()) { b.se() } }
        }
        b.ue(); b.skip(1)
        val width = (b.ue() + 1) * 16
        val rows = b.ue() + 1
        val fields = if (b.flag()) 1 else 2.also { b.skip(1) }
        b.skip(1)
        val height = rows * 16 * fields
        val planar = if (separate) 0 else chroma
        return cropped(b, width, height, if (planar in 1..2) 2 else 1, (if (planar == 1) 2 else 1) * fields)
    }

    /** H.265 7.3.2.2.1，只读到裁剪信息为止。 */
    private fun hevcSize(b: Bits): Pair<Int, Int> {
        b.skip(4)
        val layers = b.bits(3)
        b.skip(1 + 96)
        val present = List(layers) { b.flag() to b.flag() }
        if (layers > 0) b.skip(2 * (8 - layers))
        present.forEach { (profile, level) -> b.skip((if (profile) 88 else 0) + if (level) 8 else 0) }
        b.ue()
        val chroma = b.ue()
        val planar = if (chroma == 3 && b.flag()) 0 else chroma
        val width = b.ue()
        val height = b.ue()
        return cropped(b, width, height, if (planar in 1..2) 2 else 1, if (planar == 1) 2 else 1)
    }

    private fun cropped(b: Bits, width: Int, height: Int, unitX: Int, unitY: Int): Pair<Int, Int> {
        if (!b.flag()) return width to height
        val (left, right, top, bottom) = List(4) { b.ue() }
        return width - (left + right) * unitX to height - (top + bottom) * unitY
    }
}
