package com.dangeredwolf.starport.documents

import android.app.AuthenticationRequiredException
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.res.AssetFileDescriptor
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.OperationCanceledException
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.util.Log
import android.webkit.MimeTypeMap
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Change
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileKinds
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.app
import com.dangeredwolf.starport.model.errorKind
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.isFolder
import com.dangeredwolf.starport.model.isTransient
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.makeFolder
import com.dangeredwolf.starport.model.reason
import com.dangeredwolf.starport.model.rename
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.select
import com.dangeredwolf.starport.transfers.Staging
import com.dangeredwolf.starport.ui.MainActivity
import java.io.File
import java.io.FileNotFoundException
import java.time.Instant
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout

/**
 * Shows servers in Android's file picker and the Files app, so that every app can open and save files there.
 * Android calls this on threads of its own, which may wait for the server.
 *
 * Files are known by where they are, so that access to them lasts for as long as they stay there.
 */
class StarportDocuments : DocumentsProvider() {
    private val app: AppModel by lazy { requireContext().app }

    /** What Android calls a file or folder. A server alone stands for the folder that it starts in. */
    private data class Id(val server: String, val path: ServerPath?, val isFolder: Boolean) {
        override fun toString() = if (path == null) server else "$server:${if (isFolder) "d" else "f"}:${path.encoded}"

        companion object {
            fun parse(text: String): Id {
                val parts = text.split(':')
                return when (parts.size) {
                    1 -> Id(text, null, true)
                    3 -> try {
                        Id(parts[0], ServerPath.decode(parts[2]), parts[1] == "d")
                    } catch (_: IllegalArgumentException) {
                        throw missing(text)
                    }
                    else -> throw missing(text)
                }
            }

            private fun missing(text: String) = FileNotFoundException("There is no $text.")
        }
    }

    /** The connection may be shared with servers in the list that only start in another folder. */
    private class Place(
        val server: SavedServer, val connection: Connection, val path: ServerPath, val isFolder: Boolean,
    )

    /** Folders that are being listed for somebody who does not want to wait. */
    private val loading = ConcurrentHashMap<ServerFolder, Job>()
    private val failures = ConcurrentHashMap<ServerFolder, Throwable>()

    private data class ServerFolder(val server: String, val path: ServerPath)

    override fun onCreate(): Boolean = true

    /** Also one that is only in use for now, as files on it can be opened in other apps as well. */
    private fun server(id: String): SavedServer = app.servers[id] ?: app.connections[id]?.server
        ?: throw FileNotFoundException(localized(R.string.starport_no_longer_knows_this_server))

    private suspend fun place(text: String): Place {
        val id = Id.parse(text)
        val server = server(id.server)
        val connection = app.background(server)
        return Place(server, connection, id.path ?: start(server, connection), id.isFolder)
    }

    /** Where a server starts. Remembered, as this is needed all the time. */
    private suspend fun start(server: SavedServer, connection: Connection): ServerPath =
        starts.getOrPut(server.copy(name = "")) { connection.startFolder(server.folder) }

    private fun id(place: Place, item: FileItem) = Id(place.server.id, item.path, item.isFolder).toString()

    /**
     * Runs something that needs a server. Whoever waits for it cannot do so forever, and has to be told in
     * one of the few ways that Android has for this.
     */
    private fun <T> waiting(
        signal: CancellationSignal? = null, limit: Long = 45_000, work: suspend () -> T,
    ): T = try {
        runBlocking {
            val job = coroutineContext[Job]
            signal?.setOnCancelListener { job?.cancel() }
            withTimeout(limit) { work() }
        }
    } catch (error: TimeoutCancellationException) {
        throw FileNotFoundException(localized(R.string.the_server_takes_too_long_to)).initCause(error)
    } catch (error: CancellationException) {
        throw OperationCanceledException()
    } catch (error: FileNotFoundException) {
        throw error
    } catch (error: Exception) {
        throw translate(error)
    }

    /** Declined questions look like cancellation, as there was nobody to ask. */
    private fun needsUser(error: Throwable) = error.isCancellation ||
        error.errorKind == ErrorKind.AUTHENTICATION_FAILED || error.errorKind == ErrorKind.UNTRUSTED

    private fun translate(error: Throwable): Throwable {
        if (needsUser(error)) return AuthenticationRequiredException(error, signIn(null))
        Log.i("Starport", "A document is not available: ${error.errorKind ?: error.javaClass.simpleName}")
        return FileNotFoundException(error.reason).initCause(error)
    }

