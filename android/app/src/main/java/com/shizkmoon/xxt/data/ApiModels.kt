//! xxt HTTP 命令面的线上 DTO；字段名与 xxt schema 的 snake_case 对齐。

package com.shizkmoon.xxt.data

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonElement

@Serializable
data class AccountStatus(
    @SerialName("schema_version") val schemaVersion: String = "",
    val profiles: List<AccountProfileStatus> = emptyList(),
    @SerialName("selected_profile") val selectedProfile: Long? = null,
)

@Serializable
data class AccountProfileStatus(
    @SerialName("profile_id") val profileId: Long = 0,
    val name: String = "",
    @SerialName("phone_masked") val phoneMasked: String = "",
    val uid: String = "",
    val fid: String = "",
    @SerialName("last_login_at") val lastLoginAt: Long? = null,
    @SerialName("session_present") val sessionPresent: Boolean = false,
    val probe: AccountProbeStatus? = null,
    val gates: List<AccountGateStatus> = emptyList(),
    @SerialName("active_runs") val activeRuns: List<AccountRunStatus> = emptyList(),
)

@Serializable
data class AccountProbeStatus(
    @SerialName("logged_in") val loggedIn: Boolean = false,
    @SerialName("cookie_updated") val cookieUpdated: Boolean = false,
    val name: String? = null,
)

@Serializable
data class AccountGateStatus(
    val scope: String = "",
    @SerialName("class") val gateClass: String = "",
    val strikes: Long = 0,
    @SerialName("next_at_ms") val nextAtMs: Long = 0,
    @SerialName("backoff_until_ms") val backoffUntilMs: Long? = null,
)

@Serializable
data class AccountRunStatus(
    val id: String = "",
    val kind: String = "",
    val state: String = "",
    @SerialName("updated_at") val updatedAt: Long = 0,
    @SerialName("waiting_reason") val waitingReason: String? = null,
    @SerialName("not_before") val notBefore: Long? = null,
)

@Serializable
data class CourseRow(
    val active: Boolean = false,
    val clazzid: String? = null,
    val courseid: String = "",
    val name: String = "",
    val teacher: String = "",
)

@Serializable
data class CourseList(
    @SerialName("schema_version") val schemaVersion: String = "",
    val view: String = "",
    val items: List<CourseRow> = emptyList(),
    @SerialName("next_cursor") val nextCursor: String? = null,
)

@Serializable
data class CheckinActivity(
    @SerialName("active_id") val activeId: String = "",
    val kind: String = "unknown",
    val name: String = "",
    @SerialName("start_time") val startTime: Long? = null,
    @SerialName("end_time") val endTime: Long? = null,
)

@Serializable
data class CheckinList(
    @SerialName("schema_version") val schemaVersion: String = "",
    @SerialName("course_id") val courseId: String = "",
    @SerialName("class_id") val classId: String = "",
    val items: List<CheckinActivity> = emptyList(),
)

@Serializable
data class CheckinAnswer(
    @SerialName("schema_version") val schemaVersion: String = "",
    @SerialName("active_id") val activeId: String = "",
    val kind: String = "",
    val status: String = "",
)

@Serializable
data class CheckinLocation(
    @SerialName("schema_version") val schemaVersion: String = "",
    val latitude: Double = 0.0,
    val longitude: Double = 0.0,
    val address: String = "",
    @SerialName("updated_at") val updatedAt: Long = 0,
)

@Serializable
data class RunProgress(val bytes: Long = 0)

@Serializable
data class RunJob(
    @SerialName("schema_version") val schemaVersion: String = "",
    @SerialName("run_id") val runId: String = "",
    val kind: String = "",
    val state: String = "",
    @SerialName("waiting_reason") val waitingReason: String? = null,
    @SerialName("not_before") val notBefore: Long? = null,
    @SerialName("created_at") val createdAt: Long? = null,
    @SerialName("updated_at") val updatedAt: Long? = null,
    val attempts: Long = 0,
    @SerialName("events_cursor") val eventsCursor: Long? = null,
    val progress: RunProgress? = null,
    val result: JsonElement? = null,
)

@Serializable
data class RunList(
    @SerialName("schema_version") val schemaVersion: String = "",
    val runs: List<RunJob> = emptyList(),
    @SerialName("next_cursor") val nextCursor: String? = null,
)

@Serializable
data class StudyPause(
    @SerialName("schema_version") val schemaVersion: String = "",
    val runs: List<RunJob> = emptyList(),
)

@Serializable
data class ChallengeAsset(
    val sha256: String = "",
    val mime: String = "",
    val bytes: Long = 0,
    val role: String? = null,
)

@Serializable
data class ChallengePayload(
    val prompt: String? = null,
    val context: JsonElement? = null,
    val assets: List<ChallengeAsset> = emptyList(),
)

@Serializable
data class ChallengeResponse(
    @SerialName("schema_version") val schemaVersion: String = "",
    val id: String = "",
    val kind: String = "",
    val payload: ChallengePayload = ChallengePayload(),
    val next: JsonElement? = null,
)

@Serializable
data class ChallengePending(
    @SerialName("schema_version") val schemaVersion: String = "",
    val id: String = "",
    @SerialName("run_id") val runId: String? = null,
    val purpose: String = "platform",
    val kind: String = "",
    val scope: String = "",
    val state: String = "",
    val payload: ChallengePayload = ChallengePayload(),
    val solver: String = "",
    val attempts: Int = 0,
    @SerialName("expires_at") val expiresAt: Long = 0,
    @SerialName("lease_until") val leaseUntil: Long? = null,
    @SerialName("created_at") val createdAt: Long = 0,
)

@Serializable
data class ChallengeList(
    @SerialName("schema_version") val schemaVersion: String = "",
    val challenges: List<ChallengePending> = emptyList(),
)

@Serializable
data class ChallengeResult(
    @SerialName("schema_version") val schemaVersion: String = "",
    val id: String = "",
    val purpose: String = "",
    val kind: String = "",
    val state: String = "",
    val attempts: Int = 0,
    @SerialName("expires_at") val expiresAt: Long = 0,
)

@Serializable
data class EventRecord(
    val seq: Long = 0,
    val type: String = "",
    @SerialName("profile_id") val profileId: Long? = null,
    @SerialName("run_id") val runId: String? = null,
    @SerialName("created_at") val createdAt: Long? = null,
    val data: JsonElement? = null,
    @SerialName("schema_version") val schemaVersion: String? = null,
)

@Serializable
data class EventsPage(
    @SerialName("schema_version") val schemaVersion: String = "",
    @SerialName("next_cursor") val nextCursor: Long = 0,
    val events: List<EventRecord> = emptyList(),
)

@Serializable
data class ApiErrorBody(
    val code: String = "",
    val message: String = "",
    val retryable: Boolean = false,
)

@Serializable
data class ErrorEnvelope(
    @SerialName("schema_version") val schemaVersion: String = "",
    val ok: Boolean = false,
    val error: ApiErrorBody = ApiErrorBody(),
)

data class ManifestSummary(
    val schemaVersion: String,
    val commandIds: Set<String>,
)
