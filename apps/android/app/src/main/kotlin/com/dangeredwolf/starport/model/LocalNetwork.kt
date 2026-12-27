package com.dangeredwolf.starport.model

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.NetworkRequest
import android.os.Build
import androidx.core.content.ContextCompat
import java.net.InetAddress
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/** For work that needs a network. Any will do, as servers may be where there is no internet. */
fun anyNetwork(): NetworkRequest = NetworkRequest.Builder().clearCapabilities().build()

/** Has Android ask the user for something, through whatever is on screen. */
class Permissions(private val context: Context) {
    class Request(val permission: String) {
        internal val answer = CompletableDeferred<Unit>()
        fun answered() = answer.complete(Unit)
    }

    private val turn = Mutex()
    private val state = MutableStateFlow<Request?>(null)
    val open: StateFlow<Request?> = state.asStateFlow()

    fun has(permission: String) =
        ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED

    /** Returns whether it is allowed. Android decides whether there is anything to ask. */
    suspend fun ask(permission: String): Boolean = turn.withLock {
        if (has(permission)) return true
        val request = Request(permission)
        state.value = request
        try {
            request.answer.await()
        } finally {
            state.value = null
        }
        has(permission)
    }
}

/** From Android 17 on, servers nearby are out of reach unless the user allows it. */
class LocalNetwork(private val permissions: Permissions) {
    val isAllowed: Boolean
        get() = Build.VERSION.SDK_INT < 37 || permissions.has(Manifest.permission.ACCESS_LOCAL_NETWORK)

    /** Asks if there is somebody to ask, and only for servers that need it. */
    suspend fun allow(host: String?, dialogs: Dialogs) {
        if (host == null || isAllowed || dialogs === SilentDialogs || Build.VERSION.SDK_INT < 37) return
        if (withContext(Dispatchers.IO) { isLocal(host) }) {
            permissions.ask(Manifest.permission.ACCESS_LOCAL_NETWORK)
        }
    }

    companion object {
        /** Takes a moment, as names have to be looked up. */
        fun isLocal(host: String): Boolean = looksLocal(host) || runCatching {
            InetAddress.getAllByName(host).any { it.isNearby() }
        }.getOrDefault(false)

        /** By the name alone. */
        fun looksLocal(host: String): Boolean {
            val name = host.lowercase().trimEnd('.')
            if (name == "localhost") return false
            if (name.endsWith(".local") || name.endsWith(".lan") || name.endsWith(".home.arpa")) return true
            if (name.none { it == '.' || it == ':' }) return true
            val isAddress = ':' in name || name.all { it.isDigit() || it == '.' }
            return isAddress && runCatching { InetAddress.getByName(name).isNearby() }.getOrDefault(false)
        }

        private fun InetAddress.isNearby(): Boolean = isSiteLocalAddress || isLinkLocalAddress || address.let {
            // Private ones of IPv6, and those that providers and VPNs use, which Android counts as nearby too.
            if (it.size == 16) it[0].toInt() and 0xfe == 0xfc
            else it[0].toInt() == 100 && it[1].toInt() and 0xc0 == 64
        }
    }
}
