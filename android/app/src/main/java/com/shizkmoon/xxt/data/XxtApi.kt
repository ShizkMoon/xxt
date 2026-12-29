//! xxt HTTP 客户端：Bearer 鉴权、X-XXT-Profile、命令 JSON、事件长轮询与 blob 读取。

package com.shizkmoon.xxt.data

import java.io.IOException
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import okhttp3.Call
import okhttp3.Callback
import okhttp3.HttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response

val XxtJson: Json = Json {
    ignoreUnknownKeys = true
    explicitNulls = false
    encodeDefaults = true
}

sealed interface CheckinFetch {
    data class Items(val list: CheckinList) : CheckinFetch
    data class Challenge(val challenge: ChallengeResponse) : CheckinFetch
}

sealed interface StudyOutcome {
    data class Job(val job: RunJob) : StudyOutcome
    data class Challenge(val challenge: ChallengeResponse) : StudyOutcome
    data class Other(val schemaVersion: String, val payload: JsonElement) : StudyOutcome
}

class XxtApi(
    private val baseUrl: HttpUrl,
    private val apiKey: String,
    private val okHttp: OkHttpClient,
    private val json: Json = XxtJson,
) {
    private val prefix: List<String> = baseUrl.pathSegments.filter { it.isNotEmpty() }

    private data class RawResponse(val status: Int, val retryAfter: String?, val bytes: ByteArray)

    private fun buildUrl(relative: List<String>, query: Map<String, String?> = emptyMap()): HttpUrl {
        val builder = baseUrl.newBuilder()
        builder.encodedPath("/")
        prefix.forEach { builder.addPathSegment(it) }
        builder.addPathSegment("v1")
        relative.forEach { builder.addPathSegment(it) }
        query.forEach { (name, value) ->
            if (value != null) builder.addQueryParameter(name, value)
        }
        return builder.build()
    }

    private fun requestBuilder(url: HttpUrl, profileId: Long?): Request.Builder =
        Request.Builder()
            .url(url)
            .header("Authorization", "Bearer $apiKey")
            .header("Accept", "application/json")
            .apply {
                if (profileId != null) header("X-XXT-Profile", profileId.toString())
            }

    private suspend fun execute(request: Request): RawResponse = suspendCancellableCoroutine { cont ->
        val call = okHttp.newCall(request)
        cont.invokeOnCancellation {
            try {
                call.cancel()
            } catch (_: Throwable) {
            }
        }
        call.enqueue(object : Callback {
            override fun onFailure(call: Call, e: IOException) {
                if (cont.isActive) cont.resumeWith(Result.failure(ApiException.transport(e)))
            }

            override fun onResponse(call: Call, response: Response) {
                val result = runCatching {
                    response.use {
                        RawResponse(
                            status = it.code,
                            retryAfter = it.header("Retry-After"),
                            bytes = it.body.bytes(),
                        )
                    }
                }
                if (cont.isActive) cont.resumeWith(result)
            }
        })
    }

    private suspend fun sendJson(
        url: HttpUrl,
        profileId: Long?,
        body: JsonObject? = null,
    ): JsonElement {
        val builder = requestBuilder(url, profileId)
        if (body != null) {
            builder.post(body.toString().toRequestBody(JSON_MEDIA_TYPE))
        } else {
            builder.get()
        }
        val raw = try {
            execute(builder.build())
        } catch (e: ApiException) {
            throw e
        }
        if (raw.status !in 200..299) {
            throw apiExceptionFromResponse(json, raw.status, raw.retryAfter, raw.bytes.decodeToString())
        }
        val element = try {
            json.parseToJsonElement(raw.bytes.decodeToString())
        } catch (e: SerializationException) {
            throw ApiException("ParseDrift", "服务器响应不是合法 JSON。", raw.status)
        }
        if (element is JsonObject && element["ok"]?.jsonPrimitive?.booleanOrNull == false) {
            throw apiExceptionFromResponse(json, raw.status, raw.retryAfter, raw.bytes.decodeToString())
        }
        return element
    }

    private suspend fun command(
        commandId: String,
        args: JsonObject,
        profileId: Long?,
    ): JsonElement = sendJson(buildUrl(listOf("commands", commandId)), profileId, args)

    private inline fun <reified T> decode(element: JsonElement): T = try {
        json.decodeFromJsonElement(element)
    } catch (e: SerializationException) {
        throw ApiException("ParseDrift", "响应字段与客户端预期不符。", 200)
    }

    private fun schemaVersionOf(element: JsonElement): String =
        (element as? JsonObject)?.get("schema_version")?.jsonPrimitive?.contentOrNull.orEmpty()

    suspend fun manifest(): ManifestSummary {
        val element = sendJson(buildUrl(listOf("manifest")), profileId = null)
        val obj = element as? JsonObject ?: throw ApiException("ParseDrift", "manifest 不是对象。")
        val version = obj["schema_version"]?.jsonPrimitive?.contentOrNull.orEmpty()
        val commands = obj["commands"] as? JsonArray ?: throw ApiException("ParseDrift", "manifest 缺少 commands。")
        val ids = commands.mapNotNull { item ->
            (item as? JsonObject)?.get("id")?.jsonPrimitive?.contentOrNull
        }.toSet()
        return ManifestSummary(version, ids)
    }

    suspend fun accountStatus(probe: Boolean, profileId: Long? = null): AccountStatus {
        val args = buildJsonObject {
            if (probe) put("probe", true)
        }
        return decode(command("account.status", args, profileId))
    }

    suspend fun probeProfile(profileId: Long): Boolean {
        val args = buildJsonObject {
            put("view", "brief")
            put("limit", 1)
        }
        return try {
            command("course.list", args, profileId)
            true
        } catch (e: ApiException) {
            if (e.code == "Forbidden" || e.code == "ProfileRequired") false else throw e
        }
    }

    suspend fun courseListAll(profileId: Long): List<CourseRow> {
        val out = mutableListOf<CourseRow>()
        var cursor: String? = null
        val seen = mutableSetOf<String>()
        repeat(100) {
            val args = buildJsonObject {
                put("view", "full")
                if (cursor != null) put("cursor", cursor)
            }
            val page = decode<CourseList>(command("course.list", args, profileId))
            out += page.items
            val next = page.nextCursor
            if (next.isNullOrBlank() || !seen.add(next)) return out
            cursor = next
        }
        return out
    }

    suspend fun checkinList(profileId: Long, courseId: String, classId: String): CheckinFetch {
        val args = buildJsonObject {
            put("course_id", courseId)
            put("class_id", classId)
        }
        val element = command("checkin.list", args, profileId)
        return if (schemaVersionOf(element) == "xxt.challenge/v1") {
            CheckinFetch.Challenge(decode<ChallengeResponse>(element))
        } else {
            CheckinFetch.Items(decode<CheckinList>(element))
        }
    }

    suspend fun checkinAnswer(
        profileId: Long,
        courseId: String,
        classId: String,
        activeId: String,
    ): CheckinAnswer {
        val args = buildJsonObject {
            put("course_id", courseId)
            put("class_id", classId)
            put("active_id", activeId)
        }
        return decode(command("checkin.answer", args, profileId))
    }

    suspend fun getLocation(profileId: Long): CheckinLocation? {
        val element = try {
            command("checkin.location", buildJsonObject {}, profileId)
        } catch (e: ApiException) {
            if (e.code == "LocationRequired") return null
            throw e
        }
        return decode(element)
    }

    suspend fun saveLocation(
        profileId: Long,
        latitude: Double,
        longitude: Double,
        address: String,
    ): CheckinLocation {
        val args = buildJsonObject {
            put("latitude", latitude)
            put("longitude", longitude)
            put("address", address)
        }
        return decode(command("checkin.location", args, profileId))
    }

    suspend fun listRuns(profileId: Long): List<RunJob> {
        val element = command("run.status", buildJsonObject {}, profileId)
        val obj = element as? JsonObject ?: throw ApiException("ParseDrift", "run.status 响应不是对象。")
        return if (obj.containsKey("runs")) {
            decode<RunList>(element).runs
        } else {
            listOf(decode<RunJob>(element))
        }
    }

    suspend fun pauseStudy(profileId: Long, runId: String?): List<RunJob> {
        val args = buildJsonObject {
            put("reason", "manual")
            if (runId != null) put("run", runId)
        }
        val element = command("study.pause", args, profileId)
        val obj = element as? JsonObject ?: throw ApiException("ParseDrift", "study.pause 响应不是对象。")
        return if (obj.containsKey("runs")) {
            decode<StudyPause>(element).runs
        } else {
            listOf(decode<RunJob>(element))
        }
    }

    suspend fun resumeRun(profileId: Long, runId: String): RunJob {
        val args = buildJsonObject { put("run", runId) }
        return decode(command("run.resume", args, profileId))
    }

    suspend fun startStudy(profileId: Long, courseId: String, classId: String): StudyOutcome {
        val args = buildJsonObject {
            put("course_id", courseId)
            put("clazzid", classId)
            put("detach", true)
        }
        val element = command("study.start", args, profileId)
        return when (schemaVersionOf(element)) {
            "xxt.job-status/v1" -> StudyOutcome.Job(decode<RunJob>(element))
            "xxt.challenge/v1" -> StudyOutcome.Challenge(decode<ChallengeResponse>(element))
            else -> StudyOutcome.Other(schemaVersionOf(element), element)
        }
    }

    suspend fun eventsWait(
        profileId: Long,
        after: Long?,
        waitSeconds: Int,
        runId: String? = null,
    ): EventsPage {
        val query = mutableMapOf<String, String?>(
            "wait" to waitSeconds.toString(),
        )
        if (after != null) query["after"] = after.toString()
        if (runId != null) query["run"] = runId
        val element = sendJson(buildUrl(listOf("events"), query), profileId, body = null)
        return decode(element)
    }

    suspend fun captchaPending(profileId: Long, runId: String? = null): ChallengeList {
        val args = buildJsonObject {
            if (runId != null) put("run", runId)
        }
        return decode(command("captcha.pending", args, profileId))
    }

    suspend fun captchaAnswer(
        profileId: Long,
        challengeId: String,
        answer: JsonElement,
    ): ChallengeResult {
        val input = buildJsonObject {
            put("schema_version", "xxt.solver-answer/v1")
            put("challenge_id", challengeId)
            put("answer", answer)
        }
        val args = buildJsonObject {
            put("id", challengeId)
            put("input", input)
        }
        return decode(command("captcha.answer", args, profileId))
    }

    suspend fun fetchBlob(profileId: Long, sha256: String): ByteArray {
        require(SHA256_REGEX.matches(sha256)) { "blob 摘要格式无效。" }
        val request = requestBuilder(buildUrl(listOf("blobs", sha256)), profileId).get().build()
        val raw = execute(request)
        if (raw.status !in 200..299) {
            throw apiExceptionFromResponse(json, raw.status, raw.retryAfter, raw.bytes.decodeToString())
        }
        return raw.bytes
    }

    private companion object {
        val JSON_MEDIA_TYPE = "application/json; charset=utf-8".toMediaType()
        val SHA256_REGEX = Regex("^[0-9a-f]{64}$")
    }
}
