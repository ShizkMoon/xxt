//! 签到页状态与动作：扫描课程、读取活动与位置、提交点击/位置签到。

package com.shizkmoon.xxt.ui.checkin

import androidx.compose.runtime.Immutable
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.shizkmoon.xxt.data.AppStore
import com.shizkmoon.xxt.data.CheckinActivity
import com.shizkmoon.xxt.data.CheckinFetch
import com.shizkmoon.xxt.data.CheckinLocation
import com.shizkmoon.xxt.data.XxtRepository
import com.shizkmoon.xxt.data.toUserMessage
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

@Immutable
data class CheckinItemUi(
    val courseId: String,
    val classId: String,
    val courseName: String,
    val teacher: String,
    val activity: CheckinActivity,
) {
    val key: String = "$courseId|$classId|${activity.activeId}"
}

@Immutable
data class CheckinIssue(val courseName: String?, val message: String)

@Immutable
data class CheckinUiState(
    val loading: Boolean = true,
    val refreshing: Boolean = false,
    val loadedOnce: Boolean = false,
    val items: List<CheckinItemUi> = emptyList(),
    val issues: List<CheckinIssue> = emptyList(),
    val location: CheckinLocation? = null,
    val busyKeys: Set<String> = emptySet(),
    val message: String? = null,
    val error: String? = null,
)

private data class CheckinSnapshot(
    val items: List<CheckinItemUi>,
    val issues: List<CheckinIssue>,
    val location: CheckinLocation?,
)

class CheckinViewModel(
    private val store: AppStore,
    private val repository: XxtRepository,
) : ViewModel() {
    private val _ui = MutableStateFlow(CheckinUiState())
    val ui: StateFlow<CheckinUiState> = _ui.asStateFlow()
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
        val profileId = store.state.value.profileId
        if (profileId == null) {
            _ui.update { it.copy(loading = false, refreshing = false, loadedOnce = true, error = "尚未选择账号。") }
            return
        }
        val hadLoaded = _ui.value.loadedOnce
        _ui.update {
            it.copy(
                loading = !hadLoaded,
                refreshing = hadLoaded && userInitiated,
                error = if (!hadLoaded || userInitiated) null else it.error,
            )
        }
        try {
            val snapshot = scan()
            _ui.update {
                it.copy(
                    loading = false,
                    refreshing = false,
                    loadedOnce = true,
                    items = snapshot.items,
                    issues = snapshot.issues,
                    location = snapshot.location,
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

    private suspend fun scan(): CheckinSnapshot = coroutineScope {
        val locationDeferred = async { runCatching { repository.getLocation() } }
        val courses = repository.courseListAll()
        val locationResult = locationDeferred.await()
        val issues = mutableListOf<CheckinIssue>()
        locationResult.exceptionOrNull()?.let { failure ->
            if (failure !is CancellationException) {
                issues += CheckinIssue(null, "读取已保存位置失败：${failure.toUserMessage()}")
            }
        }
        val activeCourses = courses.filter { it.active && !it.clazzid.isNullOrBlank() }
        val skipped = courses.count { it.active && it.clazzid.isNullOrBlank() }
        if (skipped > 0) issues += CheckinIssue(null, "有 $skipped 门课程缺少班号，已跳过。")
        val fetched = activeCourses.map { course ->
            async {
                course to runCatching { repository.checkinList(course.courseid, course.clazzid!!) }
            }
        }.awaitAll()
        val items = mutableListOf<CheckinItemUi>()
        for ((course, result) in fetched) {
            val failure = result.exceptionOrNull()
            if (failure != null) {
                if (failure !is CancellationException) {
                    issues += CheckinIssue(course.name, "读取签到失败：${failure.toUserMessage()}")
                }
                continue
            }
            when (val fetch = result.getOrThrow()) {
                is CheckinFetch.Items -> fetch.list.items.forEach { activity ->
                    items += CheckinItemUi(
                        courseId = course.courseid,
                        classId = course.clazzid!!,
                        courseName = course.name,
                        teacher = course.teacher,
                        activity = activity,
                    )
                }
                is CheckinFetch.Challenge -> issues += CheckinIssue(
                    course.name,
                    "签到列表需要平台验证，暂不能自动读取。",
                )
            }
        }
        items.sortWith(
            compareBy<CheckinItemUi>(
                { it.activity.endTime ?: Long.MAX_VALUE },
                { it.courseName },
                { it.activity.name },
            ),
        )
        CheckinSnapshot(items, issues, locationResult.getOrNull())
    }

    fun answer(item: CheckinItemUi) {
        if (item.key in _ui.value.busyKeys) return
        viewModelScope.launch {
            _ui.update { it.copy(busyKeys = it.busyKeys + item.key, message = null) }
            try {
                val result = repository.checkinAnswer(item.courseId, item.classId, item.activity.activeId)
                val notice = if (result.status == "already_signed") {
                    "「${item.courseName}」已经签到过了。"
                } else {
                    "「${item.courseName}」签到成功。"
                }
                _ui.update { state ->
                    state.copy(
                        busyKeys = state.busyKeys - item.key,
                        items = state.items.filterNot { it.key == item.key },
                        message = notice,
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                _ui.update { state ->
                    state.copy(busyKeys = state.busyKeys - item.key, message = e.toUserMessage())
                }
            }
        }
    }

    fun dismissMessage() {
        _ui.update { it.copy(message = null) }
    }
}