    /** Opens Starport, where the user can be asked for what is missing. */
    private fun signIn(server: SavedServer?): PendingIntent = PendingIntent.getActivity(
        context, server?.id.hashCode(),
        Intent(context, MainActivity::class.java).setAction(MainActivity.OPEN_SERVER)
            .putExtra(MainActivity.SERVER, server?.id),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    override fun queryRoots(projection: Array<out String>?): Cursor {
        val cursor = MatrixCursor(projection ?: ROOT_COLUMNS)
        cursor.setNotificationUri(requireContext().contentResolver, DocumentsContract.buildRootsUri(authority(requireContext())))
        if (!app.preferences.isProviding) return cursor
        val known = app.servers.known
        for (server in app.servers.servers.value) {
            // Other apps could not have the user confirm that it is them.
            if (server.serverAddress.needsPresence(known)) continue
            val isTopList = server.kind.hasTopList && server.folder.isEmpty()
            cursor.newRow()
                .add(Root.COLUMN_ROOT_ID, server.id)
                .add(Root.COLUMN_DOCUMENT_ID, Id(server.id, null, true).toString())
                .add(Root.COLUMN_TITLE, server.title)
                .add(Root.COLUMN_SUMMARY, server.subtitle.takeIf { it != server.title })
                .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
                .add(
                    Root.COLUMN_FLAGS,
                    Root.FLAG_SUPPORTS_IS_CHILD or if (isTopList) 0 else Root.FLAG_SUPPORTS_CREATE,
                )
        }
        return cursor
    }

    private fun MatrixCursor.add(place: Place, item: FileItem, id: String = id(place, item), name: String = item.name) {
        val connection = place.connection
        val isFixed = connection.isTopList(item.path) || connection.isTopList(item.path.parent)
        var flags = 0
        if (!isFixed) {
            flags = Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME or Document.FLAG_SUPPORTS_MOVE
        }
        if (!item.isFolder) flags = flags or Document.FLAG_SUPPORTS_WRITE
        else if (!connection.isTopList(item.path)) flags = flags or Document.FLAG_DIR_SUPPORTS_CREATE
        // What was changed here is what the user expects to see, whether or not it was uploaded yet.
        val changed = if (item.isFolder) null else {
            app.edits.find(place.server, item.path)?.takeIf { it.isChanged }?.content
        }
        newRow()
            .add(Document.COLUMN_DOCUMENT_ID, id)
            .add(Document.COLUMN_DISPLAY_NAME, name)
            .add(Document.COLUMN_MIME_TYPE, if (item.isFolder) Document.MIME_TYPE_DIR else FileKinds.mimeType(item.name))
            .add(Document.COLUMN_SIZE, if (item.isFolder) null else changed?.length() ?: item.size)
            .add(Document.COLUMN_LAST_MODIFIED, changed?.lastModified() ?: item.modified?.toEpochMilli())
            .add(Document.COLUMN_FLAGS, flags)
    }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor {
        val cursor = MatrixCursor(projection ?: DOCUMENT_COLUMNS)
        val id = Id.parse(documentId)
        val server = server(id.server)
        if (id.path == null) {
            // Android asks for this before it shows anything, so it has to be there right away.
            val place = Place(server, app.background(server), start(server) ?: ServerPath(server.folder.ifEmpty { "/" }), true)
            cursor.add(place, FileItem(place.path, server.title, EntryKind.DIRECTORY), documentId, server.title)
            return cursor
        }
        waiting {
            val place = place(documentId)
            cursor.add(place, item(place), documentId)
        }
        return cursor
    }

    private fun start(server: SavedServer): ServerPath? = starts[server.copy(name = "")]

    /** What is known about something. Links count as what they lead to. */
    private suspend fun item(place: Place): FileItem {
        // Apps ask about what they have open again and again, and not all of them are prepared to wait.
        app.edits.find(place.server, place.path)?.content?.takeIf { !place.isFolder && it.exists() }?.let { copy ->
            val known = place.connection.lastKnownContents(place.path.parent)?.select(place.path, isFolder = false)
            return known?.copy(kind = EntryKind.FILE) ?: FileItem(
                place.path, place.path.displayName, EntryKind.FILE, copy.length(), Instant.ofEpochMilli(copy.lastModified()),
            )
        }
        val entry = entry(place)
        if (entry.kind != EntryKind.SYMLINK) return entry
        return entry.copy(kind = if (place.isFolder) EntryKind.DIRECTORY else EntryKind.FILE)
    }

    /** What the server says, where links are links. This means looking at what is around it. */
    private suspend fun entry(place: Place): FileItem {
        val parent = place.path.parent
        if (place.path.isRoot) return FileItem(place.path, place.server.title, EntryKind.DIRECTORY)
        val select = { items: List<FileItem> -> items.select(place.path, place.isFolder) }
        val known = place.connection.lastKnownContents(parent, age = 10_000)?.let(select)
        return try {
            known ?: select(place.connection.contents(parent))
                ?: throw FileNotFoundException(localized(R.string.is_no_longer_on_the_server, place.path.displayName))
        } catch (error: Exception) {
            // Some folders cannot be listed, although what is in them can be used.
            if (error.errorKind != ErrorKind.PERMISSION_DENIED) throw error
            FileItem(place.path, place.path.displayName, if (place.isFolder) EntryKind.DIRECTORY else EntryKind.FILE)
        }
    }

    /** Whether each link leads to a folder is something that only the server knows. */
    private suspend fun resolve(cursor: LoadingCursor, place: Place, items: List<FileItem>): List<FileItem> {
        var links = 0
        return items.map { item ->
            if (item.kind != EntryKind.SYMLINK) return@map item
            // Every one of them takes a moment.
            val known = folders[place.server.id to item.path]
            val isFolder = known ?: if (++links > 50) false else {
                try {
                    place.connection.session.isFolder(item.path).also { folders[place.server.id to item.path] = it }
                } catch (error: CancellationException) {
                    throw error
                } catch (error: Exception) {
                    // It may be a folder after all, and the next time may be better.
                    if (error.isTransient) cursor.note = DocumentsContract.EXTRA_ERROR to error.reason
                    false
                }
            }
            item.copy(kind = if (isFolder) EntryKind.DIRECTORY else EntryKind.FILE)
        }
    }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor {
        val cursor = LoadingCursor(projection ?: DOCUMENT_COLUMNS)
        cursor.setNotificationUri(
            requireContext().contentResolver, DocumentsContract.buildChildDocumentsUri(authority(requireContext()), parentDocumentId),
        )
        val id = Id.parse(parentDocumentId)
        val server = server(id.server)
        val path = id.path ?: start(server)
        val connection = app.background(server)
        // Android's own app shows that something is going on. Others are not prepared for this.
        val canWait = callingPackage?.contains("documentsui") != true
        if (!canWait) {
            val folder = ServerFolder(server.id, path ?: ServerPath.root)
            failures.remove(folder)?.let { error ->
                // Android only takes this from here, not later on.
                if (needsUser(error)) throw AuthenticationRequiredException(error, signIn(server))
                cursor.note = DocumentsContract.EXTRA_ERROR to error.reason
                return cursor
            }
            val known = path?.let { connection.lastKnownContents(it) }
            val isFresh = path != null && connection.lastKnownContents(path, age = 5_000) != null
            if (!isFresh) load(folder, parentDocumentId, connection, server, id.path)
            cursor.isLoading = !isFresh
            if (known != null) {
                val place = Place(server, connection, path, true)
                waiting { fill(cursor, place, known) }
            }
            return cursor
        }
        waiting {
            val place = place(parentDocumentId)
            val items = connection.lastKnownContents(place.path, age = 2_000) ?: connection.contents(place.path)
            fill(cursor, place, items)
        }
        return cursor
    }

    private suspend fun fill(cursor: LoadingCursor, place: Place, items: List<FileItem>) {
        val shown = if (app.preferences.showsHiddenFiles) items else items.filter { !it.isHidden }
        for (item in resolve(cursor, place, shown)) cursor.add(place, item)
    }

    private fun load(folder: ServerFolder, documentId: String, connection: Connection, server: SavedServer, path: ServerPath?) {
        loading.computeIfAbsent(folder) {
            app.scope.launch(Dispatchers.IO) {
                try {
                    val place = path ?: start(server, connection)
                    connection.contents(place)
                } catch (error: Exception) {
                    failures[folder] = error
                } finally {
                    loading.remove(folder)
                    // Asks for the same again, which is then there.
                    requireContext().contentResolver.notifyChange(
                        DocumentsContract.buildChildDocumentsUri(authority(requireContext()), documentId), null,
                    )
                }
            }
        }
    }

    /** Can say that there is more to come. */
    private class LoadingCursor(columns: Array<out String>) : MatrixCursor(columns) {
        var isLoading = false
        var note: Pair<String, String>? = null

        override fun getExtras() = Bundle().apply {
            putBoolean(DocumentsContract.EXTRA_LOADING, isLoading)
            note?.let { (key, text) -> putString(key, text) }
        }
    }

    override fun getDocumentType(documentId: String): String {
        val id = Id.parse(documentId)
        return if (id.isFolder) Document.MIME_TYPE_DIR else FileKinds.mimeType(id.path!!.displayName)
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String): Boolean {
        val parent = Id.parse(parentDocumentId)
        val child = Id.parse(documentId)
        if (parent.server != child.server) return false
        val folder = parent.path ?: start(server(parent.server)) ?: return waiting {
            isChildDocument(Id(parent.server, place(parentDocumentId).path, true).toString(), documentId)
        }
        // Apps can make up these, and what they were given access to depends on this alone.
        return child.path?.isSurelyInside(folder) ?: false
    }

    override fun findDocumentPath(parentDocumentId: String?, childDocumentId: String): DocumentsContract.Path = waiting {
        val child = place(childDocumentId)
        val start = if (parentDocumentId == null) start(child.server, child.connection) else place(parentDocumentId).path
        if (!child.path.isSurelyInside(start)) throw FileNotFoundException(localized(R.string.that_file_is_outside_this_folder))
        val steps = child.path.ancestry.filter { it.isInside(start) }.map {
            when (it) {
                start -> parentDocumentId ?: child.server.id
                child.path -> childDocumentId
                else -> Id(child.server.id, it, true).toString()
            }
        }
        DocumentsContract.Path(if (parentDocumentId == null) child.server.id else null, steps)
    }

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
        val flags = ParcelFileDescriptor.parseMode(mode)
        val replaces = flags and ParcelFileDescriptor.MODE_TRUNCATE != 0 && flags and ParcelFileDescriptor.MODE_READ_WRITE !=
            ParcelFileDescriptor.MODE_READ_ONLY
        // Large files take their time.
        return waiting(signal, limit = 60 * 60 * 1000) {
            val place = place(documentId)
            val copy = if (replaces) app.edits.prepareToReplace(place.connection, place.path)
            else app.edits.prepare(place.connection, place.path)
            app.edits.open(copy, flags)
        }
    }

