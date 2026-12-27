package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.core.Listing
import com.dangeredwolf.starport.core.Session
import com.dangeredwolf.starport.core.SshSetup
import com.dangeredwolf.starport.core.TransferEnd
import com.dangeredwolf.starport.core.TransferServer
import java.io.File
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Something that was changed on a server, by our own doing. */
sealed interface Change {
    val server: SavedServer

    /** There is something new in this folder, or something is gone. */
    data class Folder(override val server: SavedServer, val folder: ServerPath) : Change
    data class Moved(
        override val server: SavedServer, val old: ServerPath, val new: ServerPath, val isFolder: Boolean,
    ) : Change {
        /** Where a file is now, if this makes a difference. */
        fun newPlace(file: ServerPath): ServerPath? =
            if (concernsFile(file, old, isFolder)) file.moved(old, new) else null
    }
    data class Gone(override val server: SavedServer, val path: ServerPath, val isFolder: Boolean) : Change {
        fun removesFile(file: ServerPath): Boolean = concernsFile(file, path, isFolder)
    }

    /** An S3 object and the folder with the same name have independent working copies. */
    fun concernsFile(file: ServerPath, path: ServerPath, isFolder: Boolean): Boolean {
        if (!server.kind.isS3) return file.isInside(path)
        return if (isFolder) file != path && file.isInside(path) else file == path
    }
}

/** A server in use, shared by everything that shows it. Stays until the user disconnects. */
class Connection(
    server: SavedServer, private val app: AppModel, val dialogs: Dialogs,
    private val elevated: Session? = null,
    /** Whether the user has opened it. Otherwise, it is only there for transfers, and nobody gets to see it. */
    private val isOpened: Boolean = true,
) {
    /** Its name and the folder where it opens may change while it is in use. */
    @Volatile
    var server: SavedServer = server
        private set
    private val established = MutableStateFlow(elevated != null)

    /**
     * Whether the server has answered yet. The core reconnects by itself, so this is not about any
     * particular connection.
     */
    val isEstablished: StateFlow<Boolean> = established.asStateFlow()

    /** The same server as root. It stays separate, and nobody gets it without asking for it. */
    fun elevated(session: Session) = Connection(server, app, dialogs, session)

    val isElevated: Boolean get() = elevated != null
    val canElevate: Boolean get() = !isElevated && server.kind == SavedServer.Kind.SFTP

    /** There is no reason to suggest sudo before the server has refused something. */
    val offersSudo: Boolean get() = canElevate && session.wasDenied()

    val session = elevated ?: Session(
        server.serverAddress,
        app.servers.known,
        SshSetup.Own(File(app.folder, "known_hosts").path, app.keys.ring),
        Questions(this, app),
    )

    /** What was made of the latest listing of each folder. The core knows which ones are still good. */
    private class Known(val revision: ULong, val items: List<FileItem>)

    private val known = ConcurrentHashMap<ServerPath, Known>()

    /** The server let us in, for the first time. */
    internal fun established() {
        established.value = true
        // Some of it may have been waiting for a password.
        if (dialogs === SilentDialogs || !isOpened) return
        app.edits.syncAll(server)
        app.transfersIfAny?.connected(this)
    }

    /** Not if a server on the way there was changed. */
    internal fun leadsTo(server: SavedServer): Boolean =
        this.server.isSameConnection(server) && session.leadsTo(server.serverAddress, app.servers.known)

    /** Takes on what makes no difference to the connection. */
    internal fun update(server: SavedServer) {
        if (server.isSameConnection(this.server)) this.server = server
    }

    /** Where to start, which for some servers takes asking them. */
    suspend fun startFolder(folder: String = server.folder): ServerPath {
        if (!folder.startsWith("/")) app.localNetwork.allow(app.servers.entrance(server), dialogs)
        return cancellable { ServerPath(session.startFolder(folder, it)) }
    }

    /**
     * Whether this is the list of buckets or shares. They are managed elsewhere, and there are no files next
     * to them, so nothing can be changed there.
     */
    fun isTopList(folder: ServerPath): Boolean = server.kind.hasTopList && folder.isRoot

    /**
     * Not older than `age` milliseconds, nor from before something was changed there. Without an `age`, it
     * is whatever there is.
     */
    fun lastKnownContents(folder: ServerPath, age: Long? = null): List<FileItem>? {
        val listing = if (age == null) session.known(folder.remote) else session.recent(folder.remote, age.toULong())
        if (listing == null && age == null) known.remove(folder)
        return listing?.let { items(folder, it) }
    }

    /**
     * Asks the server. Anybody else already waiting for the same folder shares the answer, unless it has to
     * be `fresh` because something was just changed.
     *
     * If the caller is cancelled, the listing may still finish on its own, as stopping it would cost a
     * connection.
     */
    suspend fun contents(folder: ServerPath, fresh: Boolean = false): List<FileItem> {
        app.localNetwork.allow(app.servers.entrance(server), dialogs)
        val listing = cancellable { session.contents(folder.remote, fresh, it) }
        return withContext(Dispatchers.Default) { items(folder, listing) }
    }

    private fun items(folder: ServerPath, listing: Listing): List<FileItem> = listing.use {
        val revision = it.revision()
        known[folder]?.takeIf { last -> last.revision == revision }?.let { last -> return last.items }
        val items = it.entries().map { entry -> FileItem(folder, entry) }
        known.compute(folder) { _, last ->
            if (last != null && last.revision > revision) last else Known(revision, items)
        }
        items
    }

    /** The folder of the vault that `path` is in, unless that is locked. */
    fun openVault(path: ServerPath): ServerPath? = session.openVault(path.remote)?.let { ServerPath(it) }

    fun lockVault(folder: ServerPath) {
        session.lockVault(folder.remote)
        // Nobody should find in here what they need a password for elsewhere.
        known.keys.removeIf { it.isInside(folder) }
    }

    /** Call after changing what is in `folder`. */
    fun changed(folder: ServerPath) = app.connections.tell(Change.Folder(server, folder))

    /** Call after `path` was deleted. */
    fun gone(path: ServerPath, isFolder: Boolean) = app.connections.tell(Change.Gone(server, path, isFolder))

    /** Call after renaming or moving something. */
    fun moved(old: ServerPath, new: ServerPath, isFolder: Boolean) =
        app.connections.tell(Change.Moved(server, old, new, isFolder))

    /** Ends what is going on. Not for use afterwards. */
    fun close() {
        // Finished transfers still refer to this, so it will not go away by itself.
        session.disconnect()
    }
}

