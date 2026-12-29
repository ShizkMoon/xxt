//! 签到位置选择：自绘 OSM 瓦片地图、设备定位与地址保存。

package com.shizkmoon.xxt.ui.checkin

import android.Manifest
import android.location.Geocoder
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.LocationOn
import androidx.compose.material.icons.rounded.MyLocation
import androidx.compose.material.icons.rounded.Remove
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableDoubleStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import com.shizkmoon.xxt.AppContainer
import com.shizkmoon.xxt.data.TileRepository
import com.shizkmoon.xxt.data.toUserMessage
import com.shizkmoon.xxt.ui.components.NoticeCard
import com.shizkmoon.xxt.util.LatLon
import com.shizkmoon.xxt.util.MapMath
import com.shizkmoon.xxt.util.TileKey
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.Locale
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

private data class TilePlacement(val key: TileKey, val x: Float, val y: Float)

@Composable
fun MapPickerScreen(container: AppContainer, onDone: () -> Unit) {
    val repository = container.repository
    val tiles = container.tiles
    val deviceLocation = container.deviceLocation
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var center by remember { mutableStateOf(LatLon(39.9042, 116.4074)) }
    var zoom by rememberSaveable { mutableIntStateOf(4) }
    var address by rememberSaveable { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    var saving by remember { mutableStateOf(false) }
    var locating by remember { mutableStateOf(false) }
    var resolving by remember { mutableStateOf(false) }
    var viewport by remember { mutableStateOf(IntSize.Zero) }

    val centerRef = rememberUpdatedState(center)
    val zoomRef = rememberUpdatedState(zoom)

    LaunchedEffect(Unit) {
        try {
            val saved = repository.getLocation()
            if (saved != null) {
                center = LatLon(saved.latitude, saved.longitude)
                zoom = 16
                address = saved.address
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Throwable) {
            error = e.toUserMessage()
        }
    }

    val locateNow: () -> Unit = {
        if (!locating) {
            locating = true
            error = null
            scope.launch {
                try {
                    val location = deviceLocation.current()
                    if (location == null) {
                        error = "无法读取当前位置，请检查系统定位开关与权限。"
                    } else {
                        val target = LatLon(location.latitude, location.longitude)
                        center = target
                        zoom = 16
                        val found = reverseGeocode(context, target)
                        if (!found.isNullOrBlank()) address = found.take(200)
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Throwable) {
                    error = "读取当前位置失败：${e.toUserMessage()}"
                } finally {
                    locating = false
                }
            }
        }
    }

    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { result ->
        if (result.values.any { it }) locateNow() else error = "需要定位权限才能读取当前位置。"
    }

    Column(
        modifier = Modifier.fillMaxSize().background(MaterialTheme.colorScheme.background).imePadding(),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(onClick = onDone) {
                Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回")
            }
            Text("选择签到位置", style = MaterialTheme.typography.titleLarge, modifier = Modifier.weight(1f))
        }

        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
                .padding(horizontal = 8.dp)
                .clip(MaterialTheme.shapes.extraLarge)
                .background(MaterialTheme.colorScheme.surfaceContainerHigh)
                .onSizeChanged { viewport = it }
                .pointerInput(Unit) {
                    detectTransformGestures { _, pan, zoomChange, _ ->
                        val currentZoom = zoomRef.value
                        val currentCenter = centerRef.value
                        if (pan != Offset.Zero) {
                            center = MapMath.panCenter(currentCenter, currentZoom, pan.x, pan.y)
                        }
                        if (zoomChange > 1.15f && currentZoom < MapMath.MAX_ZOOM) {
                            zoom = currentZoom + 1
                        } else if (zoomChange < 0.85f && currentZoom > MapMath.MIN_ZOOM) {
                            zoom = currentZoom - 1
                        }
                    }
                },
        ) {
            val placements = remember(center, zoom, viewport) { tilePlacements(center, zoom, viewport) }
            val tileDp = (MapMath.TILE_SIZE.toFloat() / LocalDensity.current.density).dp
            placements.forEach { placement ->
                key(placement.key) {
                    TileImage(
                        tiles = tiles,
                        tileKey = placement.key,
                        x = placement.x,
                        y = placement.y,
                        tileSize = tileDp,
                    )
                }
            }
            Icon(
                Icons.Rounded.LocationOn,
                contentDescription = "地图中心",
                modifier = Modifier.align(Alignment.Center).size(40.dp),
                tint = MaterialTheme.colorScheme.primary,
            )
            Column(
                modifier = Modifier.align(Alignment.CenterEnd).padding(12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                FilledTonalIconButton(onClick = { if (zoom < MapMath.MAX_ZOOM) zoom += 1 }) {
                    Icon(Icons.Rounded.Add, contentDescription = "放大")
                }
                FilledTonalIconButton(onClick = { if (zoom > MapMath.MIN_ZOOM) zoom -= 1 }) {
                    Icon(Icons.Rounded.Remove, contentDescription = "缩小")
                }
                FilledTonalIconButton(
                    onClick = {
                        if (deviceLocation.hasPermission()) {
                            locateNow()
                        } else {
                            permissionLauncher.launch(
                                arrayOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION),
                            )
                        }
                    },
                    enabled = !locating,
                ) {
                    if (locating) {
                        LoadingIndicator(modifier = Modifier.size(20.dp))
                    } else {
                        Icon(Icons.Rounded.MyLocation, contentDescription = "使用当前位置")
                    }
                }
            }
            Surface(
                shape = MaterialTheme.shapes.small,
                color = MaterialTheme.colorScheme.surfaceContainer.copy(alpha = 0.85f),
                modifier = Modifier.align(Alignment.BottomStart).padding(10.dp),
            ) {
                Text(
                    "© OpenStreetMap contributors",
                    modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
                    style = MaterialTheme.typography.labelSmall,
                )
            }
        }

        Surface(
            shape = MaterialTheme.shapes.extraLarge,
            color = MaterialTheme.colorScheme.surfaceContainerLow,
            modifier = Modifier.fillMaxWidth().padding(8.dp),
        ) {
            Column(
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 14.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text("签到位置", style = MaterialTheme.typography.titleMedium, modifier = Modifier.weight(1f))
                    Text(
                        String.format(Locale.US, "%.5f, %.5f", center.lat, center.lon),
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(
                        onClick = {
                            if (deviceLocation.hasPermission()) {
                                locateNow()
                            } else {
                                permissionLauncher.launch(
                                    arrayOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION),
                                )
                            }
                        },
                        enabled = !locating,
                        modifier = Modifier.weight(1f),
                    ) {
                        if (locating) {
                            LoadingIndicator(modifier = Modifier.size(16.dp))
                            Spacer(Modifier.width(8.dp))
                            Text("定位中…")
                        } else {
                            Text("使用当前位置")
                        }
                    }
                    OutlinedButton(
                        onClick = {
                            if (!resolving) {
                                resolving = true
                                error = null
                                scope.launch {
                                    try {
                                        val found = reverseGeocode(context, center)
                                        if (found.isNullOrBlank()) {
                                            error = "未解析到地址，请手动填写或移动地图后再试。"
                                        } else {
                                            address = found.take(200)
                                        }
                                    } finally {
                                        resolving = false
                                    }
                                }
                            }
                        },
                        enabled = !resolving,
                        modifier = Modifier.weight(1f),
                    ) {
                        if (resolving) {
                            LoadingIndicator(modifier = Modifier.size(16.dp))
                        } else {
                            Text("解析地址")
                        }
                    }
                }
                OutlinedTextField(
                    value = address,
                    onValueChange = { value -> if (value.length <= 200) address = value },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("地址") },
                    placeholder = { Text("填写或解析签到地点地址") },
                    singleLine = true,
                    enabled = !saving,
                    supportingText = { Text("${address.length}/200，保存后用于位置签到") },
                )
                if (error != null) {
                    NoticeCard(message = error.orEmpty(), isError = true, onDismiss = { error = null })
                }
                Button(
                    onClick = {
                        if (saving) return@Button
                        val trimmed = address.trim()
                        if (trimmed.isEmpty()) {
                            error = "请先填写签到地址。"
                            return@Button
                        }
                        saving = true
                        error = null
                        val target = center
                        scope.launch {
                            try {
                                repository.saveLocation(latitude = target.lat, longitude = target.lon, address = trimmed)
                                onDone()
                            } catch (e: CancellationException) {
                                throw e
                            } catch (e: Throwable) {
                                error = "保存失败：${e.toUserMessage()}"
                            } finally {
                                saving = false
                            }
                        }
                    },
                    enabled = !saving && address.isNotBlank(),
                    modifier = Modifier.fillMaxWidth().heightIn(min = 50.dp),
                ) {
                    if (saving) {
                        LoadingIndicator(modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(8.dp))
                        Text("保存中…")
                    } else {
                        Text("保存位置")
                    }
                }
            }
        }
    }
}

