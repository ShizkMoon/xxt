//! 首次配对：校验服务器地址、manifest 与可用账号，并把密钥写入 Keystore 加密存储。

package com.shizkmoon.xxt.ui.pairing

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.shizkmoon.xxt.data.ApiException
import com.shizkmoon.xxt.data.AppStore
import com.shizkmoon.xxt.data.XxtApi
import com.shizkmoon.xxt.data.toUserMessage
import com.shizkmoon.xxt.util.ServerUrl
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import okhttp3.OkHttpClient

data class PairingUiState(
    val busy: Boolean = false,
    val error: String? = null,
)

class PairingViewModel(
    private val store: AppStore,
    private val okHttp: OkHttpClient,
) : ViewModel() {
    private val _ui = MutableStateFlow(PairingUiState())
    val ui: StateFlow<PairingUiState> = _ui.asStateFlow()

    fun connect(rawUrl: String, rawKey: String) {
        if (_ui.value.busy) return
        val key = rawKey.trim()
        if (key.isEmpty()) {
            _ui.update { it.copy(error = "请输入 API 密钥。") }
            return
        }
        val url = try {
            ServerUrl.normalize(rawUrl)
        } catch (e: IllegalArgumentException) {
            _ui.update { it.copy(error = e.message ?: "服务器地址无效。") }
            return
        }
        _ui.value = PairingUiState(busy = true)
        viewModelScope.launch {
            try {
                val api = XxtApi(url, key, okHttp)
                val manifest = api.manifest()
                val required = REQUIRED_COMMANDS.filterNot { it in manifest.commandIds }
                if (required.isNotEmpty()) {
                    throw ApiException("Unsupported", "服务端缺少手机端所需命令：${required.joinToString("、")}")
                }
                val status = api.accountStatus(probe = false, profileId = null)
                if (status.profiles.isEmpty()) {
                    throw ApiException("ProfileRequired", "服务器还没有学习通账号，请先在服务端登录账号。")
                }
                val saved = store.state.value.profileId
                val preferred = listOfNotNull(
                    status.selectedProfile?.takeIf { id -> status.profiles.any { it.profileId == id } },
                    saved?.takeIf { id -> status.profiles.any { it.profileId == id } },
                )
                val ordered = (preferred + status.profiles.map { it.profileId }).distinct()
                val chosen = ordered.firstOrNull { id -> api.probeProfile(id) }
                    ?: throw ApiException("Forbidden", "该密钥没有可用账号的读取权限，请检查密钥作用域或绑定账号。")
                store.saveConnection(ServerUrl.display(url), key, chosen)
                _ui.value = PairingUiState()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                _ui.value = PairingUiState(busy = false, error = e.toUserMessage())
            }
        }
    }

    fun dismissError() {
        _ui.update { it.copy(error = null) }
    }

    private companion object {
        val REQUIRED_COMMANDS = listOf(
            "account.status",
            "course.list",
            "checkin.list",
            "checkin.answer",
            "checkin.location",
            "run.status",
            "run.resume",
            "study.start",
            "study.pause",
            "captcha.pending",
            "captcha.answer",
            "events.wait",
        )
    }
}