    override fun openTypedDocument(
        documentId: String, mimeTypeFilter: String, opts: Bundle?, signal: CancellationSignal?,
    ): AssetFileDescriptor = AssetFileDescriptor(openDocument(documentId, "r", signal), 0, AssetFileDescriptor.UNKNOWN_LENGTH)

    override fun createDocument(parentDocumentId: String, mimeType: String, displayName: String): String = waiting {
        val place = place(parentDocumentId)
        val connection = place.connection
        val name = tidy(displayName, place.path)
        val path = if (mimeType == Document.MIME_TYPE_DIR) makeFolder(place, name) else {
            val empty = File.createTempFile("new", null, requireContext().cacheDir)
            try {
                val target = place.path.child(withExtension(name, mimeType)).remote
                val outcome = try {
                    connection.session.store(empty.path, target, null).run()
                } catch (error: Exception) {
                    if (error.errorKind != ErrorKind.ALREADY_EXISTS) throw error
                    // Takes another name.
                    connection.session.storeCopy(empty.path, target).run()
                }
                ServerPath(outcome.remote ?: target).also { app.edits.created(connection, it, outcome.version) }
            } finally {
                empty.delete()
            }
        }
        connection.changed(place.path)
        Id(place.server.id, path, mimeType == Document.MIME_TYPE_DIR).toString()
    }

