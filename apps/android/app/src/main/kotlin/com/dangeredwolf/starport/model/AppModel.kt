package com.dangeredwolf.starport.model

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.system.Os
import com.dangeredwolf.starport.StarportApp
import com.dangeredwolf.starport.edits.Drafts
import com.dangeredwolf.starport.edits.WorkingCopies
import com.dangeredwolf.starport.transfers.TransferCenter
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.launch

class AppModel(val context: Context) {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    val folder = File(context.filesDir, "Starport").apply { mkdirs() }

    init {
        // Where files wait that cannot go from one server to another directly. Android has no place for that.
        Os.setenv("TMPDIR", context.cacheDir.path, true)
        Core.prepare(context)
    }

    private val networks = MutableSharedFlow<Unit>(extraBufferCapacity = 1)

    /** Something about the network changed, so what did not work may work now. */
    val networkChanges: SharedFlow<Unit> = networks.asSharedFlow()

    val preferences = Preferences(context, folder)
    val vault = Vault(context)
    val certificates = TrustedCertificates(folder)
    val servers = ServerList(folder)
    val keys = KeyChain(vault)
    val dialogs = QuestionCenter()
    val permissions = Permissions(context)
    val localNetwork = LocalNetwork(permissions)

    /** Those that the user has opened. */
    val connections = Connections(this, dialogs)

    /** For what goes on without the user, who is not to be bothered by it. */
    private val quiet = Connections(this, SilentDialogs)
    private val center = lazy { TransferCenter(this) }

    /** What there was before goes on as soon as somebody asks for this. For the main thread. */
    val transfers by center
    internal val transfersIfAny: TransferCenter? get() = if (center.isInitialized()) center.value else null
    val edits = WorkingCopies(this)
    val drafts = Drafts(File(folder, "Drafts"))

    fun all(action: (Connection) -> Unit) {
        connections.all.value.forEach(action)
        connections.sudo?.let(action)
        quiet.all.value.forEach(action)
    }

    /**
     * For use in the background. If the user is logged in already, then so is this, even when the password
     * was not to be remembered.
     */
    fun background(server: SavedServer): Connection =
        connections.all.value.firstOrNull { it.session.isEstablished() && it.server.isSameConnection(server) }
            ?: quiet.reopen(server)

    /**
     * Dead connections look fine until used, and then take time to be noticed. So replace them when there is
     * reason to think that they are dead.
     */
    fun watchNetwork() {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        manager.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            private var last: Network? = manager.activeNetwork

            override fun onAvailable(network: Network) {
                if (network == last) return
                last = network
                scope.launch {
                    connections.networkChanged()
                    quiet.networkChanged()
                    networks.tryEmit(Unit)
                }
            }

            override fun onLost(network: Network) {
                last = null
            }
        })
    }
}

val Context.app: AppModel get() = StarportApp.instance.model
