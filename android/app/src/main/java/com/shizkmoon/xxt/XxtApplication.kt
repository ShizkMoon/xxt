//! 应用入口，持有进程级依赖容器。

package com.shizkmoon.xxt

import android.app.Application

class XxtApplication : Application() {
    lateinit var container: AppContainer
        private set

    override fun onCreate() {
        super.onCreate()
        container = AppContainer(this)
    }
}