    /** What another app wants to call something in a folder, which must not lead out of there. */
    private fun tidy(name: String, folder: ServerPath): String {
        val tidy = Staging.tidy(name)
        if (!folder.child(tidy).isSurelyInside(folder)) throw FileNotFoundException(localized(R.string.that_file_is_outside_this_folder))
        return tidy
    }

    private suspend fun makeFolder(place: Place, name: String): ServerPath {
        for (number in 1..50) {
            val path = place.path.child(if (number == 1) name else "$name ($number)")
            try {
                place.connection.session.makeFolder(path)
                return path
            } catch (error: Exception) {
                if (error.errorKind != ErrorKind.ALREADY_EXISTS) throw error
            }
        }
        throw FileNotFoundException(localized(R.string.already_exists, name))
    }

    /** Apps may leave it out, as they say what kind of file it is. */
    private fun withExtension(name: String, type: String): String {
        val extension = MimeTypeMap.getSingleton().getExtensionFromMimeType(type) ?: return name
        val isGiven = '.' in name.drop(1) || type == "application/octet-stream"
        return if (isGiven) name else "$name.$extension"
    }

    override fun renameDocument(documentId: String, displayName: String): String? =
        move(documentId) { it.path.parent.child(tidy(displayName, it.path.parent)) }

    override fun moveDocument(sourceDocumentId: String, sourceParentDocumentId: String?, targetParentDocumentId: String): String? {
        val target = Id.parse(targetParentDocumentId)
        // Android copies and deletes instead.
        if (target.server != Id.parse(sourceDocumentId).server) throw UnsupportedOperationException()
        return move(sourceDocumentId) { place(targetParentDocumentId).path.child(it.path.name ?: ByteArray(0)) }
    }

