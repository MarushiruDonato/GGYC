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
import java.util.Collections
import kotlin.concurrent.thread

/** 低延迟流按提交顺序出帧。比当前输出更早的记录可能已被硬解静默丢弃。送入和取出在两个线程。 */
internal class DecoderSubmissions {
    data class Submission(val frame: Long, val capture: Long, val start: Long)
    private val pending = ArrayDeque<Submission>()
    private var withoutOutput = 0

    @Synchronized fun submit(frame: Long, capture: Long, pts: Long) {
        check(++withoutOutput <= 48) { "解码器没有返回画面" }
        if (pending.size == 48) pending.removeFirst()
        pending.addLast(Submission(frame, capture, pts))
    }

    @Synchronized fun output(pts: Long): Submission? {
        withoutOutput = 0
        while (pending.isNotEmpty() && pending.first().start < pts) pending.removeFirst()
        return if (pending.firstOrNull()?.start == pts) pending.removeFirst() else null
    }

    @Synchronized fun clear() {
        pending.clear()
        withoutOutput = 0
    }
}

/**
 * 同一个解码器取不到输入缓冲的次数。每次积压都会请求关键帧，进而重建解码器，新的总能收下几帧，
 * 所以重建、收下输入都不能清零，否则出几帧又卡住的解码器永远不会回退。隔得够久才重新计数。
 */
internal class DecoderStalls {
    private var decoder: String? = null
    private var count = 0
    private var last = 0L

    /** 同一个解码器换了参数也重新计数。 */
    fun opened(name: String) {
        if (name != decoder) count = 0
        decoder = name
    }

    fun stalled(nowMs: Long) {
        if (nowMs - last > FORGET_MS) count = 0
        last = nowMs
        check(++count <= 3) { "解码器持续积压" }
    }

    companion object { const val FORGET_MS = 5_000L }
}

