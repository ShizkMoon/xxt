//! 服务器地址规范化与拒绝规则的 JVM 单测。

package com.shizkmoon.xxt.util

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class ServerUrlTest {
    @Test
    fun addsHttpsWhenSchemeMissing() {
        val url = ServerUrl.normalize("xxt.example.com")
        assertEquals("https", url.scheme)
        assertEquals("xxt.example.com", url.host)
        assertEquals("https://xxt.example.com", ServerUrl.display(url))
    }

    @Test
    fun keepsReverseProxyPrefixAndDropsTrailingSlashInDisplay() {
        val url = ServerUrl.normalize("https://example.com/xxt/")
        assertEquals("/xxt", url.encodedPath)
        assertEquals("https://example.com/xxt", ServerUrl.display(url))
    }

    @Test
    fun acceptsHttpForLocalNetwork() {
        val url = ServerUrl.normalize("http://192.168.1.8:8080/xxt")
        assertEquals("http", url.scheme)
        assertEquals(8080, url.port)
        assertEquals("/xxt", url.encodedPath)
    }

    @Test
    fun rejectsUnsupportedScheme() {
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("ftp://example.com") }
    }

    @Test
    fun rejectsCredentialsQueryAndFragment() {
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("https://user:pass@example.com") }
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("https://example.com/?a=1") }
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("https://example.com/#frag") }
    }

    @Test
    fun rejectsBlankAndMalformedInput() {
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("   ") }
        assertThrows(IllegalArgumentException::class.java) { ServerUrl.normalize("http://") }
    }
}
