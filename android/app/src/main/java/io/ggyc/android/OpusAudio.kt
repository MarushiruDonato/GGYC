package io.ggyc.android

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Handler
import android.os.Looper
import android.os.Process
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** 48 kHz 双声道、每帧 10 ms。与视频独立消费，写声卡时不会阻塞网络线程。 */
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

    private fun track(): AudioTrack {
        val min = AudioTrack.getMinBufferSize(48000, pcm.channelMask, pcm.encoding)
        return AudioTrack.Builder()
            .setAudioAttributes(attributes)
            .setAudioFormat(pcm).setTransferMode(AudioTrack.MODE_STREAM)
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setBufferSizeInBytes(maxOf(min, 4 * 1920)).build()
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

    fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
        val buffer = ByteBuffer.allocateDirect(4096)
        val meta = LongArray(6)
        val output = MediaCodec.BufferInfo()
        var seq = -1L
        var player: AudioTrack? = null
        var decoder: MediaCodec? = null
        var pts = 0L
        var focusHeld = false
        var appliedVolume = 1f
        // 重建后还没写进过数据又失效时不再重试，避免设备异常时空转。
        var rebuilt = false
        try {
            while (active()) {
                val size = Native.read(id, true, buffer, meta, 15)
                if (!active()) break
                if (size == -2) continue // 这一包超出缓冲区，已被原生层丢弃
                if (size < 0) break
                if (size > 0 && decoder == null) {
                    decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
                    decoder.configure(format(), null, null, 0)
                    decoder.start()
                    // 无远端音频时不打断手机正在播放的其他声音。
                    focusHeld = manager.requestAudioFocus(focus) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                    check(focusHeld) { "系统未授予媒体音频焦点" }
                    player = track()
                    player.play()
                }
                val dec = decoder ?: continue
                var sink = player ?: continue
                val requestedVolume = volume
                if (appliedVolume != requestedVolume) {
                    sink.setVolume(requestedVolume)
                    appliedVolume = requestedVolume
                }
                if (size > 0) {
                    val current = meta[1]
                    val delta = (current - seq) and 0xffffffffL
                    if (seq != -1L && (delta == 0L || delta > 0x7fffffffL)) continue
                    seq = current
                    pts += 10_000L * delta.coerceIn(1, 10)
                    val index = dec.dequeueInputBuffer(2_000)
                    if (index >= 0) {
                        buffer.clear().limit(size)
                        val input = dec.getInputBuffer(index)?.apply { clear() }
                        val fits = input != null && size <= input.remaining()
                        if (fits) input.put(buffer)
                        // 放不下也要把输入缓冲还给解码器，否则用完后再也取不到。
                        dec.queueInputBuffer(index, 0, if (fits) size else 0, pts, 0)
                    }
                }
                while (active()) {
                    val index = dec.dequeueOutputBuffer(output, 0)
                    if (index == MediaCodec.INFO_TRY_AGAIN_LATER) break
                    if (index < 0) continue
                    val samples = dec.getOutputBuffer(index)
                    if (samples != null && output.size > 0) {
                        samples.position(output.offset).limit(output.offset + output.size)
                        while (samples.hasRemaining() && active()) {
                            val written = sink.write(samples, samples.remaining(), AudioTrack.WRITE_BLOCKING)
                            if (written == AudioTrack.ERROR_DEAD_OBJECT && !rebuilt) {
                                // 输出设备变化后旧的 AudioTrack 不能再用，换一个接着写。
                                rebuilt = true
                                sink.release()
                                sink = track().also { player = it }
                                sink.setVolume(appliedVolume)
                                sink.play()
                                continue
                            }
                            check(written >= 0) { "写入声音失败（$written）" }
                            if (written == 0) break
                            rebuilt = false
                        }
                    }
                    dec.releaseOutputBuffer(index, false)
                }
            }
        } finally {
            runCatching { player?.pause(); player?.flush() }
            runCatching { player?.release() }
            if (focusHeld) runCatching { manager.abandonAudioFocusRequest(focus) }
            runCatching { decoder?.stop() }
            runCatching { decoder?.release() }
        }
    }
}
