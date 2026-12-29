//! HTTP 错误映射与面向用户的中文提示；不包含 Android 依赖，便于 JVM 单测。

package com.shizkmoon.xxt.data

import java.io.IOException
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

class ApiException(
    val code: String,
    val detail: String,
    val httpStatus: Int = 0,
    val retryable: Boolean = false,
    val retryAfterSeconds: Long? = null,
) : Exception(detail) {
    fun userMessage(): String = when (code) {
        "PhoneOnly" -> "该签到需要手机端专属能力，当前服务端尚未接通手机接力。"
        "LocationRequired" -> "尚未保存签到位置。"
        "ProfileRequired" -> "请选择学习通账号。"
        "Auth" -> "API 密钥无效或已失效，请重新配对。"
        "Forbidden" -> "该密钥无权访问此账号，请在账户页切换账号，或检查密钥权限。"
        "RateLimited", "RiskControl" -> {
            val wait = retryAfterSeconds?.takeIf { it > 0 }?.let { "约 $it 秒后可重试。" } ?: "请稍后再试。"
            "平台请求受限或退避中，$wait"
        }
        "NotFound" -> "资源不存在或不属于当前账号。"
        "Conflict" -> "当前状态不允许该操作。"
        "ValidationFailed" -> "参数或答案不符合要求。"
        "EventsTruncated" -> "事件游标已过期，正在重新同步。"
        "Unsupported" -> "当前服务端不支持该操作。"
        "ParseDrift" -> "平台页面结构已变化，服务端需要适配。"
        "WriteUnknown" -> "提交结果未知，服务端不会自动重放。"
        "Transport" -> "服务器或网络暂时不可用。"
        "Internal" -> detail.ifBlank { "服务端内部错误。" }
        else -> detail.ifBlank { "请求失败（$code）" }
    }

    companion object {
        fun transport(cause: Throwable): ApiException =
            ApiException("Transport", cause.message ?: cause::class.java.simpleName)
    }
}

fun Throwable.toUserMessage(): String = when (this) {
    is ApiException -> userMessage()
    is IOException -> "无法连接服务器，请检查地址与网络。"
    is SerializationException -> "服务器响应格式不匹配，请确认服务端版本。"
    else -> message?.takeIf { it.isNotBlank() } ?: "发生未知错误。"
}

fun apiExceptionFromResponse(
    json: Json,
    status: Int,
    retryAfterHeader: String?,
    body: String?,
): ApiException {
    val retryAfter = retryAfterHeader?.trim()?.toLongOrNull()
    val parsed = runCatching {
        json.decodeFromString(ErrorEnvelope.serializer(), body.orEmpty())
    }.getOrNull()
    if (parsed != null && parsed.error.code.isNotBlank()) {
        val fallbackMessage = parsed.error.message.ifBlank { "HTTP $status" }
        return ApiException(
            code = parsed.error.code,
            detail = fallbackMessage,
            httpStatus = status,
            retryable = parsed.error.retryable,
            retryAfterSeconds = retryAfter,
        )
    }
    val code = when (status) {
        401 -> "Auth"
        403 -> "Forbidden"
        404 -> "NotFound"
        429 -> "RateLimited"
        in 500..599 -> "Transport"
        else -> "Internal"
    }
    return ApiException(code, "HTTP $status", status, retryable = status >= 500, retryAfterSeconds = retryAfter)
}