/**
 * 一个 Surface 对应一次解码循环，配置变化只在下一个关键帧切换。
 * 调用线程只管送入，另有一个线程等着取出，解完一帧马上显示，不受下一帧何时到达影响。
 */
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
        private fun lowLatency(info: MediaCodecInfo, mime: String) = Build.VERSION.SDK_INT >= 30 &&
            info.getCapabilitiesForType(mime).isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)

        /** 不能用低延迟参数的解码器。进程内一直记着，不必每次回到画面都重试一遍。 */
        private val plainOnly = Collections.synchronizedSet(mutableSetOf<String>())

        private const val STEADY_FRAMES = 300

        /** MediaFormat 没有公开 sRGB 这一项，系统内部的值是 2。 */
        private const val TRANSFER_SRGB = 2

        /** 系统的低延迟开关要 Android 11 且厂商适配，这些是各家自己的开关。解码器不认识的会忽略。 */
        private val VENDOR_LOW_LATENCY = listOf(
            "vendor.qti-ext-dec-low-latency.enable" to 1,
            "vendor.rtc-ext-dec-low-latency.enable" to 1,
            "vendor.low-latency.enable" to 1,
            "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req" to 1,
            "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-rdy" to -1,
            "vdec-lowlatency" to 1,
        )
    }

    private val main = Handler(Looper.getMainLooper())
    private val submitted = DecoderSubmissions()
    @Volatile private var codec: MediaCodec? = null
    private var output: Output? = null
    private var type = -1L
    private var epoch = -1L
    private var extra = emptyList<ByteArray>()
    private var width = 0
    private var height = 0
    /** 出过错的解码器和参数，见 [attempt]。 */
    private val failed = mutableSetOf<String>()
    private var attempt = ""
    /** 用低延迟参数时卡住过的解码器，和之后换成普通参数顺利送进的帧数。 */
    private var suspect = ""
    private var steady = 0
    private val stalls = DecoderStalls()

    fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
        var data = ByteBuffer.allocateDirect(2 * 1024 * 1024)
        val meta = LongArray(6)
        try {
            while (active() && surface.isValid) {
                try {
                    output?.failure?.let { throw it }
                    val size = Native.read(id, false, data, meta, 35)
                    if (size == -2 && data.capacity() < 16 * 1024 * 1024) {
                        data = ByteBuffer.allocateDirect(data.capacity() * 2)
                        Bridge.action(id, "keyframe")
                        continue
                    }
                    if (size == -1 || !active()) break
                    require(size >= 0) { "视频帧超过解码缓冲区上限" }
                    if (size == 0) continue
                    data.clear().limit(size)
                    val key = meta[3] != 0L
                    if (key) {
                        AnnexB.markSrgb(data, meta[0] == 1L)
                        val config = AnnexB.config(data, meta[0] == 1L)
                        val changed = config.isNotEmpty() && (extra.size != config.size ||
                            extra.indices.any { !extra[it].contentEquals(config[it]) })
                        if (codec == null || type != meta[0] || epoch != meta[4] || changed) {
                            if (!Bridge.action(id, "preparing", "epoch" to meta[4])) continue
                            reset()
                            main.post { if (active()) preparing() }
                            if (config.isNotEmpty() || type != meta[0]) extra = config
                            epoch = meta[4]
                            // 以码流里的尺寸为准：刚换档时会话说的可能对不上这一帧，主机的屏幕也不一定是 16:9
                            val (w, h) = AnnexB.size(extra, meta[0] == 1L) ?: (meta[5].toInt() * 16 / 9 to meta[5].toInt())
                            // 换了分辨率或编码，之前卡住的不一定还会卡住
                            if (width != w || height != h || type != meta[0]) {
                                failed.clear()
                                suspect = ""
                            }
                            type = meta[0]
                            width = w
                            height = h
                            steady = 0
                            val opened = open()
                            codec = opened
                            stalls.opened(attempt)
                            output = Output(opened, epoch, width, height).apply { start() }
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
                        stalls.stalled(System.nanoTime() / 1_000_000)
                        Bridge.action(id, "keyframe")
                        continue
                    }
                    val buffer = checkNotNull(decoder.getInputBuffer(index))
                    buffer.clear()
                    require(size <= buffer.remaining()) { "解码器不支持当前帧大小，请降低分辨率" }
                    buffer.put(data)
                    val pts = System.nanoTime() / 1000
                    submitted.submit(meta[1], meta[2], pts)
                    decoder.queueInputBuffer(index, 0, size, pts, if (key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                    // 同样的画面只有普通参数跑得稳，才说明是低延迟参数的问题，不是太重或者一时出错
                    if (attempt == suspect && ++steady == STEADY_FRAMES) plainOnly += suspect
                } catch (e: RuntimeException) {
                    if (!active()) break
                    val name = codec?.name ?: throw e
                    if (!failed.add(attempt)) throw e
                    // require 报的是帧太大，换参数没用
                    if (e is IllegalArgumentException) failed += name
                    else if (attempt != name && e !is MediaCodec.CodecException) suspect = name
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
        val pool = candidates(mime).sortedWith(
            compareByDescending<MediaCodecInfo> { hardware(it) == hardware }.thenByDescending { lowLatency(it, mime) },
        )
        var reason = "无兼容的解码器"
        // 先要最低延迟。有的机型不接受这些参数，同一个解码器再用普通参数试一次
        var refused = ""
        for (info in pool) for (fast in listOf(true, false)) {
            val name = if (fast) "${info.name} · 低延迟" else info.name
            if (name in failed || (fast && info.name in plainOnly)) continue
            if (!active() || !surface.isValid) error("画面已关闭")
            val decoder = runCatching { MediaCodec.createByCodecName(info.name) }.getOrNull() ?: continue
            try {
                decoder.configure(format(mime, info, fast), surface, null, 0)
                decoder.start()
                attempt = name
                // 普通参数能打开，说明刚才失败的是低延迟参数，不是 Surface 之类的临时原因
                if (refused == info.name) plainOnly += info.name
                return decoder
            } catch (e: Exception) {
                reason = "${info.name} · ${e.message.orEmpty()}"
                if (fast) refused = info.name
                runCatching { decoder.release() }
            }
        }
        error("无法解码 $mime，$reason。请尝试 H.264 或较低分辨率。")
    }

    private fun format(mime: String, info: MediaCodecInfo, fast: Boolean) =
        MediaFormat.createVideoFormat(mime, width, height).apply {
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 8 * 1024 * 1024)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (lowLatency(info, mime)) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            if (fast) {
                // 码流没写颜色时用这些，写了的以码流为准（见 AnnexB.markSrgb）
                setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                setInteger(MediaFormat.KEY_COLOR_TRANSFER, TRANSFER_SRGB)
                // 按最高速度跑，否则解码器会按帧率降频，一帧刚好拖到下一帧来之前才解完
                setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                VENDOR_LOW_LATENCY.forEach { (key, value) -> setInteger(key, value) }
            }
            extra.forEachIndexed { i, bytes -> setByteBuffer("csd-$i", ByteBuffer.wrap(bytes)) }
        }

    /** 补发补齐时一次会来十几帧，输入缓冲要等前面的解完才空出来。久等不到才算积压。 */
    private fun inputBuffer(decoder: MediaCodec): Int {
        val deadline = System.nanoTime() + 100_000_000L
        while (true) {
            val index = decoder.dequeueInputBuffer(6_000)
            if (index >= 0 || !active() || System.nanoTime() >= deadline) return index
            output?.failure?.let { throw it }
        }
    }

    /** 等着取出一个解码器的画面，[close] 之后才能停掉解码器。 */
    private inner class Output(
        private val decoder: MediaCodec, private val epoch: Long, private var width: Int, private var height: Int,
    ) {
        private val thread = thread(start = false, name = "ggyc-video-out") { run() }
        @Volatile var failure: RuntimeException? = null
            private set
        @Volatile private var closed = false
        private val info = MediaCodec.BufferInfo()
        private var shown = false

        fun start() = thread.start()

        private fun run() {
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            try {
                while (!closed && active()) next(10_000)?.let { show(it) }
            } catch (e: RuntimeException) {
                failure = e
            }
        }

        /** 下一帧的缓冲序号，等不到返回 null。 */
        private fun next(timeoutUs: Long): Int? {
            while (true) {
                val index = decoder.dequeueOutputBuffer(info, timeoutUs)
                if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) resized()
                else if (index == MediaCodec.INFO_TRY_AGAIN_LATER) return null
                else if (index >= 0) {
                    submitted.output(info.presentationTimeUs)?.let { sub ->
                        Native.decoded(id, sub.frame, sub.capture, System.nanoTime() / 1000 - sub.start)
                    }
                    return index
                }
            }
        }

        /** 一次解出好几帧时只显示最新的：屏幕一次刷新只换一帧，都交上去会排队，延迟就一直这么高。 */
        private fun show(first: Int) {
            var latest = first
            while (true) {
                val newer = next(0) ?: break
                decoder.releaseOutputBuffer(latest, false)
                latest = newer
            }
            if (!shown) {
                shown = true
                val (w, h) = width to height
                val name = attempt
                var reported = false
                decoder.setOnFrameRenderedListener({ _, _, _ ->
                    if (!reported && active() && codec === decoder) {
                        reported = true
                        runCatching { decoder.setOnFrameRenderedListener(null, null) }
                        firstFrame(epoch, w, h, name)
                    }
                }, main)
            }
            decoder.releaseOutputBuffer(latest, true)
        }

        private fun resized() {
            val f = decoder.outputFormat
            fun extent(first: String, last: String, dimension: String): Int =
                if (f.containsKey(first) && f.containsKey(last)) f.getInteger(last) - f.getInteger(first) + 1
                else f.getInteger(dimension)
            width = extent("crop-left", "crop-right", MediaFormat.KEY_WIDTH)
            height = extent("crop-top", "crop-bottom", MediaFormat.KEY_HEIGHT)
        }

        fun close() {
            closed = true
            thread.join()
        }
    }

    private fun reset() {
        val old = codec
        codec = null
        output?.close()
        output = null
        submitted.clear()
        runCatching { old?.setOnFrameRenderedListener(null, null) }
        runCatching { old?.stop() }
        runCatching { old?.release() }
    }
}
