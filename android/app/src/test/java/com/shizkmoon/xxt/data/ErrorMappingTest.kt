//! HTTP 错误映射与中文提示的 JVM 单测。

package com.shizkmoon.xxt.data

import java.io.IOException
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ErrorMappingTest {
    private val json = Json { ignoreUnknownKeys = true }

    @Test
    fun parsesErrorEnvelopeAndRetryAfterHeader() {
        val body = """{"schema_version":"xxt.error/v1","ok":false,"error":{"code":"PhoneOnly","message":"需要手机接力","retryable":false}}"""
        val error = apiExceptionFromResponse(json, 422, "30", body)
        assertEquals("PhoneOnly", error.code)
        assertEquals("需要手机接力", error.detail)
        assertEquals(422, error.httpStatus)
        assertFalse(error.retryable)
        assertEquals(30L, error.retryAfterSeconds)
        assertTrue(error.userMessage().contains("手机"))
    }

    @Test
    fun fallsBackToHttpStatusWhenBodyIsNotEnvelope() {
        assertEquals("Auth", apiExceptionFromResponse(json, 401, null, "plain").code)
        assertEquals("Forbidden", apiExceptionFromResponse(json, 403, null, null).code)
        assertEquals("NotFound", apiExceptionFromResponse(json, 404, null, "").code)
        assertEquals("RateLimited", apiExceptionFromResponse(json, 429, null, "{}").code)
        val server = apiExceptionFromResponse(json, 503, null, "oops")
        assertEquals("Transport", server.code)
        assertTrue(server.retryable)
    }

    @Test
    fun rateLimitedMessageIncludesRetryAfterSeconds() {
        val error = ApiException("RateLimited", "slow down", retryAfterSeconds = 12)
        assertTrue(error.userMessage().contains("12 秒"))
    }

    @Test
    fun throwableMappingForNetworkAndSerialization() {
        assertEquals("无法连接服务器，请检查地址与网络。", IOException("boom").toUserMessage())
        assertEquals(
            "服务器响应格式不匹配，请确认服务端版本。",
            SerializationException("bad").toUserMessage(),
        )
        assertEquals("API 密钥无效或已失效，请重新配对。", ApiException("Auth", "x").toUserMessage())
    }
}
