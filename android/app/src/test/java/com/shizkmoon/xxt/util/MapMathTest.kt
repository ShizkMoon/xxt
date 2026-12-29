//! Web Mercator 换算、瓦片定位与平移方向的 JVM 单测。

package com.shizkmoon.xxt.util

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class MapMathTest {
    @Test
    fun projectionRoundTripsCommonCoordinates() {
        val points = listOf(
            LatLon(0.0, 0.0),
            LatLon(39.9042, 116.4074),
            LatLon(-33.8688, 151.2093),
            LatLon(64.1466, -21.9426),
        )
        for (point in points) {
            val lon = MapMath.normXToLon(MapMath.lonToNormX(point.lon))
            val lat = MapMath.normYToLat(MapMath.latToNormY(point.lat))
            assertEquals(point.lon, lon, 1e-9)
            assertEquals(point.lat, lat, 1e-9)
        }
    }

    @Test
    fun tileForOriginAtZoomOneIsBottomRight() {
        val tile = MapMath.tileFor(0.0, 0.0, 1)
        assertEquals(TileKey(1, 1, 1), tile)
    }

    @Test
    fun tileForBeijingAtZoomFour() {
        val tile = MapMath.tileFor(39.9042, 116.4074, 4)
        assertEquals(4, tile.z)
        assertEquals(13, tile.x)
        assertEquals(6, tile.y)
    }

    @Test
    fun worldSizeDoublesPerZoom() {
        assertEquals(2048.0, MapMath.worldSize(3), 0.0)
        assertEquals(256.0 * (1 shl 19), MapMath.worldSize(19), 0.0)
    }

    @Test
    fun positiveHorizontalPanMovesCenterWest() {
        val moved = MapMath.panCenter(LatLon(0.0, 0.0), 3, 256f, 0f)
        assertEquals(-45.0, moved.lon, 1e-9)
        assertEquals(0.0, moved.lat, 1e-9)
    }

    @Test
    fun positiveVerticalPanMovesCenterNorth() {
        val moved = MapMath.panCenter(LatLon(0.0, 0.0), 3, 0f, 256f)
        assertTrue(moved.lat > 0.0)
        assertEquals(0.0, moved.lon, 1e-9)
    }

    @Test
    fun clampsLatitudeAndWrapsLongitude() {
        assertEquals(-85.05112878, MapMath.clampLat(-90.0), 1e-9)
        assertEquals(85.05112878, MapMath.clampLat(90.0), 1e-9)
        assertEquals(-170.0, MapMath.clampLon(190.0), 1e-9)
        assertEquals(170.0, MapMath.clampLon(-190.0), 1e-9)
    }
}
