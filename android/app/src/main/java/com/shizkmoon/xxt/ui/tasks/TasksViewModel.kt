//! 任务页状态与动作：任务/验证列表、事件长轮询、派发刷课、暂停/继续与验证提交。

package com.shizkmoon.xxt.ui.tasks

import androidx.compose.runtime.Immutable
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.shizkmoon.xxt.data.AnswerInput
import com.shizkmoon.xxt.data.ApiException
import com.shizkmoon.xxt.data.AppStore
import com.shizkmoon.xxt.data.ChallengePending
import com.shizkmoon.xxt.data.CourseRow
import com.shizkmoon.xxt.data.RunJob
import com.shizkmoon.xxt.data.StudyOutcome
import com.shizkmoon.xxt.data.XxtJson
import com.shizkmoon.xxt.data.XxtRepository
import com.shizkmoon.xxt.data.toUserMessage
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

@Immutable
data class TasksUiState(
    val loading: Boolean = true,
    val refreshing: Boolean = false,
    val loadedOnce: Boolean = false,
    val jobs: List<RunJob> = emptyList(),
    val challenges: List<ChallengePending> = emptyList(),
    val courses: List<CourseRow> = emptyList(),
    val busyRuns: Set<String> = emptySet(),
    val busyCourses: Set<String> = emptySet(),
    val busyChallenges: Set<String> = emptySet(),
    val challengesError: String? = null,
    val coursesError: String? = null,
    val message: String? = null,
    val error: String? = null,
)

data class ChallengeSubmitResult(val success: Boolean, val message: String)

private data class TaskSnapshot(
    val jobs: List<RunJob>,
    val challenges: List<ChallengePending>,
    val courses: List<CourseRow>,
    val challengesError: String?,
    val coursesError: String?,
)

