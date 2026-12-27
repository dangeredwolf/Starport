package com.dangeredwolf.starport.model

import android.util.Log
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.SecretPurpose
import com.dangeredwolf.starport.core.SshKey
import com.dangeredwolf.starport.core.SshKeyInfo
import com.dangeredwolf.starport.core.SshKeyKind
import com.dangeredwolf.starport.core.SshKeys
import com.dangeredwolf.starport.core.describeSshKey
import com.dangeredwolf.starport.core.generateSshKey
import java.util.UUID
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.serialization.Serializable

@Serializable
data class PrivateKey(
    val id: String = UUID.randomUUID().toString(),
    /** Unique, shown to the user in key lists and prompts. */
    val name: String,
    /** In OpenSSH's format, or another one that the core can read. May be locked with a passphrase. */
    val text: String,
    val created: Long = System.currentTimeMillis(),
) {
    /** What can be said about it without unlocking it. */
    val info: SshKeyInfo? by lazy { runCatching { describeSshKey(text) }.getOrNull() }

    val kind: String
        get() = listOfNotNull(
            info?.public?.algorithm, localized(R.string.locked_with_a_passphrase).takeIf { info?.isLocked == true },
        ).joinToString(", ")
}

/**
 * The keys to log in to SSH servers with. There is no `~/.ssh` here to find them in. Changes take a
 * moment, so they are not for the main thread.
 */
class KeyChain(private val vault: Vault) {
    /** Always up to date, also for whoever is already using it. */
    val ring = SshKeys()
    private val state = MutableStateFlow(emptyList<PrivateKey>())
    val keys: StateFlow<List<PrivateKey>> = state.asStateFlow()

    init {
        show(
            vault.names(PREFIX).mapNotNull { name ->
                runCatching { vault[name]?.let { json.decodeFromString<PrivateKey>(it) } }
                    .onFailure { Log.e("Starport", "Cannot read an SSH key", it) }.getOrNull()
            }
        )
    }

    private fun show(keys: List<PrivateKey>) {
        val sorted = keys.sortedBy { it.created }
        ring.replace(sorted.map { SshKey(it.id, it.name, it.text) })
        state.value = sorted
    }

    fun generate(name: String, kind: SshKeyKind = SshKeyKind.ED25519): PrivateKey {
        val free = freeName(name)
        return keep(PrivateKey(name = free, text = generateSshKey(free, kind)))
    }

    /** Adds a key from elsewhere. Fails if it is not one. */
    fun add(text: String, name: String): PrivateKey {
        val tidy = text.trim() + "\n"
        keys.value.firstOrNull { it.text == tidy }?.let { return it }
        describeSshKey(tidy)
        return keep(PrivateKey(name = freeName(name), text = tidy))
    }

    fun rename(key: PrivateKey, name: String) {
        if (name.isNotBlank() && name.trim() != key.name) keep(key.copy(name = freeName(name, key)))
    }

    @Synchronized
    fun remove(key: PrivateKey) {
        vault[PREFIX + key.id] = null
        vault[SecretPurpose.HeldKey(key.id).key] = null
        show(keys.value.filter { it.id != key.id })
    }

    @Synchronized
    private fun keep(key: PrivateKey): PrivateKey {
        vault[PREFIX + key.id] = json.encodeToString(key)
        show(keys.value.filter { it.id != key.id } + key)
        return key
    }

    private fun freeName(wanted: String, except: PrivateKey? = null): String {
        val taken = keys.value.filter { it.id != except?.id }.map { it.name }
        val base = wanted.trim().ifEmpty { localized(R.string.default_key_name) }
        return if (base !in taken) base else generateSequence(2) { it + 1 }.map { "$base $it" }.first { it !in taken }
    }

    private companion object {
        const val PREFIX = "key "
    }
}
