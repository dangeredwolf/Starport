package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.JumpChoices
import com.dangeredwolf.starport.core.KnownServer
import com.dangeredwolf.starport.core.PinStore
import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.core.StarportException
import com.dangeredwolf.starport.core.TransferServer
import java.io.File
import java.io.IOException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** With one of them at the place that another has now. */
fun List<SavedServer>.moving(id: String, index: Int): List<SavedServer> {
    val server = firstOrNull { it.id == id } ?: return this
    return filter { it.id != id }.toMutableList().apply { add(index.coerceIn(0, size), server) }
}

/** The servers that the user has saved, and the folders that are pinned below them. */
class ServerList(folder: File) {
    private val file = File(folder, "Servers.json")
    private val state = MutableStateFlow(file.readSaved<List<SavedServer>>().orEmpty())
    val servers: StateFlow<List<SavedServer>> = state.asStateFlow()

    private val pins = PinStore(folder.path)
    private val pinnedState = MutableStateFlow(readPins())

    /** By the identity of their server. */
    val pinned: StateFlow<Map<String, List<ServerPath>>> = pinnedState.asStateFlow()

    private fun readPins() = servers.value.associate { it.id to pins.folders(it.id).map(::ServerPath) }

    operator fun get(id: String): SavedServer? = servers.value.firstOrNull { it.id == id }

    /** For whatever may lead through some of them. */
    val known: List<KnownServer>
        get() = servers.value.map { KnownServer(it.id, it.title, it.serverAddress, it.requiresPresence) }

    /** What to choose from for the way to `server`. */
    fun jumpChoices(server: SavedServer) = JumpChoices(server.id, server.serverAddress.jumps, known, true)

    /** What the user calls the servers on the way to `server`, up to that one. `null` if there are none. */
    fun route(server: SavedServer): String? {
        val address = server.serverAddress
        if (address.jumps.isEmpty() || server.host.isEmpty()) return null
        return try {
            (address.route(known) + server.title).joinToString(" → ")
        } catch (_: StarportException) {
            null
        }
    }

    /**
     * The host that this device connects to by itself, be it that of `server` or one on the way there. `null`
     * if that was removed from the list.
     */
    fun entrance(server: SavedServer): String? {
        var first = server
        val seen = mutableSetOf<String>()
        while (seen.add(first.id)) {
            val jump = first.serverAddress.jumps.firstOrNull() ?: return first.host
            first = get(jump.server ?: return jump.host) ?: return null
        }
        return first.host
    }

    /** The server of a transfer as it is now, which may have another address. Nothing if it was removed since. */
    internal fun of(server: TransferServer): SavedServer? =
        if (server.id.isEmpty()) SavedServer.from(server) else this[server.id]

    /** What transfers remember a server by. Those that are not saved have no identity. */
    internal fun reference(server: SavedServer) =
        TransferServer(if (this[server.id] == null) "" else server.id, server.title, server.serverAddress)


    /**
     * Where an address leads, such as `sftp://example.com/var/www`. Takes the rest from a saved server, if
     * one goes by that address.
     */
    fun serverFor(address: String): SavedServer? {
        val server = SavedServer.from(address) ?: return null
        // Without a user, an address says nothing about who to log in as.
        val sought = server.serverAddress
        val known = servers.value.firstOrNull { sought.means(it.serverAddress) } ?: return server
        return server.copy(
            id = known.id, name = known.name, user = known.user, region = known.region, sshKey = known.sshKey,
            through = known.through, icon = known.icon, iconColor = known.iconColor,
            requiresPresence = known.requiresPresence,
        )
    }

    /**
     * To be asked before a server that is in the list is saved with other details, or removed if there are none.
     * If this has to do with whether the user must confirm that it is them, they have to do so now. Returns
     * whether to go on.
     */
    suspend fun mayChange(id: String, replacement: SavedServer?, dialogs: Dialogs): Boolean {
        val current = this[id] ?: return true
        val isLost = current.losesGuard(replacement)
        val isNew = !current.requiresPresence && replacement?.requiresPresence == true
        if (!isLost && !isNew) return true
        return when (dialogs.confirmPresence(current, isConnecting = false)) {
            Presence.CONFIRMED -> true
            Presence.DECLINED -> false
            // Nobody could connect like that. Without this, there would be no way out of it.
            Presence.UNAVAILABLE -> isLost || throw IOException(localized(R.string.set_up_a_screen_lock_first))
        }
    }

    /** Adds the server, or updates the one with the same identity. */
    fun save(server: SavedServer) = change { servers ->
        if (servers.any { it.id == server.id }) servers.map { if (it.id == server.id) server else it }
        else servers + server
    }

    @Synchronized
    fun remove(id: String) {
        change { servers -> servers.filter { it.id != id } }
        pins.forget(id)
        pinnedState.value = readPins()
    }

    /** To the place that another server has now. */
    @Synchronized
    fun move(id: String, index: Int) {
        if (servers.value.moving(id, index) != servers.value) change { it.moving(id, index) }
    }

    fun isPinned(server: SavedServer, folder: ServerPath): Boolean = folder in pinned.value[server.id].orEmpty()

    /** Also saves the server if it was only in use for now, or there would be nothing to pin it to. */
    @Synchronized
    fun pin(server: SavedServer, folder: ServerPath) {
        if (this[server.id] == null) save(server)
        pins.pin(server.id, folder.remote)
        pinnedState.value = readPins()
    }

    @Synchronized
    fun unpin(server: SavedServer, folder: ServerPath) {
        pins.unpin(server.id, folder.remote)
        pinnedState.value = readPins()
    }

    /** Pins stay with what was moved. The server may be in the list under several names. */
    @Synchronized
    fun follow(change: Change) {
        if (change !is Change.Moved) return
        // On S3, there may be a folder with the same name as a file, which stays where it is.
        if (!change.isFolder && change.server.kind.isS3) return
        servers.value.filter { it.isSameConnection(change.server) }
            .forEach { pins.moved(it.id, change.old.remote, change.new.remote) }
        pinnedState.value = readPins()
    }

    @Synchronized
    private fun change(edit: (List<SavedServer>) -> List<SavedServer>) {
        val updated = edit(state.value)
        file.writeSafely(json.encodeToString(updated))
        state.value = updated
    }
}
