//! 应用外壳：主题切换、配对入口与底部导航的 Navigation 3 路由。

package com.shizkmoon.xxt.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.Assignment
import androidx.compose.material.icons.rounded.AccountCircle
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.ShortNavigationBar
import androidx.compose.material3.ShortNavigationBarItem
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.navigation3.runtime.NavKey
import androidx.navigation3.runtime.entryProvider
import androidx.navigation3.runtime.rememberNavBackStack
import androidx.navigation3.ui.NavDisplay
import com.shizkmoon.xxt.AppContainer
import com.shizkmoon.xxt.data.AppState
import com.shizkmoon.xxt.data.ThemeMode
import com.shizkmoon.xxt.ui.account.AccountScreen
import com.shizkmoon.xxt.ui.checkin.CheckinScreen
import com.shizkmoon.xxt.ui.checkin.MapPickerScreen
import com.shizkmoon.xxt.ui.pairing.PairingScreen
import com.shizkmoon.xxt.ui.tasks.TasksScreen
import com.shizkmoon.xxt.ui.theme.XxtTheme
import kotlinx.serialization.Serializable

@Serializable
sealed interface AppRoute : NavKey

@Serializable
data object CheckinRoute : AppRoute

@Serializable
data object TasksRoute : AppRoute

@Serializable
data object AccountRoute : AppRoute

@Serializable
data object MapRoute : AppRoute

@Composable
fun XxtApp(container: AppContainer, onExit: () -> Unit) {
    val state by container.store.state.collectAsStateWithLifecycle()
    val darkTheme = when (state.themeMode) {
        ThemeMode.SYSTEM -> isSystemInDarkTheme()
        ThemeMode.LIGHT -> false
        ThemeMode.DARK -> true
    }
    XxtTheme(darkTheme = darkTheme, dynamicColor = state.dynamicColor) {
        if (state.connection == null || state.profileId == null) {
            PairingScreen(container)
        } else {
            MainShell(container, state, onExit)
        }
    }
}

@Composable
private fun MainShell(container: AppContainer, appState: AppState, onExit: () -> Unit) {
    val backStack = rememberNavBackStack(CheckinRoute)
    val current = backStack.lastOrNull() ?: CheckinRoute
    val isTab = current == CheckinRoute || current == TasksRoute || current == AccountRoute

    fun switchTab(route: AppRoute) {
        if (backStack.lastOrNull() == route) return
        backStack.clear()
        backStack.add(route)
    }

    fun navigateBack() {
        when {
            backStack.size > 1 -> backStack.removeAt(backStack.lastIndex)
            current != CheckinRoute -> switchTab(CheckinRoute)
            else -> onExit()
        }
    }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        bottomBar = {
            if (isTab) {
                ShortNavigationBar {
                    ShortNavigationBarItem(
                        selected = current == CheckinRoute,
                        onClick = { switchTab(CheckinRoute) },
                        icon = { Icon(Icons.Rounded.CheckCircle, contentDescription = null) },
                        label = { Text("签到") },
                    )
                    ShortNavigationBarItem(
                        selected = current == TasksRoute,
                        onClick = { switchTab(TasksRoute) },
                        icon = { Icon(Icons.AutoMirrored.Rounded.Assignment, contentDescription = null) },
                        label = { Text("任务") },
                    )
                    ShortNavigationBarItem(
                        selected = current == AccountRoute,
                        onClick = { switchTab(AccountRoute) },
                        icon = { Icon(Icons.Rounded.AccountCircle, contentDescription = null) },
                        label = { Text("账户") },
                    )
                }
            }
        },
    ) { padding ->
        NavDisplay(
            backStack = backStack,
            onBack = { navigateBack() },
            modifier = Modifier.fillMaxSize().padding(padding),
            entryProvider = entryProvider {
                entry<CheckinRoute> {
                    CheckinScreen(container = container, onOpenMap = { backStack.add(MapRoute) })
                }
                entry<TasksRoute> {
                    TasksScreen(container)
                }
                entry<AccountRoute> {
                    AccountScreen(container)
                }
                entry<MapRoute> {
                    MapPickerScreen(
                        container = container,
                        onDone = { if (backStack.size > 1) backStack.removeAt(backStack.lastIndex) },
                    )
                }
            },
        )
    }
}
