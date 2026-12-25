package io.ggyc.android

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.view.Surface
import java.nio.ByteBuffer

/** 低延迟流按提交顺序出帧。比当前输出更早的记录可能已被硬解静默丢弃。 */
internal class DecoderSubmissions {
    data class Submission(val frame: Long, val capture: Long, val start: Long)
    private val pending = ArrayDeque<Submission>()
    private var withoutOutput = 0

    fun submit(frame: Long, capture: Long, pts: Long) {
        check(++withoutOutput <= 48) { "解码器没有返回画面" }
        if (pending.size == 48) pending.removeFirst()
        pending.addLast(Submission(frame, capture, pts))
    }

    fun output(pts: Long): Submission? {
        withoutOutput = 0
        while (pending.isNotEmpty() && pending.first().start < pts) pending.removeFirst()
        return if (pending.firstOrNull()?.start == pts) pending.removeFirst() else null
    }

    fun timeoutMs(now: Long): Int {
        // 最后一帧也可能被吞掉。静止时不再为过期样本每 2 ms 唤醒一次。
        while (pending.isNotEmpty() && now - pending.first().start >= 500_000L) pending.removeFirst()
        return if (pending.isEmpty()) 35 else 2
    }

    fun clear() {
        pending.clear()
        withoutOutput = 0
    }
}

/**
 * 同一个解码器连续取不到输入缓冲的次数。每次积压都会请求关键帧，进而重建解码器，
 * 所以重建同一个解码器时不能清零，否则永远不会回退。只有换了解码器才重新计数。
 */
internal class DecoderStalls {
    private var decoder: String? = null
    private var count = 0

    fun opened(name: String) {
        if (name != decoder) count = 0
        decoder = name
    }

    fun stalled() = check(++count <= 3) { "解码器持续积压" }

    fun accepted() { count = 0 }
}

