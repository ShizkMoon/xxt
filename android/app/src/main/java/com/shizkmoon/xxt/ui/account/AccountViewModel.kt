//! 账户页状态与动作：账号列表、选中账号、登录态探测。

package com.shizkmoon.xxt.ui.account

import androidx.compose.runtime.Immutable
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.shizkmoon.xxt.data.AccountProfileStatus
import com.shizkmoon.xxt.data.AppStore
import com.shizkmoon.xxt.data.XxtRepository
import com.shizkmoon.xxt.data.toUserMessage
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

@Immutable
data class AccountUiState(
    val loading: Boolean = true,
    val refreshing: Boolean = false,
    val probing: Boolean = false,
    val loadedOnce: Boolean = false,
    val profiles: List<AccountProfileStatus> = emptyList(),
    val message: String? = null,
    val error: String? = null,
)

class AccountViewModel(
    private val store: AppStore,
    private val repository: XxtRepository,
) : ViewModel() {
    private val _ui = MutableStateFlow(AccountUiState())
    val ui: StateFlow<AccountUiState> = _ui.asStateFlow()
    private var refreshJob: Job? = null

    fun refresh(userInitiated: Boolean = false) {
        if (refreshJob?.isActive == true) return
        refreshJob = viewModelScope.launch { runRefresh(userInitiated) }
    }

    fun retry() {
        _ui.update { it.copy(loadedOnce = false, error = null, loading = true) }
        refresh()
    }

    private suspend fun runRefresh(userInitiated: Boolean) {
        val hadLoaded = _ui.value.loadedOnce
        _ui.update {
            it.copy(
                loading = !hadLoaded,
                refreshing = hadLoaded && userInitiated,
                error = if (!hadLoaded || userInitiated) null else it.error,
            )
        }
        try {
            val status = repository.accountStatus(probe = false)
            val current = store.state.value.profileId
            val valid = status.profiles.firstOrNull { it.profileId == current }?.profileId
                ?: status.profiles.firstOrNull()?.profileId
            if (valid != null && valid != current) store.setProfile(valid)
            _ui.update {
                it.copy(
                    loading = false,
                    refreshing = false,
                    loadedOnce = true,
                    profiles = status.profiles,
                    error = null,
                )
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Throwable) {
            _ui.update {
                it.copy(
                    loading = false,
                    refreshing = false,
                    loadedOnce = true,
                    error = if (!hadLoaded) e.toUserMessage() else it.error,
                    message = if (hadLoaded) e.toUserMessage() else it.message,
                )
            }
        }
    }

    fun probe() {
        if (_ui.value.probing || _ui.value.profiles.isEmpty()) return
        viewModelScope.launch {
            _ui.update { it.copy(probing = true, message = null) }
            try {
                val status = repository.accountStatus(probe = true)
                _ui.update {
                    it.copy(
                        probing = false,
                        profiles = status.profiles,
                        message = "登录态探测完成。",
                    )
                }
            } catch (e: CancellationException) {
                _ui.update { it.copy(probing = false) }
                throw e
            } catch (e: Throwable) {
                _ui.update { it.copy(probing = false, message = e.toUserMessage()) }
            }
        }
    }

    fun selectProfile(profile: AccountProfileStatus) {
        if (store.state.value.profileId == profile.profileId) return
        store.setProfile(profile.profileId)
        _ui.update { it.copy(message = "已切换到「${profile.name}」。") }
    }

    fun dismissMessage() {
        _ui.update { it.copy(message = null) }
    }
}
