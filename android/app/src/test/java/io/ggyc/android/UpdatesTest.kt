package io.ggyc.android

import org.junit.Assert.*
import org.junit.Test

class UpdatesTest {
    private val hour = 3_600_000L
    private val now = 1_800_000_000_000L

    private fun release(tag: String, vararg assets: String, extra: String = "") =
        """{"tag_name":"$tag"$extra,"assets":[${assets.joinToString { """{"name":"$it","size":7}""" }}]}"""

    @Test fun versionsCompareByNumberAndRejectSuffixes() {
        assertTrue(Version(0, 1, 10) > Version(0, 1, 9))
        assertTrue(Version(1, 0, 0) > Version(0, 9, 9))
        assertEquals(Version(1, 2, 3), Version.parse("v1.2.3"))
        for (bad in listOf("1.2", "1.2.3.4", "1.2.3-beta", "gstreamer-1.28.7", "1..3", "+1.2.3", "")) assertNull(bad, Version.parse(bad))
    }

    @Test fun latestNeedsBothFilesAndIgnoresDraftsAndOtherPackages() {
        fun apk(v: String) = arrayOf("GGYC-Android-$v.apk", "GGYC-Android-$v.apk.sha256")
        val list = listOf(
            release("v0.1.9", *apk("0.1.9")),
            release("v0.1.10", *apk("0.1.10")),
            release("v0.2.0", "GGYC-Setup-0.2.0.exe", "GGYC-Setup-0.2.0.exe.sha256"),
            release("v0.3.0", "GGYC-Android-0.3.0.apk"),
            release("v0.4.0", *apk("0.4.0"), extra = ""","draft":true"""),
            release("v0.5.0", *apk("0.5.0"), extra = ""","prerelease":true"""),
            release("gstreamer-1.28.7", "x.zip"),
        ).joinToString(prefix = "[", postfix = "]")
        assertEquals(Release(Version(0, 1, 10), 7), Release.latest(list))
        assertNull(Release.latest("[]"))
    }

    @Test fun feedListsVersionsNewestFirst() {
        val feed = listOf("v0.1.9", "gstreamer-1.28.7", "v0.1.10", "v0.1.9")
            .joinToString("") { """<link href="$REPO/releases/tag/$it"/>""" }
        assertEquals(listOf(Version(0, 1, 10), Version(0, 1, 9)), Release.feed(feed).map { it.version })
    }

    @Test fun checksumFileMustHoldAHash() {
        assertEquals("ab".repeat(32), Release.hash("${"AB".repeat(32)}  GGYC-Android-1.0.0.apk\n"))
        assertThrows(IllegalStateException::class.java) { Release.hash("<html>") }
    }

    @Test fun automaticChecksFollowTheChosenInterval() {
        assertEquals(0L, untilCheck(now, 0, 0, UpdateEvery.Day))
        assertEquals(hour, untilCheck(now, now - 23 * hour, 0, UpdateEvery.Day))
        assertEquals(0L, untilCheck(now, now - 24 * hour, 0, UpdateEvery.Day))
        assertEquals(6 * 24 * hour, untilCheck(now, now - 24 * hour, 0, UpdateEvery.Week))
        assertNull(untilCheck(now, 0, 0, UpdateEvery.Never))
        // 失败后一小时再试
        assertEquals(hour / 2, untilCheck(now, now - 48 * hour, now - hour / 2, UpdateEvery.Day))
        // 手机时间被调回去
        assertEquals(0L, untilCheck(now, now + 48 * hour, 0, UpdateEvery.Day))
    }
}
