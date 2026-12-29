//! 单 Activity 入口；界面由 Compose、Material 3 Expressive 与 Navigation 3 承担。

package com.shizkmoon.xxt

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.Composable
import com.shizkmoon.xxt.ui.XxtApp

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val container = (application as XxtApplication).container
        setContent { App(container, onExit = { finish() }) }
    }
}

@Composable
private fun App(container: AppContainer, onExit: () -> Unit) {
    XxtApp(container = container, onExit = onExit)
}
