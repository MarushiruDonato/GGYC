package io.ggyc.android

import android.app.Application
import android.content.Context
import androidx.core.content.edit
import androidx.test.runner.AndroidJUnitRunner

/** 关掉自动检查更新，测试期间不访问网络，也不会弹出更新窗口。 */
class TestRunner : AndroidJUnitRunner() {
    override fun callApplicationOnCreate(app: Application) {
        app.getSharedPreferences("ggyc", Context.MODE_PRIVATE).edit(commit = true) { putString("updates", UpdateEvery.Never.name) }
        super.callApplicationOnCreate(app)
    }
}
