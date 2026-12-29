//! 任务页：运行任务、待处理验证、派发刷课与事件长轮询。

package com.shizkmoon.xxt.ui.tasks

import android.graphics.BitmapFactory
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Warning
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.shizkmoon.xxt.AppContainer
import com.shizkmoon.xxt.data.ApiException
import com.shizkmoon.xxt.data.ChallengeAsset
import com.shizkmoon.xxt.data.ChallengePending
import com.shizkmoon.xxt.data.CourseRow
import com.shizkmoon.xxt.data.RunJob
import com.shizkmoon.xxt.data.XxtRepository
import com.shizkmoon.xxt.data.toUserMessage
import com.shizkmoon.xxt.ui.components.EmptyState
import com.shizkmoon.xxt.ui.components.ErrorState
import com.shizkmoon.xxt.ui.components.LoadingState
import com.shizkmoon.xxt.ui.components.NoticeCard
import com.shizkmoon.xxt.ui.components.ScreenHeader
import com.shizkmoon.xxt.ui.components.SimpleViewModelFactory
import com.shizkmoon.xxt.ui.components.StatusPill
import com.shizkmoon.xxt.util.Formats
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.contentOrNull

@Composable
fun TasksScreen(container: AppContainer) {
    val vm: TasksViewModel = viewModel(
        factory = SimpleViewModelFactory { TasksViewModel(container.store, container.repository) },
    )
    val ui by vm.ui.collectAsStateWithLifecycle()
    val appState by container.store.state.collectAsStateWithLifecycle()
    var showCourses by rememberSaveable { mutableStateOf(false) }
    var selectedChallengeId by rememberSaveable { mutableStateOf<String?>(null) }
    var selectedImage by remember { mutableStateOf<Pair<String, ByteArray>?>(null) }

    LaunchedEffect(appState.profileId) { vm.refresh() }
    DisposableEffect(Unit) {
        vm.startWatching()
        onDispose { vm.stopWatching() }
    }
    LaunchedEffect(selectedChallengeId, ui.challenges) {
        val id = selectedChallengeId ?: return@LaunchedEffect
        if (ui.challenges.none { it.id == id }) selectedChallengeId = null
    }

    Column(modifier = Modifier.fillMaxSize()) {
        ScreenHeader(
            title = "任务",
            subtitle = "刷课在服务端运行，这里查看进度与验证",
            modifier = Modifier.padding(horizontal = 20.dp),
            trailing = {
                FilledTonalIconButton(onClick = { vm.refresh(userInitiated = true) }) {
                    Icon(Icons.Rounded.Refresh, contentDescription = "刷新任务")
                }
            },
        )
        Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
            when {
                ui.loading -> LoadingState("正在读取任务状态…", Modifier.align(Alignment.Center))
                ui.error != null && ui.jobs.isEmpty() && ui.challenges.isEmpty() -> ErrorState(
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
                        item(key = "dispatch") {
                            DispatchCard(onOpen = { showCourses = true })
                        }
                        if (ui.challengesError != null) {
                            item(key = "challenges-error") {
                                NoticeCard(message = ui.challengesError.orEmpty(), isError = true, onDismiss = {})
                            }
                        }
                        if (ui.challenges.isNotEmpty()) {
                            item(key = "challenges-title") {
                                SectionTitle("待处理验证", ui.challenges.size)
                            }
                            items(ui.challenges, key = { "challenge-${it.id}" }) { challenge ->
                                ChallengeCard(challenge = challenge, onOpen = { selectedChallengeId = challenge.id })
                            }
                        }
                        if (ui.coursesError != null) {
                            item(key = "courses-error") {
                                NoticeCard(message = ui.coursesError.orEmpty(), isError = true, onDismiss = {})
                            }
                        }
                        item(key = "runs-title") {
                            SectionTitle("运行任务", ui.jobs.size)
                        }
                        if (ui.jobs.isEmpty()) {
                            item(key = "empty") {
                                EmptyState(
                                    icon = Icons.Rounded.PlayArrow,
                                    title = "暂无任务",
                                    subtitle = "点击“派发新任务”选择课程开始刷课。",
                                )
                            }
                        } else {
                            items(ui.jobs, key = { "job-${it.runId}" }) { job ->
                                RunCard(
                                    job = job,
                                    busy = job.runId in ui.busyRuns,
                                    challenge = ui.challenges.firstOrNull { it.runId == job.runId },
                                    onPause = { vm.pauseRun(job.runId) },
                                    onResume = { vm.resumeRun(job.runId) },
                                    onHandleChallenge = { selectedChallengeId = it.id },
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    if (showCourses) {
        CoursesSheet(
            courses = ui.courses,
            error = ui.coursesError,
            busyCourses = ui.busyCourses,
            onStart = { course ->
                vm.startStudy(course)
                showCourses = false
            },
            onDismiss = { showCourses = false },
        )
    }

    val selectedChallenge = selectedChallengeId?.let { id -> ui.challenges.firstOrNull { it.id == id } }
    if (selectedChallenge != null) {
        ChallengeSheet(
            challenge = selectedChallenge,
            repository = container.repository,
            busy = selectedChallenge.id in ui.busyChallenges,
            onSubmit = { raw -> vm.submitChallenge(selectedChallenge.id, raw) },
            onDismiss = { selectedChallengeId = null },
        )
    }

    selectedImage?.let { (name, bytes) ->
        val bitmap = remember(bytes) { BitmapFactory.decodeByteArray(bytes, 0, bytes.size) }
        androidx.compose.ui.window.Dialog(onDismissRequest = { selectedImage = null }) {
            Surface(shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.surface) {
                Column(modifier = Modifier.padding(12.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    if (bitmap != null) {
                        Image(
                            bitmap = bitmap.asImageBitmap(),
                            contentDescription = name,
                            modifier = Modifier.heightIn(max = 420.dp),
                            contentScale = ContentScale.Fit,
                        )
                    } else {
                        Text("无法解码图片。", modifier = Modifier.padding(24.dp))
                    }
                }
            }
        }
    }
}

@Composable
private fun SectionTitle(title: String, count: Int) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        modifier = Modifier.padding(top = 4.dp, bottom = 2.dp),
    ) {
        Text(title, style = MaterialTheme.typography.titleMedium)
        StatusPill(text = count.toString())
    }
}

@Composable
private fun DispatchCard(onOpen: () -> Unit) {
    Surface(
        shape = MaterialTheme.shapes.extraLarge,
        color = MaterialTheme.colorScheme.primaryContainer,
        contentColor = MaterialTheme.colorScheme.onPrimaryContainer,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(20.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Icon(Icons.Rounded.PlayArrow, contentDescription = null)
                Column(modifier = Modifier.weight(1f)) {
                    Text("在服务端刷课", style = MaterialTheme.typography.titleMedium)
                    Text(
                        "选择课程后，服务端接管进度；手机保持在前台可接收验证提示。",
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
            FilledTonalButton(onClick = onOpen, modifier = Modifier.fillMaxWidth()) {
                Text("派发新任务")
            }
        }
    }
}

@Composable
private fun ChallengeCard(challenge: ChallengePending, onOpen: () -> Unit) {
    Surface(
        shape = MaterialTheme.shapes.extraLarge,
        color = MaterialTheme.colorScheme.tertiaryContainer,
        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(18.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Icon(Icons.Rounded.Warning, contentDescription = null)
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        "${purposeLabel(challenge.purpose)} · ${kindLabel(challenge.kind)}",
                        style = MaterialTheme.typography.titleMedium,
                    )
                    Text(
                        listOfNotNull(
                            challenge.runId?.takeIf { it.isNotBlank() }?.let { "任务 ${it.take(12)}" },
                            "过期 ${Formats.time(challenge.expiresAt)}",
                        ).joinToString(" · "),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
            challenge.payload.prompt?.takeIf { it.isNotBlank() }?.let { prompt ->
                Text(prompt, style = MaterialTheme.typography.bodyMedium, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            val contextSummary = challenge.payload.context?.takeUnless { it.toString() == "null" }?.toString()
            if (!contextSummary.isNullOrBlank()) {
                Text(
                    "上下文 ${contextSummary.take(160)}",
                    style = MaterialTheme.typography.bodySmall,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                if (challenge.payload.assets.isNotEmpty()) {
                    Text(
                        "${challenge.payload.assets.size} 个附件",
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.weight(1f),
                    )
                } else {
                    Spacer(modifier = Modifier.weight(1f))
                }
                FilledTonalButton(onClick = onOpen) { Text("处理验证") }
            }
        }
    }
}

@Composable
private fun RunCard(
    job: RunJob,
    busy: Boolean,
    challenge: ChallengePending?,
    onPause: () -> Unit,
    onResume: () -> Unit,
    onHandleChallenge: (ChallengePending) -> Unit,
) {
    val (stateText, container, content) = stateStyle(job.state)
    Surface(
        shape = MaterialTheme.shapes.extraLarge,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(18.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(jobKindLabel(job.kind), style = MaterialTheme.typography.titleMedium)
                    Text(
                        "任务 ${job.runId}",
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                StatusPill(text = stateText, containerColor = container, contentColor = content)
            }
            if (job.state == "waiting" && job.waitingReason != null) {
                Surface(
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.surfaceContainerHighest,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        waitingLabel(job.waitingReason.orEmpty()),
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            val meta = buildList {
                if (job.attempts > 0) add("尝试 ${job.attempts} 次")
                job.updatedAt?.let { add("更新 ${Formats.time(it)}") }
                job.notBefore?.takeIf { job.state == "waiting" }?.let { add("最早 ${Formats.time(it)}") }
                (job.progress?.bytes ?: 0L).takeIf { it > 0 }?.let { add("已传输 ${Formats.bytes(it)}") }
            }
            if (meta.isNotEmpty()) {
                Text(
                    meta.joinToString(" · "),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            resultSummary(job.result)?.let { summary ->
                Text(summary, style = MaterialTheme.typography.bodySmall, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            when {
                job.state == "running" -> OutlinedButton(onClick = onPause, enabled = !busy) {
                    if (busy) LoadingIndicator(modifier = Modifier.size(16.dp)) else Text("暂停")
                }
                job.state == "waiting" && job.waitingReason == "manual" -> FilledTonalButton(onClick = onResume, enabled = !busy) {
                    if (busy) LoadingIndicator(modifier = Modifier.size(16.dp)) else Text("继续")
                }
                job.state == "waiting" && job.waitingReason == "captcha" && challenge != null ->
                    FilledTonalButton(onClick = { onHandleChallenge(challenge) }) { Text("处理验证") }
                job.state == "waiting" && job.waitingReason == "captcha" ->
                    Text("验证信息尚未同步，下拉刷新或等待事件推送。", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                job.state == "waiting" && job.waitingReason == "answer" ->
                    Text("任务等待答题。手机端不执行答题，请在服务端或用 xxt CLI 提交答案。", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                job.state == "waiting" && job.waitingReason == "auth" ->
                    Text("登录状态失效，请先在服务端重新登录该账号。", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

@Suppress("DEPRECATION")
@Composable
private fun CoursesSheet(
    courses: List<CourseRow>,
    error: String?,
    busyCourses: Set<String>,
    onStart: (CourseRow) -> Unit,
    onDismiss: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheetState) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 32.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("派发刷课任务", style = MaterialTheme.typography.headlineSmall)
            Text(
                "选择进行中的课程。服务端会按课程进度开始学习，手机保持前台以接收验证提示。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            if (error != null) {
                NoticeCard(message = error, isError = true, onDismiss = {})
            }
            if (courses.isEmpty()) {
                Text("没有可派发的课程。请确认账号有进行中的课程并带有班号。", style = MaterialTheme.typography.bodyMedium)
            } else {
                courses.forEach { course ->
                    val busy = course.courseid in busyCourses
                    Surface(
                        shape = MaterialTheme.shapes.large,
                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier.padding(14.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                Text(course.name, style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
                                val meta = listOfNotNull(
                                    course.teacher.takeIf { it.isNotBlank() },
                                    "班号 ${course.clazzid.orEmpty()}",
                                ).joinToString(" · ")
                                Text(meta, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                            FilledTonalButton(onClick = { onStart(course) }, enabled = !busy) {
                                if (busy) LoadingIndicator(modifier = Modifier.size(16.dp)) else Text("开始")
                            }
                        }
                    }
                }
            }
        }
    }
}

@Suppress("DEPRECATION")
@Composable
private fun ChallengeSheet(
    challenge: ChallengePending,
    repository: XxtRepository,
    busy: Boolean,
    onSubmit: suspend (String) -> ChallengeSubmitResult,
    onDismiss: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val scope = rememberCoroutineScope()
    var answer by rememberSaveable(challenge.id) { mutableStateOf("") }
    var submitting by remember { mutableStateOf(false) }
    var localError by remember { mutableStateOf<String?>(null) }

    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheetState) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 32.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("处理平台验证", style = MaterialTheme.typography.headlineSmall)
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                StatusPill(
                    text = purposeLabel(challenge.purpose),
                    containerColor = MaterialTheme.colorScheme.tertiaryContainer,
                    contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
                )
                StatusPill(text = kindLabel(challenge.kind))
            }
            Text(
                listOfNotNull(
                    challenge.runId?.takeIf { it.isNotBlank() }?.let { "关联任务 ${it.take(16)}" },
                    "已尝试 ${challenge.attempts} 次",
                    "过期 ${Formats.time(challenge.expiresAt)}",
                ).joinToString(" · "),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            challenge.payload.prompt?.takeIf { it.isNotBlank() }?.let { prompt ->
                Surface(
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.surfaceContainerHigh,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(prompt, modifier = Modifier.padding(14.dp), style = MaterialTheme.typography.bodyMedium)
                }
            }
            val contextText = challenge.payload.context?.takeUnless { it.toString() == "null" }?.toString()
            if (!contextText.isNullOrBlank()) {
                Text(
                    "上下文 ${contextText.take(600)}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            challenge.payload.assets.forEach { asset ->
                if (asset.mime.startsWith("image/")) {
                    BlobImage(repository = repository, asset = asset)
                } else {
                    Surface(
                        shape = MaterialTheme.shapes.medium,
                        color = MaterialTheme.colorScheme.surfaceContainerHigh,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            "附件 ${asset.mime.ifBlank { "未知类型" }} · ${Formats.bytes(asset.bytes)}",
                            modifier = Modifier.padding(12.dp),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
            OutlinedTextField(
                value = answer,
                onValueChange = { answer = it },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("答案") },
                placeholder = { Text("输入验证码文本；结构化答案可直接输入 JSON") },
                enabled = !submitting,
                minLines = 2,
                supportingText = { Text("文本答案按原样提交，JSON 对象或数组会按结构解析。") },
            )
            if (localError != null) {
                NoticeCard(message = localError.orEmpty(), isError = true, onDismiss = { localError = null })
            }
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp, Alignment.End),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(onClick = onDismiss, enabled = !submitting) { Text("取消") }
                Button(
                    onClick = {
                        if (submitting || busy) return@Button
                        submitting = true
                        localError = null
                        scope.launch {
                            try {
                                val result = onSubmit(answer)
                                submitting = false
                                if (result.success) onDismiss() else localError = result.message
                            } catch (e: CancellationException) {
                                submitting = false
                                throw e
                            } catch (e: Throwable) {
                                submitting = false
                                localError = e.toUserMessage()
                            }
                        }
                    },
                    enabled = !submitting && !busy && answer.isNotBlank(),
                ) {
                    if (submitting || busy) {
                        LoadingIndicator(modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(8.dp))
                        Text("提交中…")
                    } else {
                        Text("提交答案")
                    }
                }
            }
        }
    }
}

@Composable
private fun BlobImage(repository: XxtRepository, asset: ChallengeAsset) {
    var loading by remember(asset.sha256) { mutableStateOf(true) }
    var error by remember(asset.sha256) { mutableStateOf<String?>(null) }
    var bitmap by remember(asset.sha256) { mutableStateOf<android.graphics.Bitmap?>(null) }

    LaunchedEffect(asset.sha256) {
        loading = true
        error = null
        bitmap = null
        try {
            val bytes = repository.fetchBlob(asset.sha256)
            val decoded = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
            if (decoded == null) error = "无法解码图片。" else bitmap = decoded
        } catch (e: CancellationException) {
            throw e
        } catch (e: Throwable) {
            error = e.toUserMessage()
        } finally {
            loading = false
        }
    }

    Surface(
        shape = MaterialTheme.shapes.medium,
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Box(
            modifier = Modifier.fillMaxWidth().heightIn(min = 120.dp, max = 420.dp),
            contentAlignment = Alignment.Center,
        ) {
            when {
                loading -> LoadingIndicator(modifier = Modifier.size(32.dp))
                error != null -> Text(
                    error.orEmpty(),
                    modifier = Modifier.padding(16.dp),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
                bitmap != null -> Image(
                    bitmap = bitmap!!.asImageBitmap(),
                    contentDescription = "验证图片",
                    modifier = Modifier.fillMaxWidth().heightIn(max = 420.dp),
                    contentScale = ContentScale.Fit,
                )
            }
        }
    }
}

private fun jobKindLabel(kind: String): String = when (kind) {
    "study" -> "刷课任务"
    "submit" -> "作业提交"
    "materialize" -> "素材准备"
    else -> "任务 ${kind.ifBlank { "未知" }}"
}

private fun purposeLabel(purpose: String): String = when (purpose) {
    "platform" -> "平台验证"
    "login" -> "登录验证"
    else -> "验证 ${purpose.ifBlank { "未知" }}"
}

private fun kindLabel(kind: String): String = when (kind) {
    "slide" -> "滑块验证"
    "image_text" -> "图片文字验证"
    "click_text" -> "点选文字验证"
    "math" -> "算术验证"
    "gesture" -> "手势验证"
    "qr_code" -> "扫描二维码"
    "captcha" -> "图形验证"
    else -> "图形或交互验证"
}

private fun waitingLabel(reason: String): String = when (reason) {
    "answer" -> "等待答题：任务需要答案后才能继续。"
    "captcha" -> "等待验证：请处理下方的平台验证。"
    "rate" -> "平台限流：服务端会在退避时间后自动重试。"
    "window" -> "等待时间窗：当前不在平台允许的时间范围内。"
    "manual" -> "已手动暂停：点击继续恢复任务。"
    "auth" -> "登录失效：请先在服务端重新登录该账号。"
    else -> "等待原因：${reason.ifBlank { "未知" }}"
}

@Composable
private fun stateStyle(state: String): Triple<String, Color, Color> {
    val cs = MaterialTheme.colorScheme
    return when (state) {
        "running" -> Triple("运行中", cs.primaryContainer, cs.onPrimaryContainer)
        "waiting" -> Triple("等待中", cs.secondaryContainer, cs.onSecondaryContainer)
        "done" -> Triple("已完成", cs.tertiaryContainer, cs.onTertiaryContainer)
        "failed" -> Triple("失败", cs.errorContainer, cs.onErrorContainer)
        "dead" -> Triple("已终止", cs.surfaceContainerHighest, cs.onSurfaceVariant)
        "cancelled" -> Triple("已取消", cs.surfaceContainerHighest, cs.onSurfaceVariant)
        else -> Triple(state.ifBlank { "未知" }, cs.surfaceContainerHighest, cs.onSurfaceVariant)
    }
}

private fun resultSummary(result: kotlinx.serialization.json.JsonElement?): String? {
    if (result == null) return null
    return when (result) {
        is JsonPrimitive -> result.contentOrNull?.takeIf { it.isNotBlank() }
        is JsonObject -> listOf("message", "error", "hint", "summary")
            .firstNotNullOfOrNull { key -> (result[key] as? JsonPrimitive)?.contentOrNull?.takeIf { it.isNotBlank() } }
        else -> {
            val text = result.toString().trim()
            if (text.length <= 2 || text == "null" || text == "{}") null else text.take(160)
        }
    }
}
