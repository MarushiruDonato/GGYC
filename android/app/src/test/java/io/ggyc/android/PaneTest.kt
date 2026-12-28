package io.ggyc.android

import kotlinx.coroutines.*
import org.junit.Assert.*
import org.junit.Test

class PaneTest {
    /** 列一次目录比两个文件传完的间隔还久。 */
    @Test
    fun arrivingFilesDoNotInterruptTheListing() = runBlocking {
        val pane = Pane(Side.Local)
        var (started, listed) = 0 to 0
        fun refresh() {
            if (!pane.canRefresh()) return
            pane.load(this, ::refresh) {
                started++
                delay(100)
                pane.loading = false
                listed++
            }
        }
        repeat(20) {
            refresh()
            delay(20)
        }
        assertTrue("$listed", listed >= 2)
        // 最后到的文件也要列出来
        withTimeout(2_000) { while (pane.loading) delay(10) }
        assertEquals(started, listed)
    }

    @Test
    fun arrivingFilesDoNotCancelOpeningAnotherFolder() = runBlocking {
        val pane = Pane(Side.Local).apply { path = "/a" }
        var refreshed = false
        pane.load(this, { refreshed = true }) {
            delay(50)
            pane.path = "/a/b"
            pane.loading = false
        }
        repeat(3) {
            assertFalse(pane.canRefresh())
            delay(5)
        }
        pane.job!!.join()
        assertEquals("/a/b", pane.path)
        assertTrue(refreshed)
    }
}
