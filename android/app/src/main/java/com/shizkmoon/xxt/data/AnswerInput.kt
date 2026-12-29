//! 验证答案输入解析：纯文本作为 JSON 字符串，结构化答案按 JSON 解析。

package com.shizkmoon.xxt.data

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonPrimitive

object AnswerInput {
    fun parse(raw: String, json: Json): JsonElement? {
        val text = raw.trim()
        if (text.isEmpty()) return null
        if (text.startsWith("{") || text.startsWith("[") || text.startsWith("\"")) {
            return runCatching { json.parseToJsonElement(text) }.getOrNull()
        }
        return JsonPrimitive(text)
    }
}
