//! Web Mercator 与 OSM 瓦片坐标换算，纯 Kotlin 实现。

package com.shizkmoon.xxt.util

import kotlin.math.PI
import kotlin.math.atan
import kotlin.math.floor
import kotlin.math.ln
import kotlin.math.sinh
import kotlin.math.tan

data class TileKey(val z: Int, val x: Int, val y: Int)

data class LatLon(val lat: Double, val lon: Double)

object MapMath {
    const val MIN_ZOOM = 3
    const val MAX_ZOOM = 19
    const val TILE_SIZE = 256.0

    fun clampLat(lat: Double): Double = lat.coerceIn(-85.05112878, 85.05112878)

    fun clampLon(lon: Double): Double {
        var value = lon
        while (value > 180.0) value -= 360.0
        while (value < -180.0) value += 360.0
        return value
    }

    fun lonToNormX(lon: Double): Double = (clampLon(lon) + 180.0) / 360.0

    fun normXToLon(x: Double): Double = x * 360.0 - 180.0

    fun latToNormY(lat: Double): Double {
        val rad = clampLat(lat) * PI / 180.0
        return (1.0 - ln(tan(rad) + 1.0 / kotlin.math.cos(rad)) / PI) / 2.0
    }

    fun normYToLat(y: Double): Double = atan(sinh(PI * (1.0 - 2.0 * y))) * 180.0 / PI

    fun worldSize(zoom: Int): Double = TILE_SIZE * (1 shl zoom)

    fun centerWorldPixel(center: LatLon, zoom: Int): Pair<Double, Double> {
        val size = worldSize(zoom)
        return lonToNormX(center.lon) * size to latToNormY(center.lat) * size
    }

    fun tileFor(lat: Double, lon: Double, zoom: Int): TileKey {
        val n = 1 shl zoom
        val normX = lonToNormX(lon)
        val normY = latToNormY(lat)
        val x = floor(normX * n).toInt().coerceIn(0, n - 1)
        val y = floor(normY * n).toInt().coerceIn(0, n - 1)
        return TileKey(zoom, x, y)
    }

    fun panCenter(center: LatLon, zoom: Int, dxPx: Float, dyPx: Float): LatLon {
        val size = worldSize(zoom)
        val nx = (lonToNormX(center.lon) - dxPx / size).coerceIn(0.0, 1.0)
        val ny = (latToNormY(center.lat) - dyPx / size).coerceIn(0.0, 1.0)
        return LatLon(normYToLat(ny), normXToLon(nx))
    }
}