@Composable
private fun TileImage(
    tiles: TileRepository,
    tileKey: TileKey,
    x: Float,
    y: Float,
    tileSize: androidx.compose.ui.unit.Dp,
) {
    val bitmap by produceState(
        initialValue = tiles.cached(tileKey),
        key1 = tileKey,
    ) {
        if (value == null) {
            value = try {
                tiles.load(tileKey)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Throwable) {
                null
            }
        }
    }
    Box(
        modifier = Modifier
            .offset { IntOffset(x.roundToInt(), y.roundToInt()) }
            .size(tileSize)
            .background(MaterialTheme.colorScheme.surfaceContainerHigh),
    ) {
        bitmap?.let { image ->
            Image(
                bitmap = image.asImageBitmap(),
                contentDescription = null,
                modifier = Modifier.fillMaxSize(),
                contentScale = ContentScale.FillBounds,
            )
        }
    }
}

private fun tilePlacements(center: LatLon, zoom: Int, viewport: IntSize): List<TilePlacement> {
    if (viewport.width <= 0 || viewport.height <= 0) return emptyList()
    val (centerX, centerY) = MapMath.centerWorldPixel(center, zoom)
    val left = centerX - viewport.width / 2.0
    val top = centerY - viewport.height / 2.0
    val count = 1 shl zoom
    val firstX = floor(left / MapMath.TILE_SIZE).toInt()
    val lastX = floor((left + viewport.width) / MapMath.TILE_SIZE).toInt()
    val firstY = floor(top / MapMath.TILE_SIZE).toInt()
    val lastY = floor((top + viewport.height) / MapMath.TILE_SIZE).toInt()
    return buildList {
        for (ty in max(firstY, 0)..min(lastY, count - 1)) {
            for (tx in firstX..lastX) {
                val key = TileKey(zoom, Math.floorMod(tx, count), ty)
                val px = (tx * MapMath.TILE_SIZE - left).toFloat()
                val py = (ty * MapMath.TILE_SIZE - top).toFloat()
                add(TilePlacement(key, px, py))
            }
        }
    }
}

private suspend fun reverseGeocode(context: android.content.Context, point: LatLon): String? =
    withContext(Dispatchers.IO) {
        try {
            @Suppress("DEPRECATION")
            val geocoder = Geocoder(context.applicationContext, Locale.getDefault())
            @Suppress("DEPRECATION")
            geocoder.getFromLocation(point.lat, point.lon, 1)
                ?.firstOrNull()
                ?.getAddressLine(0)
                ?.takeIf { it.isNotBlank() }
        } catch (_: Throwable) {
            null
        }
    }