class TasksViewModel(
    private val store: AppStore,
    private val repository: XxtRepository,
) : ViewModel() {
    private val _ui = MutableStateFlow(TasksUiState())
    val ui: StateFlow<TasksUiState> = _ui.asStateFlow()
    private var refreshJob: Job? = null
    private var watchJob: Job? = null
    private var cursor: Long? = null

    fun refresh(userInitiated: Boolean = false) {
        if (refreshJob?.isActive == true) return
        refreshJob = viewModelScope.launch { runRefresh(userInitiated, quiet = false) }
    }

    fun retry() {
        _ui.update { it.copy(loadedOnce = false, error = null, loading = true) }
        refresh()
    }

    private fun refreshQuietly() {
        if (!_ui.value.loadedOnce) return
        if (refreshJob?.isActive == true) return
        refreshJob = viewModelScope.launch { runRefresh(userInitiated = false, quiet = true) }
    }

    private suspend fun runRefresh(userInitiated: Boolean, quiet: Boolean) {
        val profileId = store.state.value.profileId
        if (profileId == null) {
            _ui.update { it.copy(loading = false, refreshing = false, loadedOnce = true, error = "尚未选择账号。") }
            return
        }
        val hadLoaded = _ui.value.loadedOnce
        if (!quiet) {
            _ui.update {
                it.copy(
                    loading = !hadLoaded,
                    refreshing = hadLoaded && userInitiated,
                    error = if (!hadLoaded || userInitiated) null else it.error,
                )
            }
        }
        try {
            val snapshot = scan()
            _ui.update {
                it.copy(
                    loading = false,
                    refreshing = false,
                    loadedOnce = true,
                    jobs = snapshot.jobs,
                    challenges = snapshot.challenges,
                    courses = snapshot.courses,
                    challengesError = snapshot.challengesError,
                    coursesError = snapshot.coursesError,
                    error = null,
                )
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Throwable) {
            if (!quiet) {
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
    }

    private suspend fun scan(): TaskSnapshot = coroutineScope {
        val runsDeferred = async { repository.listRuns() }
        val challengesDeferred = async { runCatching { repository.captchaPending() } }
        val coursesDeferred = async { runCatching { repository.courseListAll() } }
        val runs = runsDeferred.await()
        val challengesResult = challengesDeferred.await()
        val coursesResult = coursesDeferred.await()
        val jobs = runs.sortedWith(
            compareBy<RunJob> { if (it.state == "running" || it.state == "waiting") 0 else 1 }
                .thenByDescending { it.updatedAt ?: 0L },
        )
        val courses = coursesResult.getOrDefault(emptyList())
            .filter { it.active && !it.clazzid.isNullOrBlank() }
        TaskSnapshot(
            jobs = jobs,
            challenges = challengesResult.getOrDefault(emptyList()),
            courses = courses,
            challengesError = challengesResult.exceptionOrNull()?.toUserMessage(),
            coursesError = coursesResult.exceptionOrNull()?.toUserMessage(),
        )
    }

    fun startWatching() {
        if (watchJob?.isActive == true) return
        watchJob = viewModelScope.launch {
            while (isActive) {
                try {
                    val page = repository.eventsWait(cursor, waitSeconds = 20)
                    cursor = page.nextCursor
                    if (page.events.isNotEmpty()) refreshQuietly()
                } catch (e: CancellationException) {
                    throw e
                } catch (e: ApiException) {
                    when (e.code) {
                        "EventsTruncated" -> {
                            cursor = null
                            refreshQuietly()
                        }
                        "Auth", "Forbidden", "ProfileRequired" -> delay(30_000)
                        else -> delay(5_000)
                    }
                } catch (e: Throwable) {
                    delay(5_000)
                }
            }
        }
    }

    fun stopWatching() {
        watchJob?.cancel()
        watchJob = null
    }

    fun startStudy(course: CourseRow) {
        val classId = course.clazzid ?: return
        if (course.courseid in _ui.value.busyCourses) return
        viewModelScope.launch {
            _ui.update {
                it.copy(busyCourses = it.busyCourses + course.courseid, message = null)
            }
            try {
                val outcome = repository.startStudy(course.courseid, classId)
                val notice = when (outcome) {
                    is StudyOutcome.Job -> "已派发任务：${outcome.job.kind}（${outcome.job.state}）。"
                    is StudyOutcome.Challenge -> "派发时遇到平台验证（${outcome.challenge.kind}），请处理验证。"
                    is StudyOutcome.Other -> if (outcome.schemaVersion == "xxt.question-set/v1") {
                        "该课程需要答题，手机端暂不处理答题。"
                    } else {
                        "服务端已响应（${outcome.schemaVersion.ifBlank { "未知格式" }}）。"
                    }
                }
                _ui.update {
                    it.copy(busyCourses = it.busyCourses - course.courseid, message = notice)
                }
                refreshQuietly()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                _ui.update {
                    it.copy(busyCourses = it.busyCourses - course.courseid, message = e.toUserMessage())
                }
            }
        }
    }

    fun pauseRun(runId: String) {
        runAction(runId) {
            repository.pauseStudy(runId)
            "已请求暂停任务。"
        }
    }

    fun resumeRun(runId: String) {
        runAction(runId) {
            repository.resumeRun(runId)
            "已请求继续任务。"
        }
    }

    private fun runAction(runId: String, action: suspend () -> String) {
        if (runId in _ui.value.busyRuns) return
        viewModelScope.launch {
            _ui.update { it.copy(busyRuns = it.busyRuns + runId, message = null) }
            try {
                val notice = action()
                _ui.update { it.copy(busyRuns = it.busyRuns - runId, message = notice) }
                refreshQuietly()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                _ui.update { it.copy(busyRuns = it.busyRuns - runId, message = e.toUserMessage()) }
            }
        }
    }

    suspend fun submitChallenge(challengeId: String, rawAnswer: String): ChallengeSubmitResult {
        if (challengeId in _ui.value.busyChallenges) {
            return ChallengeSubmitResult(false, "正在提交，请稍候。")
        }
        val answer = AnswerInput.parse(rawAnswer, XxtJson)
            ?: return ChallengeSubmitResult(false, "请输入答案。")
        _ui.update { it.copy(busyChallenges = it.busyChallenges + challengeId, message = null) }
        return try {
            val result = repository.captchaAnswer(challengeId, answer)
            val notice = when (result.state) {
                "consumed" -> "验证已通过。"
                "failed" -> "验证未通过，请重试。"
                "expired" -> "验证已过期。"
                else -> "答案已提交，等待服务端确认（${result.state.ifBlank { "未知状态" }}）。"
            }
            _ui.update { it.copy(busyChallenges = it.busyChallenges - challengeId, message = notice) }
            refreshQuietly()
            ChallengeSubmitResult(result.state == "consumed", notice)
        } catch (e: CancellationException) {
            _ui.update { it.copy(busyChallenges = it.busyChallenges - challengeId) }
            throw e
        } catch (e: Throwable) {
            val notice = e.toUserMessage()
            _ui.update { it.copy(busyChallenges = it.busyChallenges - challengeId, message = notice) }
            refreshQuietly()
            ChallengeSubmitResult(false, notice)
        }
    }

    fun dismissMessage() {
        _ui.update { it.copy(message = null) }
    }

    override fun onCleared() {
        stopWatching()
    }
}
