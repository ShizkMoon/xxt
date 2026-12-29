//! 进程级依赖容器：存储、HTTP 客户端、瓦片缓存与设备定位。

package com.shizkmoon.xxt

import android.content.Context
import com.shizkmoon.xxt.data.AppStore
import com.shizkmoon.xxt.data.TileRepository
import com.shizkmoon.xxt.data.XxtRepository
import com.shizkmoon.xxt.location.DeviceLocation
import java.io.File
import java.util.concurrent.TimeUnit
import okhttp3.Cache
import okhttp3.OkHttpClient

class AppContainer(context: Context) {
    val store = AppStore(context)
    val deviceLocation = DeviceLocation(context)

    val apiHttp: OkHttpClient = OkHttpClient.Builder()
        .connectTimeout(10, TimeUnit.SECONDS)
        .readTimeout(45, TimeUnit.SECONDS)
        .writeTimeout(20, TimeUnit.SECONDS)
        .build()

    private val tileHttp: OkHttpClient = OkHttpClient.Builder()
        .connectTimeout(10, TimeUnit.SECONDS)
        .readTimeout(20, TimeUnit.SECONDS)
        .cache(Cache(File(context.cacheDir, "tiles").apply { mkdirs() }, 32L * 1024 * 1024))
        .addInterceptor { chain ->
            val request = chain.request().newBuilder()
                .header("User-Agent", USER_AGENT)
                .build()
            chain.proceed(request)
        }
        .build()

    val repository = XxtRepository(store, apiHttp)
    val tiles = TileRepository(tileHttp)

    private companion object {
        const val USER_AGENT = "xxt-android/0.1 (https://github.com/ShizkMoon/xxt)"
    }
}