class Connections(private val app: AppModel, private val dialogs: Dialogs) {
    private val state = MutableStateFlow(emptyList<Connection>())
    val all: StateFlow<List<Connection>> = state.asStateFlow()

    /** What sudo mode uses while it is on. It is not one of the others, so that only those get it who mean it. */
    @Volatile
    var sudo: Connection? = null
        internal set

    fun sudo(server: SavedServer): Connection? = sudo?.takeIf { it.server.isSameConnection(server) }

    private val events = MutableSharedFlow<Change>(extraBufferCapacity = 1000)
    val changes: SharedFlow<Change> = events.asSharedFlow()

    init {
        app.scope.launch {
            app.servers.servers.collect { servers -> servers.forEach { this@Connections[it.id]?.update(it) } }
        }
    }

    fun tell(change: Change) {
        // However it was changed, those who do not listen have old listings by now.
        app.all { connection ->
            if (!connection.server.isSameConnection(change.server)) return@all
            when (change) {
                is Change.Folder -> connection.session.changed(change.folder.remote)
                is Change.Gone -> connection.session.gone(change.path.remote)
                is Change.Moved -> {
                    connection.session.gone(change.old.remote)
                    connection.session.changed(change.new.parent.remote)
                }
            }
        }
        app.edits.follow(change)
        app.servers.follow(change)
        events.tryEmit(change)
    }

    operator fun get(id: String): Connection? = all.value.firstOrNull { it.server.id == id }

    /** The connection to `server`, which is not contacted until it is asked for something. */
    @Synchronized
    fun open(server: SavedServer): Connection {
        this[server.id]?.let { existing ->
            // Where it starts is no reason to stop what is going on.
            if (existing.leadsTo(server)) return existing.apply { update(server) }
            close(existing)
        }
        val connection = Connection(server, app, dialogs)
        state.value += connection
        return connection
    }

    /**
     * The connection for something that was opened before, however long ago. Makes one if the user has
     * disconnected, as saving a file is asking for it to be on the server.
     */
    @Synchronized
    fun reopen(server: SavedServer): Connection {
        all.value.firstOrNull { it.leadsTo(server) }?.let { return it }
        app.servers.servers.value.firstOrNull { it.isSameConnection(server) }?.let { return open(it) }
        // The address in the list was changed. This is still for the old one.
        val isTaken = app.servers[server.id] != null || this[server.id] != null
        return open(if (isTaken) server.copy(id = UUID.randomUUID().toString()) else server)
    }

    /** The one to a server that a transfer is about, if it is open. */
    internal fun to(server: TransferServer): Connection? =
        this[server.id] ?: all.value.firstOrNull { it.server.serverAddress.isSameConnection(server.address) }

    /**
     * How to get to a server that something is still to be sent to, or to be fetched from. If the user has not
     * opened it, it does not show up anywhere. Nothing if the server is not saved any more.
     */
    @Synchronized
    internal fun forTransfers(server: TransferServer): TransferEnd? {
        val saved = app.servers.of(server) ?: return null
        val open = this[saved.id] ?: to(server)
        val connection = open ?: Connection(saved, app, dialogs, isOpened = false)
        return TransferEnd(app.servers.reference(connection.server), connection.session, open == null)
    }

    @Synchronized
    fun close(connection: Connection) {
        if (connection !in state.value) return
        state.value -= connection
        app.transfersIfAny?.disconnected(connection)
        connection.close()
    }

    fun networkChanged() = all.value.forEach { it.session.networkChanged() }
}
