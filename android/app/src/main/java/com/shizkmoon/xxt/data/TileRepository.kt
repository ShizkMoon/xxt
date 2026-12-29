//! OpenStreetMap 瓦片加载与内存/磁盘缓存；遵守 OSM 瓦片使用策略，只按需读取可见区域。

package com.shizkmoon.xxt.data

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache
import com.shizkmoon.xxt.util.TileKey
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import okhttp3.Request

class TileRepository(private val client: OkHttpClient) {
    private val cache = LruCache<String, Bitmap>(48)

    fun cached(key: TileKey): Bitmap? = synchronized(cache) { cache.get(key.cacheKey()) }

    suspend fun load(key: TileKey): Bitmap? {
        cached(key)?.let { return it }
        return withContext(Dispatchers.IO) {
            val count = 1 shl key.z
            if (key.y !in 0 until count) return@withContext null
            val x = ((key.x % count) + count) % count
            val url = "https://tile.openstreetmap.org/${key.z}/$x/${key.y}.png"
            val request = Request.Builder().url(url).build()
            val bitmap = runCatching {
                client.newCall(request).execute().use { response ->
                    if (!response.isSuccessful) return@use null
                    val bytes = response.body.bytes()
                    if (bytes.isEmpty()) null else BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                }
            }.getOrNull()
            if (bitmap != null) {
                synchronized(cache) { cache.put(key.cacheKey(), bitmap) }
            }
            bitmap
        }
    }

    private fun TileKey.cacheKey(): String = "$z/$x/$y"
}
