//! 账户页：账号列表、登录态探测、主题外观与服务器连接管理。

package com.shizkmoon.xxt.ui.account

import android.os.Build
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AccountCircle
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.shizkmoon.xxt.AppContainer
import com.shizkmoon.xxt.BuildConfig
import com.shizkmoon.xxt.data.AccountProfileStatus
import com.shizkmoon.xxt.data.ThemeMode
import com.shizkmoon.xxt.ui.components.EmptyState
import com.shizkmoon.xxt.ui.components.ErrorState
import com.shizkmoon.xxt.ui.components.LoadingState
import com.shizkmoon.xxt.ui.components.NoticeCard
import com.shizkmoon.xxt.ui.components.ScreenHeader
import com.shizkmoon.xxt.ui.components.SimpleViewModelFactory
import com.shizkmoon.xxt.ui.components.StatusPill
import com.shizkmoon.xxt.util.Formats

@Composable
fun AccountScreen(container: AppContainer) {
    val vm: AccountViewModel = viewModel(
        factory = SimpleViewModelFactory { AccountViewModel(container.store, container.repository) },
    )
    val ui by vm.ui.collectAsStateWithLifecycle()
    val appState by container.store.state.collectAsStateWithLifecycle()
    var confirmLogout by rememberSaveable { mutableStateOf(false) }

    LaunchedEffect(appState.profileId) { vm.refresh() }

    Column(modifier = Modifier.fillMaxSize()) {
        ScreenHeader(
            title = "账户",
            subtitle = "账号、登录态与外观",
            modifier = Modifier.padding(horizontal = 20.dp),
            trailing = {
                FilledTonalIconButton(onClick = { vm.refresh(userInitiated = true) }) {
                    Icon(Icons.Rounded.Refresh, contentDescription = "刷新账户")
                }
            },
        )
        Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
            when {
                ui.loading -> LoadingState("正在读取账号状态…", Modifier.align(Alignment.Center))
                ui.error != null && ui.profiles.isEmpty() -> ErrorState(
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
                        item(key = "actions") {
                            Row(horizontalArrangement = Arrangement.spacedBy(10.dp), modifier = Modifier.fillMaxWidth()) {
                                OutlinedButton(
                                    onClick = { vm.refresh(userInitiated = true) },
                                    enabled = !ui.refreshing && !ui.probing,
                                    modifier = Modifier.weight(1f),
                                ) { Text("刷新状态") }
                                FilledTonalButton(
                                    onClick = vm::probe,
                                    enabled = !ui.probing && ui.profiles.isNotEmpty(),
                                    modifier = Modifier.weight(1f),
                                ) {
                                    if (ui.probing) {
                                        LoadingIndicator(modifier = Modifier.size(16.dp))
                                        Spacer(Modifier.width(8.dp))
                                        Text("探测中…")
                                    } else {
                                        Text("探测登录态")
                                    }
                                }
                            }
                        }
                        item(key = "accounts-title") {
                            Text("账号", style = MaterialTheme.typography.titleMedium)
                        }
                        if (ui.profiles.isEmpty()) {
                            item(key = "profiles-empty") {
                                EmptyState(
                                    icon = Icons.Rounded.AccountCircle,
                                    title = "还没有账号",
                                    subtitle = "请先在服务端创建并登录学习通账号，再回到这里刷新。",
                                )
                            }
                        } else {
                            items(ui.profiles, key = { "profile-${it.profileId}" }) { profile ->
                                ProfileCard(
                                    profile = profile,
                                    selected = profile.profileId == appState.profileId,
                                    onSelect = { vm.selectProfile(profile) },
                                )
                            }
                        }
                        item(key = "appearance") {
                            AppearanceCard(
                                mode = appState.themeMode,
                                dynamicColor = appState.dynamicColor,
                                onMode = container.store::setThemeMode,
                                onDynamic = container.store::setDynamicColor,
                            )
                        }
                        item(key = "server") {
                            ServerCard(
                                url = appState.connection?.serverUrl.orEmpty(),
                                onLogout = { confirmLogout = true },
                            )
                        }
                        item(key = "footnote") {
                            Text(
                                "API 密钥保存在 Android Keystore 加密存储中；应用不保存学习通密码。",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
            }
        }
    }

    if (confirmLogout) {
        AlertDialog(
            onDismissRequest = { confirmLogout = false },
            title = { Text("退出并更换服务器") },
            text = { Text("将清除本机保存的服务器地址与 API 密钥，之后需要重新配对。") },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmLogout = false
                        container.store.clearConnection()
                    },
                ) { Text("退出", color = MaterialTheme.colorScheme.error) }
            },
            dismissButton = {
                TextButton(onClick = { confirmLogout = false }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun ProfileCard(profile: AccountProfileStatus, selected: Boolean, onSelect: () -> Unit) {
    Surface(
        shape = MaterialTheme.shapes.large,
        color = if (selected) MaterialTheme.colorScheme.primaryContainer else MaterialTheme.colorScheme.surfaceContainerLow,
        contentColor = if (selected) MaterialTheme.colorScheme.onPrimaryContainer else MaterialTheme.colorScheme.onSurface,
        modifier = Modifier.fillMaxWidth().selectable(
            selected = selected,
            onClick = onSelect,
            role = Role.RadioButton,
        ),
    ) {
        Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Surface(
                    shape = CircleShape,
                    color = if (selected) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.secondaryContainer,
                ) {
                    Box(modifier = Modifier.size(44.dp), contentAlignment = Alignment.Center) {
                        Text(
                            profile.name.firstOrNull()?.toString() ?: "?",
                            style = MaterialTheme.typography.titleMedium,
                            color = if (selected) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSecondaryContainer,
                        )
                    }
                }
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(profile.name.ifBlank { "未命名账号" }, style = MaterialTheme.typography.titleMedium)
                    val sub = listOfNotNull(
                        profile.phoneMasked.takeIf { it.isNotBlank() },
                        "ID ${profile.profileId}",
                    ).joinToString(" · ")
                    Text(sub, style = MaterialTheme.typography.bodySmall)
                }
                if (selected) {
                    Icon(Icons.Rounded.CheckCircle, contentDescription = "当前账号")
                }
            }
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                StatusPill(
                    text = if (profile.sessionPresent) "会话有效" else "需要登录",
                    containerColor = if (profile.sessionPresent) {
                        MaterialTheme.colorScheme.tertiaryContainer
                    } else {
                        MaterialTheme.colorScheme.errorContainer
                    },
                    contentColor = if (profile.sessionPresent) {
                        MaterialTheme.colorScheme.onTertiaryContainer
                    } else {
                        MaterialTheme.colorScheme.onErrorContainer
                    },
                )
                profile.probe?.let { probe ->
                    StatusPill(
                        text = if (probe.loggedIn) "探测在线" else "探测离线",
                        containerColor = if (probe.loggedIn) {
                            MaterialTheme.colorScheme.secondaryContainer
                        } else {
                            MaterialTheme.colorScheme.surfaceContainerHighest
                        },
                        contentColor = if (probe.loggedIn) {
                            MaterialTheme.colorScheme.onSecondaryContainer
                        } else {
                            MaterialTheme.colorScheme.onSurfaceVariant
                        },
                    )
                }
                if (profile.activeRuns.isNotEmpty()) {
                    StatusPill(text = "${profile.activeRuns.size} 个任务")
                }
            }
            val ids = listOfNotNull(
                profile.uid.takeIf { it.isNotBlank() }?.let { "UID $it" },
                profile.fid.takeIf { it.isNotBlank() }?.let { "FID $it" },
                profile.lastLoginAt?.let { "上次登录 ${Formats.time(it)}" },
            )
            if (ids.isNotEmpty()) {
                Text(
                    ids.joinToString(" · "),
                    style = MaterialTheme.typography.bodySmall,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            profile.gates.forEach { gate ->
                val label = listOfNotNull(
                    gate.scope.takeIf { it.isNotBlank() },
                    gate.gateClass.takeIf { it.isNotBlank() },
                ).joinToString("/")
                Text(
                    "风控 $label：已触发 ${gate.strikes} 次，下次 ${Formats.time(gate.nextAtMs)}",
                    style = MaterialTheme.typography.bodySmall,
                    color = if (selected) MaterialTheme.colorScheme.onPrimaryContainer else MaterialTheme.colorScheme.error,
                )
            }
            profile.activeRuns.takeIf { it.isNotEmpty() }?.let { runs ->
                Text(
                    runs.joinToString(" · ") { run ->
                        "${run.kind.ifBlank { "任务" }} ${run.state.ifBlank { "未知" }}"
                    }.take(200),
                    style = MaterialTheme.typography.bodySmall,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

@Composable
private fun AppearanceCard(
    mode: ThemeMode,
    dynamicColor: Boolean,
    onMode: (ThemeMode) -> Unit,
    onDynamic: (Boolean) -> Unit,
) {
    Surface(
        shape = MaterialTheme.shapes.large,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("外观", style = MaterialTheme.typography.titleMedium)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                ThemeMode.entries.forEach { candidate ->
                    FilterChip(
                        selected = mode == candidate,
                        onClick = { onMode(candidate) },
                        label = { Text(themeModeLabel(candidate)) },
                    )
                }
            }
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("动态取色", style = MaterialTheme.typography.bodyLarge)
                    Text(
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                            "跟随系统壁纸配色。关闭后使用内置绿色主题。"
                        } else {
                            "需要 Android 12 及以上系统；当前使用内置绿色主题。"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Switch(
                    checked = dynamicColor && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S,
                    onCheckedChange = onDynamic,
                    enabled = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S,
                )
            }
        }
    }
}

@Composable
private fun ServerCard(url: String, onLogout: () -> Unit) {
    Surface(
        shape = MaterialTheme.shapes.large,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text("服务器", style = MaterialTheme.typography.titleMedium)
            Text(url.ifBlank { "未连接" }, style = MaterialTheme.typography.bodyMedium)
            Text(
                "xxt 安卓客户端 ${BuildConfig.VERSION_NAME}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            OutlinedButton(onClick = onLogout, modifier = Modifier.fillMaxWidth()) {
                Text("退出并更换服务器")
            }
        }
    }
}

private fun themeModeLabel(mode: ThemeMode): String = when (mode) {
    ThemeMode.SYSTEM -> "跟随系统"
    ThemeMode.LIGHT -> "浅色"
    ThemeMode.DARK -> "深色"
}
