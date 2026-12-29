//! 签到页：扫描课程签到活动，处理点击签到与位置签到。

package com.shizkmoon.xxt.ui.checkin

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.HelpOutline
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Gesture
import androidx.compose.material.icons.rounded.LocationOn
import androidx.compose.material.icons.rounded.Password
import androidx.compose.material.icons.rounded.QrCode
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Schedule
import androidx.compose.material.icons.rounded.TaskAlt
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.shizkmoon.xxt.AppContainer
import com.shizkmoon.xxt.data.CheckinLocation
import com.shizkmoon.xxt.ui.components.EmptyState
import com.shizkmoon.xxt.ui.components.ErrorState
import com.shizkmoon.xxt.ui.components.LoadingState
import com.shizkmoon.xxt.ui.components.NoticeCard
import com.shizkmoon.xxt.ui.components.ScreenHeader
import com.shizkmoon.xxt.ui.components.SimpleViewModelFactory
import com.shizkmoon.xxt.ui.components.StatusPill
import com.shizkmoon.xxt.util.Formats
import java.util.Locale

@Composable
fun CheckinScreen(container: AppContainer, onOpenMap: () -> Unit) {
    val vm: CheckinViewModel = viewModel(
        factory = SimpleViewModelFactory { CheckinViewModel(container.store, container.repository) },
    )
    val ui by vm.ui.collectAsStateWithLifecycle()
    val appState by container.store.state.collectAsStateWithLifecycle()
    var confirmItem by remember { mutableStateOf<CheckinItemUi?>(null) }

    LaunchedEffect(appState.profileId) { vm.refresh() }

    Column(modifier = Modifier.fillMaxSize()) {
        ScreenHeader(
            title = "签到",
            subtitle = "扫描进行中的签到活动",
            modifier = Modifier.padding(horizontal = 20.dp),
            trailing = {
                FilledTonalIconButton(onClick = { vm.refresh(userInitiated = true) }) {
                    Icon(Icons.Rounded.Refresh, contentDescription = "刷新签到")
                }
            },
        )
        Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
            when {
                ui.loading -> LoadingState("正在扫描签到活动…", Modifier.align(Alignment.Center))
                ui.error != null && ui.items.isEmpty() && ui.issues.isEmpty() -> ErrorState(
                    message = ui.error.orEmpty(),
                    onRetry = vm::retry,
                    modifier = Modifier.align(Alignment.Center),
                )
                else -> PullToRefreshBox(
                    isRefreshing = ui.refreshing,
                    onRefresh = { vm.refresh(userInitiated = true) },
                    modifier = Modifier.fillMaxSize(),
                ) {
                    LazyColumn(
                        modifier = Modifier.fillMaxSize(),
                        contentPadding = PaddingValues(start = 20.dp, end = 20.dp, top = 4.dp, bottom = 28.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        ui.message?.let { message ->
                            item(key = "message") {
                                NoticeCard(message = message, onDismiss = vm::dismissMessage)
                            }
                        }
                        if (ui.error != null) {
                            item(key = "error") {
                                NoticeCard(message = ui.error.orEmpty(), isError = true, onDismiss = vm::dismissMessage)
                            }
                        }
                        item(key = "location") {
                            LocationCard(location = ui.location, onOpenMap = onOpenMap)
                        }
                        if (ui.issues.isNotEmpty()) {
                            items(ui.issues, key = { "issue-${it.hashCode()}" }) { issue ->
                                NoticeCard(
                                    message = if (issue.courseName.isNullOrBlank()) issue.message else "${issue.courseName}：${issue.message}",
                                    onDismiss = { vm.refresh(userInitiated = true) },
                                )
                            }
                        }
                        if (ui.items.isEmpty()) {
                            item(key = "empty") {
                                EmptyState(
                                    icon = Icons.Rounded.TaskAlt,
                                    title = "暂时没有进行中的签到",
                                    subtitle = "下拉刷新重新扫描课程。签到活动出现后会显示在这里。",
                                )
                            }
                        } else {
                            item(key = "section") {
                                Text(
                                    "进行中的签到",
                                    style = MaterialTheme.typography.titleMedium,
                                    modifier = Modifier.padding(top = 4.dp, bottom = 2.dp),
                                )
                            }
                            items(ui.items, key = { it.key }) { item ->
                                CheckinCard(
                                    item = item,
                                    busy = item.key in ui.busyKeys,
                                    hasLocation = ui.location != null,
                                    onClick = { vm.answer(item) },
                                    onConfirmLocation = { confirmItem = item },
                                    onOpenMap = onOpenMap,
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    confirmItem?.let { item ->
        val location = ui.location
        AlertDialog(
            onDismissRequest = { confirmItem = null },
            title = { Text("确认位置签到") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("${item.courseName} · ${if (item.activity.name.isBlank()) "位置签到" else item.activity.name}")
                    if (location != null) {
                        Text(location.address, style = MaterialTheme.typography.bodyMedium)
                        Text(
                            formatCoordinates(location),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    } else {
                        Text("尚未保存签到位置。")
                    }
                }
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmItem = null
                        vm.answer(item)
                    },
                    enabled = location != null && item.key !in ui.busyKeys,
                ) { Text("签到") }
            },
            dismissButton = {
                TextButton(onClick = { confirmItem = null }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun LocationCard(location: CheckinLocation?, onOpenMap: () -> Unit) {
    Surface(
        shape = MaterialTheme.shapes.large,
        color = if (location != null) MaterialTheme.colorScheme.surfaceContainerHigh else MaterialTheme.colorScheme.surfaceContainerLow,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            modifier = Modifier.padding(16.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Surface(shape = CircleShape, color = MaterialTheme.colorScheme.primaryContainer) {
                Box(modifier = Modifier.padding(11.dp), contentAlignment = Alignment.Center) {
                    Icon(
                        Icons.Rounded.LocationOn,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.onPrimaryContainer,
                    )
                }
            }
            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    if (location != null) "签到位置" else "尚未设置签到位置",
                    style = MaterialTheme.typography.titleSmall,
                )
                if (location != null) {
                    Text(
                        location.address,
                        style = MaterialTheme.typography.bodyMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        "${formatCoordinates(location)} · 更新 ${Formats.time(location.updatedAt)}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    Text(
                        "位置签到前先在地图上选点并保存地址。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            TextButton(onClick = onOpenMap) { Text(if (location != null) "修改" else "设置") }
        }
    }
}

@Composable
private fun CheckinCard(
    item: CheckinItemUi,
    busy: Boolean,
    hasLocation: Boolean,
    onClick: () -> Unit,
    onConfirmLocation: () -> Unit,
    onOpenMap: () -> Unit,
) {
    val kind = item.activity.kind
    val label = kindLabel(kind)
    val icon = kindIcon(kind)
    val activityName = item.activity.name.ifBlank { label }
    Surface(
        shape = MaterialTheme.shapes.extraLarge,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(18.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Surface(shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.secondaryContainer) {
                    Box(modifier = Modifier.padding(12.dp), contentAlignment = Alignment.Center) {
                        Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onSecondaryContainer)
                    }
                }
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        item.courseName,
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    val meta = listOfNotNull(
                        item.teacher.takeIf { it.isNotBlank() },
                        label,
                    ).joinToString(" · ")
                    Text(meta, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text(activityName, style = MaterialTheme.typography.bodyMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
                }
            }
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(
                    Icons.Rounded.Schedule,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(
                    item.activity.endTime?.let { "截止 ${Formats.time(it)}" } ?: "以平台截止时间为准",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.weight(1f),
                )
                when (kind) {
                    "click" -> FilledTonalButton(onClick = onClick, enabled = !busy) {
                        if (busy) {
                            LoadingIndicator(modifier = Modifier.size(16.dp))
                        } else {
                            Text("签到")
                        }
                    }
                    "location" -> when {
                        hasLocation -> Button(onClick = onConfirmLocation, enabled = !busy) {
                            if (busy) LoadingIndicator(modifier = Modifier.size(16.dp)) else Text("确认签到")
                        }
                        else -> OutlinedButton(onClick = onOpenMap) { Text("设置位置") }
                    }
                    else -> StatusPill(
                        text = "需要手机接力",
                        containerColor = MaterialTheme.colorScheme.tertiaryContainer,
                        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
                    )
                }
            }
            if (kind != "click" && kind != "location") {
                Text(
                    "$label 需要手机相机、传感器或现场信息，当前版本只支持点击与位置签到。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

private fun kindLabel(kind: String): String = when (kind) {
    "click" -> "点击签到"
    "location" -> "位置签到"
    "qr_code" -> "二维码签到"
    "gesture" -> "手势签到"
    "password" -> "签到码签到"
    "photo" -> "拍照签到"
    "face" -> "人脸识别签到"
    else -> "其他签到"
}

private fun kindIcon(kind: String): ImageVector = when (kind) {
    "click" -> Icons.Rounded.CheckCircle
    "location" -> Icons.Rounded.LocationOn
    "qr_code" -> Icons.Rounded.QrCode
    "gesture" -> Icons.Rounded.Gesture
    "password" -> Icons.Rounded.Password
    else -> Icons.AutoMirrored.Rounded.HelpOutline
}

private fun formatCoordinates(location: CheckinLocation): String =
    String.format(Locale.US, "%.5f, %.5f", location.latitude, location.longitude)
