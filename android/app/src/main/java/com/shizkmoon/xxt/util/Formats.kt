//! 时间与字节数的展示格式。

package com.shizkmoon.xxt.util

import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale

object Formats {
    private val dateTime = DateTimeFormatter.ofPattern("MM-dd HH:mm", Locale.CHINA)
        .withZone(ZoneId.systemDefault())

    fun epochMillis(value: Long?): Long? = when {
        value == null || value <= 0 -> null
        value < 10_000_000_000L -> value * 1000
        else -> value
    }

    fun time(value: Long?): String = epochMillis(value)?.let {
        dateTime.format(Instant.ofEpochMilli(it))
    } ?: "—"

    fun bytes(value: Long): String = when {
        value < 1024 -> "$value B"
        value < 1024 * 1024 -> String.format(Locale.CHINA, "%.1f KB", value / 1024.0)
        else -> String.format(Locale.CHINA, "%.1f MB", value / 1024.0 / 1024.0)
    }
}
