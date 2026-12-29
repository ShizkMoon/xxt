//! 验证答案输入解析的 JVM 单测。

package com.shizkmoon.xxt.data

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AnswerInputTest {
    private val json = Json

    @Test
    fun blankReturnsNull() {
        assertNull(AnswerInput.parse("   ", json))
    }

    @Test
    fun plainTextIsTrimmedJsonString() {
        val parsed = AnswerInput.parse("  12 34 ", json)
        assertEquals(JsonPrimitive("12 34"), parsed)
    }

    @Test
    fun objectAndArrayAreParsedAsStructuredJson() {
        val obj = AnswerInput.parse("""{"points":[1,2]}""", json)
        assertTrue(obj is JsonObject)
        val points = (obj as JsonObject)["points"] as JsonArray
        assertEquals(2, points.size)
        val arr = AnswerInput.parse("[1,2,3]", json)
        assertTrue(arr is JsonArray)
        assertEquals(3, (arr as JsonArray).size)
    }

    @Test
    fun quotedTextIsParsedAsString() {
        val quoted = Char(34).toString() + "hello" + Char(34)
        val parsed = AnswerInput.parse(quoted, json)
        assertEquals("hello", parsed?.jsonPrimitive?.content)
    }

    @Test
    fun malformedStructuredInputReturnsNullInsteadOfThrowing() {
        val malformed = "{" + Char(34) + "x" + Char(34) + ":"
        assertNull(AnswerInput.parse(malformed, json))
        assertNull(AnswerInput.parse("[1,", json))
    }
}
