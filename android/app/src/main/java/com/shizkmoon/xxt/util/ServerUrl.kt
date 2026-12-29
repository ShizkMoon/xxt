//! 服务器地址校验与规范化；保留反向代理路径前缀。

package com.shizkmoon.xxt.util

import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

object ServerUrl {
    fun normalize(raw: String): HttpUrl {
        val trimmed = raw.trim()
        require(trimmed.isNotEmpty()) { "请输入服务器地址。" }
        val candidate = if (trimmed.contains("://")) trimmed else "https://$trimmed"
        val parsed = candidate.toHttpUrlOrNull() ?: throw IllegalArgumentException("服务器地址格式无效。")
        require(parsed.scheme == "http" || parsed.scheme == "https") { "只支持 http:// 或 https:// 地址。" }
        require(parsed.username.isEmpty() && parsed.password.isEmpty()) { "服务器地址不能包含用户名或密码。" }
        require(parsed.query == null && parsed.fragment == null) { "服务器地址不能包含查询参数或片段。" }
        val segments = parsed.pathSegments.filter { it.isNotEmpty() }
        val builder = parsed.newBuilder()
            .encodedPath("/")
            .query(null)
            .fragment(null)
        segments.forEach { builder.addPathSegment(it) }
        return builder.build()
    }

    fun display(url: HttpUrl): String = url.toString().trimEnd('/')
}
