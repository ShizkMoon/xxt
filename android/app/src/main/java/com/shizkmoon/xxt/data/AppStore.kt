//! 本机设置、连接配置与 Keystore 加密的 API key 存储。

package com.shizkmoon.xxt.data

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

enum class ThemeMode { SYSTEM, LIGHT, DARK }

class Connection(val serverUrl: String, val apiKey: String) {
    override fun toString(): String = "Connection(serverUrl=$serverUrl)"
}

data class AppState(
    val connection: Connection? = null,
    val profileId: Long? = null,
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    val dynamicColor: Boolean = true,
)

private class SecretVault {
    private val alias = "xxt_api_key_v1"
    private val transformation = "AES/GCM/NoPadding"

    private fun keyStore(): KeyStore =
        KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    private fun getOrCreateKey(): SecretKey {
        val store = keyStore()
        (store.getKey(alias, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        val spec = KeyGenParameterSpec.Builder(
            alias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setUserAuthenticationRequired(false)
            .build()
        generator.init(spec)
        return generator.generateKey()
    }

    fun encrypt(plain: String): String {
        val cipher = Cipher.getInstance(transformation)
        cipher.init(Cipher.ENCRYPT_MODE, getOrCreateKey())
        val iv = cipher.iv
        val ciphertext = cipher.doFinal(plain.toByteArray(Charsets.UTF_8))
        val combined = ByteArray(iv.size + ciphertext.size)
        System.arraycopy(iv, 0, combined, 0, iv.size)
        System.arraycopy(ciphertext, 0, combined, iv.size, ciphertext.size)
        return Base64.encodeToString(combined, Base64.NO_WRAP)
    }

    fun decrypt(encoded: String): String? = runCatching {
        val combined = Base64.decode(encoded, Base64.NO_WRAP)
        require(combined.size > 12)
        val iv = combined.copyOfRange(0, 12)
        val ciphertext = combined.copyOfRange(12, combined.size)
        val key = keyStore().getKey(alias, null) as SecretKey
        val cipher = Cipher.getInstance(transformation)
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, iv))
        String(cipher.doFinal(ciphertext), Charsets.UTF_8)
    }.getOrNull()
}

class AppStore(context: Context) {
    private val prefs = context.getSharedPreferences("xxt_state", Context.MODE_PRIVATE)
    private val vault = SecretVault()
    private val _state = MutableStateFlow(load())
    val state: StateFlow<AppState> = _state.asStateFlow()

    private fun load(): AppState {
        val url = prefs.getString(KEY_URL, null)
        val encryptedKey = prefs.getString(KEY_KEY, null)
        val profile = prefs.getLong(KEY_PROFILE, -1L).takeIf { it >= 0 }
        val apiKey = encryptedKey?.let { vault.decrypt(it) }
        val connection = if (!url.isNullOrBlank() && !apiKey.isNullOrBlank() && profile != null) {
            Connection(url, apiKey)
        } else {
            null
        }
        val theme = prefs.getString(KEY_THEME, ThemeMode.SYSTEM.name)
            ?.let { runCatching { ThemeMode.valueOf(it) }.getOrNull() } ?: ThemeMode.SYSTEM
        return AppState(
            connection = connection,
            profileId = if (connection != null) profile else null,
            themeMode = theme,
            dynamicColor = prefs.getBoolean(KEY_DYNAMIC, true),
        )
    }

    @Synchronized
    fun saveConnection(serverUrl: String, apiKey: String, profileId: Long) {
        val encrypted = vault.encrypt(apiKey)
        prefs.edit()
            .putString(KEY_URL, serverUrl)
            .putString(KEY_KEY, encrypted)
            .putLong(KEY_PROFILE, profileId)
            .commit()
        _state.update {
            it.copy(connection = Connection(serverUrl, apiKey), profileId = profileId)
        }
    }

    @Synchronized
    fun clearConnection() {
        prefs.edit()
            .remove(KEY_URL)
            .remove(KEY_KEY)
            .remove(KEY_PROFILE)
            .commit()
        _state.update { it.copy(connection = null, profileId = null) }
    }

    fun setProfile(profileId: Long) {
        prefs.edit().putLong(KEY_PROFILE, profileId).apply()
        _state.update { it.copy(profileId = profileId) }
    }

    fun setThemeMode(mode: ThemeMode) {
        prefs.edit().putString(KEY_THEME, mode.name).apply()
        _state.update { it.copy(themeMode = mode) }
    }

    fun setDynamicColor(enabled: Boolean) {
        prefs.edit().putBoolean(KEY_DYNAMIC, enabled).apply()
        _state.update { it.copy(dynamicColor = enabled) }
    }

    private companion object {
        const val KEY_URL = "server_url"
        const val KEY_KEY = "api_key_enc"
        const val KEY_PROFILE = "profile_id"
        const val KEY_THEME = "theme_mode"
        const val KEY_DYNAMIC = "dynamic_color"
    }
}
