package io.ggyc.android

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.AudioFormat
import android.media.AudioRouting
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Handler
import android.os.Looper
import android.os.Process
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.ceil

/** 48 kHz 双声道、每帧 10 ms。与视频独立消费，写声卡时不会阻塞网络线程。丢包的处理见原生层 `audio.rs`。 */
internal class OpusAudio(
    context: Context, private val id: Long, private val active: () -> Boolean,
    private val onFocusLost: () -> Unit,
) {
    private val manager = context.getSystemService(AudioManager::class.java)
    private val attributes = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE).build()
    @Volatile private var volume = 1f
    private val focus = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
        .setAudioAttributes(attributes)
        .setOnAudioFocusChangeListener({ change ->
            if (active()) when (change) {
                AudioManager.AUDIOFOCUS_GAIN -> volume = 1f
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> volume = .2f
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> volume = 0f
                AudioManager.AUDIOFOCUS_LOSS -> {
                    volume = 0f
                    onFocusLost()
                }
            }
        }, Handler(Looper.getMainLooper())).build()
    private val pcm = AudioFormat.Builder().setSampleRate(48000)
        .setEncoding(AudioFormat.ENCODING_PCM_16BIT).setChannelMask(AudioFormat.CHANNEL_OUT_STEREO).build()

    /**
     * 声卡和里面的余量。电脑端每 20 ms 一起发两包，余量要撑得过这段时间，还要留出等重发的时间。
     * 空了以后先垫一段静音把余量补回来，否则之后每个包都压着点，会一直断断续续。
     */
    private inner class Speaker {
        private val track = AudioTrack.Builder()
            .setAudioAttributes(attributes)
            .setAudioFormat(pcm).setTransferMode(AudioTrack.MODE_STREAM)
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setBufferSizeInBytes((maxOf(minBytes() / 4, 100 * FRAMES_PER_MS) + MAX_EXTRA_MS * FRAMES_PER_MS) * 4).build()
        private val fast = track.performanceMode == AudioTrack.PERFORMANCE_MODE_LOW_LATENCY
        /** 系统每次取走一块，至少要留够下一块。没走低延迟通道时一块是 20 ms 以上，凑成声卡缓冲的整数倍。 */
        private val reserve = run {
            val rate = manager.getProperty(AudioManager.PROPERTY_OUTPUT_SAMPLE_RATE)?.toIntOrNull() ?: 48_000
            val burst = manager.getProperty(AudioManager.PROPERTY_OUTPUT_FRAMES_PER_BUFFER)?.toIntOrNull() ?: 480
            val ms = (burst * 1000f / rate).coerceIn(1f, 50f)
            maxOf(8, ceil(if (fast) ms else ceil(20 / ms) * ms).toInt() + 4)
        }
        private val base = maxOf(minBytes() / 4, (PAIR_MS + reserve + 12) * FRAMES_PER_MS)
        private var size = track.setBufferSizeInFrames(base)
        private var extra = 0
        private var written = 0
        private var underruns = 0
        private var started = false
        private var route: Int? = null
        /** 换到了别的设备，比如接上蓝牙耳机。系统会接着播，但余量是按原来的设备算的，要重建。 */
        @Volatile var moved = false
            private set

        init {
            track.play()
            route = track.routedDevice?.id
            track.addOnRoutingChangedListener(AudioRouting.OnRoutingChangedListener { routing ->
                val now = routing.routedDevice?.id
                if (now != null && route == null) route = now
                moved = moved || (now != null && now != route)
            }, Handler(Looper.getMainLooper()))
        }

        private fun minBytes() = maxOf(AudioTrack.getMinBufferSize(48000, pcm.channelMask, pcm.encoding), 4 * 1920)

        // 两边都是会回绕的 32 位计数
        private fun level() = written - track.playbackHeadPosition

        /** 还能等多少毫秒，再等声音就断了。 */
        fun spareMs() = (level() / FRAMES_PER_MS - reserve).coerceIn(0, 100)

        fun volume(value: Float) { track.setVolume(value) }

        fun deepen(ms: Int) {
            if (ms == extra) return
            extra = ms
            size = track.setBufferSizeInFrames(base + ms * FRAMES_PER_MS)
        }

        /** 写完一段声音。返回 false 表示输出设备变了，要换一个新的接着写。 */
        fun write(samples: ByteBuffer): Boolean {
            // 系统刚取走一大块时余量也可能是 0，但那时声音没断，不能垫
            val count = track.underrunCount
            val broke = !started || count != underruns
            started = true
            underruns = count
            if (broke && level() < 5 * FRAMES_PER_MS && !put(silence((size - samples.remaining() / 4).coerceAtLeast(0)))) return false
            return put(samples)
        }

        private fun put(samples: ByteBuffer): Boolean {
            while (samples.hasRemaining() && active()) {
                val count = track.write(samples, samples.remaining(), AudioTrack.WRITE_BLOCKING)
                if (count == AudioTrack.ERROR_DEAD_OBJECT) return false
                check(count >= 0) { "写入声音失败（$count）" }
                if (count == 0) break
                written += count / 4
            }
            return true
        }

        fun close() {
            runCatching { track.pause(); track.flush() }
            runCatching { track.release() }
        }
    }

    fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
        val buffer = ByteBuffer.allocateDirect(4096)
        val meta = LongArray(6)
        val output = MediaCodec.BufferInfo()
        var speaker: Speaker? = null
        var decoder: MediaCodec? = null
        var pts = 0L
        var focusHeld = false
        var appliedVolume = 1f
        // 重建后还没写进过数据又失效时不再重试，避免设备异常时空转。
        var rebuilt = false
        try {
            while (active()) {
                // 原生层按序给出声音。缺的包一直等到声卡快空了才放弃，换成一段让解码器补的声音。
                val size = Native.read(id, true, buffer, meta, speaker?.spareMs() ?: 15)
                if (!active()) break
                if (size == -2) continue // 这一包超出缓冲区，已被原生层丢弃
                if (size < 0) break
                if (size > 0 && decoder == null) {
                    decoder = decoder()
                    // 无远端音频时不打断手机正在播放的其他声音。
                    focusHeld = manager.requestAudioFocus(focus) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                    check(focusHeld) { "系统未授予媒体音频焦点" }
                    speaker = Speaker()
                }
                val dec = decoder ?: continue
                var sink = speaker ?: continue
                val requestedVolume = volume
                if (appliedVolume != requestedVolume) {
                    sink.volume(requestedVolume)
                    appliedVolume = requestedVolume
                }
                var pending = 0
                if (size > 0) {
                    sink.deepen(meta[2].toInt())
                    pts += 10_000L
                    val index = dec.dequeueInputBuffer(2_000)
                    if (index >= 0) {
                        buffer.clear().limit(size)
                        val input = dec.getInputBuffer(index)?.apply { clear() }
                        val fits = input != null && size <= input.remaining()
                        if (fits) input.put(buffer)
                        // 放不下也要把输入缓冲还给解码器，否则用完后再也取不到。
                        dec.queueInputBuffer(index, 0, if (fits) size else 0, pts, 0)
                        pending = 1
                    }
                }
                while (active()) {
                    // 等这一包解完马上写进声卡，留到下一轮会白白少掉十几毫秒余量
                    val index = dec.dequeueOutputBuffer(output, if (pending > 0) 5_000 else 0)
                    if (index == MediaCodec.INFO_TRY_AGAIN_LATER) break
                    if (index < 0) continue
                    pending = 0
                    val samples = dec.getOutputBuffer(index)
                    if (samples != null && output.size > 0) {
                        samples.position(output.offset).limit(output.offset + output.size)
                        fun rebuild() {
                            sink.close()
                            sink = Speaker().also { speaker = it }
                            sink.deepen(meta[2].toInt())
                            sink.volume(appliedVolume)
                        }
                        if (sink.moved) rebuild()
                        while (!sink.write(samples)) {
                            check(!rebuilt) { "声音输出设备不可用" }
                            rebuilt = true
                            rebuild()
                        }
                        rebuilt = false
                    }
                    dec.releaseOutputBuffer(index, false)
                }
            }
        } finally {
            speaker?.close()
            if (focusHeld) runCatching { manager.abandonAudioFocusRequest(focus) }
            runCatching { decoder?.stop() }
            runCatching { decoder?.release() }
        }
    }

    internal companion object {
        const val FRAMES_PER_MS = 48
        /** 电脑端每隔这么久一起发两包。 */
        const val PAIR_MS = 20
        /** 和原生层 `audio.rs` 的上限一致。 */
        const val MAX_EXTRA_MS = 60

        private fun silence(frames: Int): ByteBuffer = ByteBuffer.allocateDirect(frames * 4)

        /** 优先用系统自带的软件解码器：丢包时要靠它补声音，厂商的不一定会补。 */
        fun decoder(): MediaCodec {
            val decoder = listOf("c2.android.opus.decoder", "OMX.google.opus.decoder")
                .firstNotNullOfOrNull { runCatching { MediaCodec.createByCodecName(it) }.getOrNull() }
                ?: MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            try {
                decoder.configure(format(), null, null, 0)
                decoder.start()
            } catch (e: Exception) {
                decoder.release()
                throw e
            }
            return decoder
        }

        private fun format(): MediaFormat {
            val head = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN)
                .put("OpusHead".toByteArray(Charsets.US_ASCII))
                .put(1).put(2).putShort(0).putInt(48_000).putShort(0).put(0)
            head.flip()
            fun nanos(value: Long) = ByteBuffer.allocate(8).order(ByteOrder.nativeOrder()).putLong(0, value)
            return MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, 48_000, 2).apply {
                setByteBuffer("csd-0", head)
                setByteBuffer("csd-1", nanos(0))
                setByteBuffer("csd-2", nanos(80_000_000))
            }
        }
    }
}
