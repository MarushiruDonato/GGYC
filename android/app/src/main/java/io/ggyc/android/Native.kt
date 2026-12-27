package io.ggyc.android

import android.app.Application
import androidx.annotation.Keep
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelChildren
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicLong

internal object Native {
    init { System.loadLibrary("ggyc_android") }
    private var app: Application? = null

    fun start(app: Application, path: String): String {
        this.app = app
        return init(app, path)
    }

    /** 原生层读取系统选择器给的文件时回调，见 [Storage.open]。 */
    @Keep
    fun openSource(uri: String): Int = app?.let { Storage.open(it, uri) } ?: -1

    private external fun init(app: Application, path: String): String
    external fun call(request: String): String
    external fun next(id: Long): String
    external fun input(id: Long, kind: Int, a: Int, b: Int): Boolean
    external fun read(id: Long, audio: Boolean, buffer: ByteBuffer, meta: LongArray, timeoutMs: Int): Int
    external fun decoded(id: Long, frame: Long, captureUs: Long, elapsedUs: Long)
}

internal object Bridge {
    private val ids = AtomicLong()

    private fun result(text: String) = JSONObject(text).also {
        if (it.has("error")) error(it.getString("error"))
    }

    suspend fun init(app: Application) = withContext(Dispatchers.IO) {
        result(Native.start(app, app.noBackupFilesDir.resolve("identity").absolutePath))
    }

    suspend fun request(json: JSONObject) = withContext(Dispatchers.IO) {
        result(Native.call(json.toString()))
    }

    // id 隔离每一轮连接，旧 Surface/解码线程不能操作新会话。
    fun action(id: Long, kind: String, vararg params: Pair<String, Any?>): Boolean {
        if (id == 0L) return false
        val data = obj("op" to "action", "id" to id, "action" to obj("kind" to kind, *params))
        return JSONObject(Native.call(data.toString())).optBoolean("accepted")
    }

    fun close(id: Long) {
        if (id != 0L) Native.call(obj("op" to "close", "id" to id).toString())
    }

    suspend fun run(
        task: JSONObject,
        started: (Long) -> Unit = {},
        event: (JSONObject) -> Unit = {},
    ): JSONObject = coroutineScope {
        val id = ids.incrementAndGet()
        try {
            // start 只登记任务并交给 Tokio，和 started 同步完成。取消时不会漏掉刚登记的互斥名额。
            currentCoroutineContext().ensureActive()
            result(Native.call(obj("op" to "start", "id" to id, "task" to task).toString()))
            // 取消时当场关闭原生任务，不等阻塞的 next 超时返回。否则紧接着发起的在线检测
            // 会把旧任务占着的设备当成正在检测而跳过。UNDISPATCHED 保证登记后立即生效。
            launch(Dispatchers.Unconfined, CoroutineStart.UNDISPATCHED) {
                try { awaitCancellation() } finally { close(id) }
            }
            started(id)
            poll(id, event)
        } finally {
            close(id)
            currentCoroutineContext().cancelChildren()
        }
    }

    private suspend fun poll(id: Long, event: (JSONObject) -> Unit): JSONObject {
        while (true) {
            currentCoroutineContext().ensureActive()
            val update = withContext(Dispatchers.IO) { result(Native.next(id)) }
            when (update.text("kind")) {
                "" -> continue
                "done" -> return update.getJSONObject("result")
                "error" -> error(update.getString("message"))
                else -> event(update)
            }
        }
    }
}

internal suspend fun attempt(failure: (String) -> Unit, block: suspend () -> Unit) {
    try {
        block()
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        // close 与正在执行的 JNI 调用可能同时完成。已取消的任务不能向后来启动的会话报告失败。
        currentCoroutineContext().ensureActive()
        failure(e.message ?: "操作失败，请重试")
    } catch (e: LinkageError) {
        currentCoroutineContext().ensureActive()
        failure("主控组件加载失败，请检查安装包与设备架构。")
    }
}