/** 一个 Surface 对应一次串行解码循环。配置变化只在下一个关键帧切换。 */
internal class VideoDecoder(
    private val id: Long,
    private val surface: Surface,
    private val hardware: Boolean,
    private val active: () -> Boolean,
    private val preparing: () -> Unit,
    private val firstFrame: (epoch: Long, width: Int, height: Int, codec: String) -> Unit,
) {
    companion object {
        private val available by lazy {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filterNot { it.isEncoder }
        }
        val supported by lazy {
            listOfNotNull(
                "h264".takeIf { candidates(MediaFormat.MIMETYPE_VIDEO_AVC).isNotEmpty() },
                "hevc".takeIf { candidates(MediaFormat.MIMETYPE_VIDEO_HEVC).isNotEmpty() },
            )
        }
        private fun candidates(mime: String) = available.filter { decoder ->
            decoder.supportedTypes.any { it.equals(mime, ignoreCase = true) }
        }
        private fun hardware(info: MediaCodecInfo): Boolean =
            if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated
            else !info.name.startsWith("OMX.google.") && !info.name.startsWith("c2.android.")
    }

    private val main = Handler(Looper.getMainLooper())
    private val submitted = DecoderSubmissions()
    private val output = MediaCodec.BufferInfo()
    @Volatile private var codec: MediaCodec? = null
    private var type = -1L
    private var epoch = -1L
    private var extra = emptyList<ByteArray>()
    private var width = 0
    private var height = 0
    private val failed = mutableSetOf<String>()
    private val stalls = DecoderStalls()

    fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
        var data = ByteBuffer.allocateDirect(2 * 1024 * 1024)
        val meta = LongArray(6)
        try {
            while (active() && surface.isValid) {
                try {
                    drain()
                    val size = Native.read(id, false, data, meta, submitted.timeoutMs(System.nanoTime() / 1000))
                    if (size == -2 && data.capacity() < 16 * 1024 * 1024) {
                        data = ByteBuffer.allocateDirect(data.capacity() * 2)
                        Bridge.action(id, "keyframe")
                        continue
                    }
                    if (size == -1 || !active()) break
                    check(size >= 0) { "视频帧超过解码缓冲区上限" }
                    if (size == 0) continue
                    data.clear().limit(size)
                    val key = meta[3] != 0L
                    if (key) {
                        val config = AnnexB.config(data, meta[0] == 1L)
                        val changed = config.isNotEmpty() && (extra.size != config.size ||
                            extra.indices.any { !extra[it].contentEquals(config[it]) })
                        if (codec == null || type != meta[0] || epoch != meta[4] || changed) {
                            if (!Bridge.action(id, "preparing", "epoch" to meta[4])) continue
                            reset()
                            main.post { if (active()) preparing() }
                            if (config.isNotEmpty() || type != meta[0]) extra = config
                            type = meta[0]
                            epoch = meta[4]
                            // 以码流里的尺寸为准：刚换档时会话说的可能对不上这一帧，主机的屏幕也不一定是 16:9
                            val (w, h) = AnnexB.size(extra, type == 1L) ?: (meta[5].toInt() * 16 / 9 to meta[5].toInt())
                            width = w
                            height = h
                            codec = open().also { stalls.opened(it.name) }
                        }
                    }
                    val decoder = codec
                    if (decoder == null || meta[4] != epoch || meta[0] != type) {
                        Bridge.action(id, "keyframe")
                        continue
                    }
                    val index = inputBuffer(decoder)
                    if (index < 0) {
                        if (!active()) break
                        stalls.stalled()
                        Bridge.action(id, "keyframe")
                        continue
                    }
                    stalls.accepted()
                    val buffer = checkNotNull(decoder.getInputBuffer(index))
                    buffer.clear()
                    check(size <= buffer.remaining()) { "解码器不支持当前帧大小，请降低分辨率" }
                    buffer.put(data)
                    val pts = System.nanoTime() / 1000
                    decoder.queueInputBuffer(index, 0, size, pts, if (key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                    submitted.submit(meta[1], meta[2], pts)
                    drain()
                } catch (e: RuntimeException) {
                    if (!active()) break
                    val name = codec?.name ?: throw e
                    if (!failed.add(name)) throw e
                    reset()
                    Bridge.action(id, "keyframe")
                }
            }
        } finally {
            reset()
        }
    }

    private fun open(): MediaCodec {
        val mime = if (type == 1L) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val pool = candidates(mime).filterNot { it.name in failed }.sortedByDescending { hardware(it) == hardware }
        var reason = "无兼容的解码器"
        for (info in pool) {
            val decoder = runCatching { MediaCodec.createByCodecName(info.name) }.getOrNull() ?: continue
            try {
                val format = MediaFormat.createVideoFormat(mime, width, height)
                format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 8 * 1024 * 1024)
                format.setInteger(MediaFormat.KEY_PRIORITY, 0)
                if (Build.VERSION.SDK_INT >= 30 && info.getCapabilitiesForType(mime)
                        .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)) {
                    format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
                extra.forEachIndexed { i, bytes -> format.setByteBuffer("csd-$i", ByteBuffer.wrap(bytes)) }
                decoder.configure(format, surface, null, 0)
                decoder.start()
                return decoder
            } catch (e: Exception) {
                reason = "${info.name} · ${e.message.orEmpty()}"
                runCatching { decoder.release() }
            }
        }
        error("无法解码 $mime，$reason。请尝试 H.264 或较低分辨率。")
    }

    /** 补发补齐时一次会来十几帧，输入缓冲要等前面的解完才空出来。边取输出边等，久等不到才算积压。 */
    private fun inputBuffer(decoder: MediaCodec): Int {
        val deadline = System.nanoTime() + 100_000_000L
        while (true) {
            val index = decoder.dequeueInputBuffer(6_000)
            if (index >= 0 || !active() || System.nanoTime() >= deadline) return index
            drain()
        }
    }

    private var waitingForFrame = true

    private fun drain() {
        val decoder = codec ?: return
        while (active()) {
            when (val index = decoder.dequeueOutputBuffer(output, 0)) {
                MediaCodec.INFO_TRY_AGAIN_LATER -> return
                MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val f = decoder.outputFormat
                    fun extent(first: String, last: String, dimension: String): Int =
                        if (f.containsKey(first) && f.containsKey(last)) f.getInteger(last) - f.getInteger(first) + 1
                        else f.getInteger(dimension)
                    width = extent("crop-left", "crop-right", MediaFormat.KEY_WIDTH)
                    height = extent("crop-top", "crop-bottom", MediaFormat.KEY_HEIGHT)
                }
                else -> if (index >= 0) {
                    val pts = output.presentationTimeUs
                    submitted.output(pts)?.let { sub ->
                        Native.decoded(id, sub.frame, sub.capture, System.nanoTime() / 1000 - sub.start)
                    }
                    if (waitingForFrame) {
                        waitingForFrame = false
                        val current = epoch
                        val w = width
                        val h = height
                        val name = decoder.name
                        var reported = false
                        decoder.setOnFrameRenderedListener({ _, _, _ ->
                            if (!reported && active() && codec === decoder) {
                                reported = true
                                runCatching { decoder.setOnFrameRenderedListener(null, null) }
                                firstFrame(current, w, h, name)
                            }
                        }, main)
                    }
                    decoder.releaseOutputBuffer(index, true)
                }
            }
        }
    }

    private fun reset() {
        val old = codec
        codec = null
        submitted.clear()
        waitingForFrame = true
        runCatching { old?.setOnFrameRenderedListener(null, null) }
        runCatching { old?.stop() }
        runCatching { old?.release() }
    }
}