    private fun move(documentId: String, target: suspend (Place) -> ServerPath): String? = waiting {
        val place = place(documentId)
        val old = place.path
        val new = target(place)
        if (old == new) return@waiting null
        val kind = if (place.isFolder) EntryKind.DIRECTORY else EntryKind.FILE
        place.connection.session.rename(old, kind, new)
        place.connection.moved(old, new, place.isFolder)
        setOf(old.parent, new.parent).forEach(place.connection::changed)
        revokeDocumentPermission(documentId)
        Id(place.server.id, new, place.isFolder).toString()
    }

    override fun deleteDocument(documentId: String): Unit = waiting(limit = 10 * 60 * 1000) {
        val place = place(documentId)
        // Links are not what they lead to.
        val outcome = place.connection.session.deleteEntry(place.path.remote, entry(place).kind).run()
        outcome.problems.firstOrNull()?.let { throw FileNotFoundException(it.message) }
        place.connection.gone(place.path, place.isFolder)
        place.connection.changed(place.path.parent)
        revokeDocumentPermission(documentId)
    }

    companion object {
        private val starts = ConcurrentHashMap<SavedServer, ServerPath>()
        private val folders = ConcurrentHashMap<Pair<String, ServerPath>, Boolean>()

        private val ROOT_COLUMNS = arrayOf(
            Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_SUMMARY, Root.COLUMN_ICON,
            Root.COLUMN_FLAGS,
        )
        private val DOCUMENT_COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE,
            Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS,
        )

        fun authority(context: Context) = "${context.packageName}.documents"

        /** What to give to other apps. */
        fun uri(context: Context, server: SavedServer, item: FileItem): Uri =
            DocumentsContract.buildDocumentUri(
                authority(context), Id(server.id, item.path, item.isFolder).toString(),
            )

        fun name(uri: Uri): String = Id.parse(DocumentsContract.getDocumentId(uri)).path?.displayName.orEmpty()

        /** The other way round, if it is one of ours. */
        fun find(context: Context, uri: Uri): Pair<SavedServer, ServerPath>? {
            if (uri.authority != authority(context)) return null
            val id = runCatching { Id.parse(DocumentsContract.getDocumentId(uri)) }.getOrNull() ?: return null
            return context.app.servers[id.server]?.let { server -> id.path?.let { server to it } }
        }

        /** The list of servers is not what it was. */
        fun serversChanged(context: Context) =
            context.contentResolver.notifyChange(DocumentsContract.buildRootsUri(authority(context)), null)

        /** For whoever is looking at a folder in another app. */
        fun follow(context: Context, change: Change) {
            val path = when (change) {
                is Change.Folder -> change.folder
                is Change.Moved -> change.old.parent
                is Change.Gone -> change.path.parent
            }
            for (server in context.app.servers.servers.value.filter { it.isSameConnection(change.server) }) {
                val ids = listOfNotNull(
                    Id(server.id, path, true), Id(server.id, null, true).takeIf { starts[server.copy(name = "")] == path },
                )
                for (id in ids) {
                    context.contentResolver.notifyChange(
                        DocumentsContract.buildChildDocumentsUri(authority(context), id.toString()), null,
                    )
                }
            }
        }
    }
}
