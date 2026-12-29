package com.dangeredwolf.starport.ui

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Parcelable
import android.os.PersistableBundle
import android.view.DragEvent
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.FileProvider
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.Existing
import com.dangeredwolf.starport.core.HashAlgorithm
import com.dangeredwolf.starport.core.Hashing
import com.dangeredwolf.starport.core.ModeEdit
import com.dangeredwolf.starport.core.StarportException
import com.dangeredwolf.starport.core.localName
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.edits.TextFormat
import com.dangeredwolf.starport.edits.WorkingCopy
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileKinds
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.createVault
import com.dangeredwolf.starport.model.errorKind
import com.dangeredwolf.starport.model.isFolder
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.link
import com.dangeredwolf.starport.model.makeFolder
import com.dangeredwolf.starport.model.modes
import com.dangeredwolf.starport.model.nameOrCount
import com.dangeredwolf.starport.model.rename
import com.dangeredwolf.starport.model.resolve
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.separate
import com.dangeredwolf.starport.model.setModes
import com.dangeredwolf.starport.model.symlink
import com.dangeredwolf.starport.transfers.Staging
import java.io.File
import java.io.IOException
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

class FileActions(private val stage: Stage, private val model: FolderModel, private val context: Context, private val nav: Navigator) {
    /** Something that the user has to say more about first. */
    sealed interface Prompt {
        data object NewFolder : Prompt
        data object NewSymlink : Prompt
        data object NewVault : Prompt
        data object NewFile : Prompt
        data class Rename(val item: FileItem) : Prompt
        data class Permissions(val items: List<FileItem>, val edit: ModeEdit) : Prompt
        data class Delete(val items: List<FileItem>) : Prompt
        data class Move(val items: List<FileItem>) : Prompt
        /** To another server. */
        data class Copy(val items: List<FileItem>) : Prompt
        data class Info(val items: List<FileItem>) : Prompt
        data class Link(val item: FileItem) : Prompt
        data class Hash(val items: List<FileItem>) : Prompt
        data class NoApp(val item: FileItem) : Prompt
    }

    enum class Way { BEST, OTHER_APP, TEXT }

    private val app = stage.app
    private val connection: Connection get() = model.connection
    private val server: SavedServer get() = model.server
    var prompt: Prompt? by mutableStateOf(null)

    /** `task` is what for, if that is not up to the user. */
    fun enterSudo(task: String? = null) {
        stage.attempt(localized(R.string.could_not_enter_sudo_mode)) { nav.enterSudo(connection, stage, task) }
    }

    /** Leaves the search for the folder that something was found in. */
    fun showEnclosing(item: FileItem) {
        val folder = item.path.parent
        model.clearSelection()
        if (folder != model.path) return nav.open(server, folder, highlight = item.path)
        model.query = null
        model.highlight = item.path
    }

    /**
     * Does something, and once more in sudo mode if the server does not permit it. `task` is what it is, such
     * as “Deleting this”, for asking the user whether to enter that. If they say no, there is nothing more to
     * tell them.
     */
    private suspend fun change(task: String, work: suspend (Connection) -> Unit) {
        val connection = connection
        try {
            work(connection)
        } catch (error: Exception) {
            if (error.errorKind != ErrorKind.PERMISSION_DENIED || !connection.canElevate) throw error
            work(nav.enterSudo(connection, stage, task) ?: return)
        }
    }

    fun showOriginal(item: FileItem) {
        if (item.kind != EntryKind.SYMLINK || !model.connection.session.supportsSymlinks()) return
        val start = model.path
        stage.attempt(localized(R.string.could_not_show_the_original_of, item.name)) {
            change(localized(R.string.following, item.name)) { connection ->
                val target = stage.waiting(localized(R.string.following, item.name)) {
                    connection.session.resolve(item.path)
                }
                if (model.path != start) return@change
                val folder = target.parent
                if (folder == model.path) {
                    model.highlight = target
                    if (model.shown.orEmpty().none { it.path == target }) model.refresh()
                } else {
                    nav.open(server, folder, highlight = target)
                }
            }
        }
    }

    fun open(item: FileItem, way: Way = Way.BEST) {
        if (item.isFolder) return nav.open(server, item.path)
        stage.attempt(localized(R.string.could_not_open, item.name)) {
            change(localized(R.string.opening, item.path.text)) { target ->
                if (item.kind == EntryKind.SYMLINK) {
                    val isFolder = stage.waiting(localized(R.string.opening, item.name)) { target.session.isFolder(item.path) }
                    if (isFolder) return@change nav.open(server, item.path)
                }
                val copy = prepare(item, target)
                val isText = when (way) {
                    Way.OTHER_APP -> false
                    Way.TEXT -> true
                    Way.BEST -> !FileKinds.isBetterShown(item.name) && looksLikeText(copy)
                }
                if (!isText) return@change view(item, isChosen = way == Way.OTHER_APP)
                if (copy.content.length() > TextFormat.LIMIT) throw IOException(localized(R.string.it_is_too_large_to_be))
                nav.edit(server, item.path)
            }
        }
    }

    /** Gets it now, with the user watching, so that the other app does not have to wait. */
    private suspend fun prepare(item: FileItem, target: Connection): WorkingCopy = stage.waiting(localized(R.string.opening, item.name)) { busy ->
        app.edits.prepare(target, item.path) { busy.job = it }.also { busy.job = null }
    }

    private suspend fun looksLikeText(copy: WorkingCopy): Boolean = withContext(Dispatchers.IO) {
        if (copy.content.length() > TextFormat.LIMIT) return@withContext false
        val start = copy.content.inputStream().use { input ->
            val buffer = ByteArray(8192)
            buffer.copyOf(input.read(buffer).coerceAtLeast(0))
        }
        // This has zeros in it, but says so.
        val isMarked = start.size >= 2 && (start[0].toInt() and 0xff) + (start[1].toInt() and 0xff) == 0xff + 0xfe
        isMarked || FileKinds.looksLikeText(start)
    }

    /** What is changed there comes back to the server by itself. */
    private fun view(item: FileItem, isChosen: Boolean) {
        val uri = StarportDocuments.uri(context, server, item)
        try {
            context.startActivity(if (isChosen) chooser(context, uri) else intent(Intent.ACTION_VIEW, uri))
        } catch (_: ActivityNotFoundException) {
            prompt = Prompt.NoApp(item)
        }
    }

    fun newFolder(name: String) {
        val folder = model.path ?: return
        stage.attempt(localized(R.string.could_not_create_the_folder)) {
            change(localized(R.string.creating, folder.child(name).text)) { target ->
                stage.waiting(localized(R.string.creating, name)) { target.session.makeFolder(folder.child(name)) }
                model.highlight = folder.child(name)
                target.changed(folder)
            }
        }
    }

    fun newSymlink(name: String, target: String) {
        val folder = model.path ?: return
        val path = folder.child(name)
        stage.attempt(localized(R.string.could_not_create_the_symbolic_link)) {
            change(localized(R.string.creating, path.text)) { connection ->
                stage.waiting(localized(R.string.creating, name)) { connection.session.symlink(path, target) }
                model.highlight = path
                connection.changed(folder)
            }
        }
    }

    fun newVault(name: String, password: String, remember: Boolean) {
        val folder = model.path ?: return
        val path = folder.child(name)
        stage.attempt(localized(R.string.could_not_create_the_vault)) {
            change(localized(R.string.creating, path.text)) { connection ->
                stage.waiting(localized(R.string.creating, name)) {
                    connection.session.createVault(path, password, remember)
                }
                model.highlight = path
                connection.changed(folder)
            }
        }
    }

    fun lockVault() {
        val vault = model.path?.let(connection::openVault) ?: return
        app.connections[server.id]?.lockVault(vault)
        connection.lockVault(vault)
        nav.goUp(server, vault)
    }

    fun newFile(name: String) {
        val folder = model.path ?: return
        stage.attempt(localized(R.string.could_not_create_the_file)) {
            // On the server from the start, like everything else that is shown here.
            val path = folder.child(name)
            change(localized(R.string.creating, path.text)) { target ->
                stage.waiting(localized(R.string.creating, name)) { app.edits.save(target, path, ByteArray(0), expected = null) }
                nav.edit(server, path)
            }
        }
    }

    fun rename(item: FileItem, name: String) {
        if (name == item.name) return
        val new = item.path.parent.child(name)
        stage.attempt(localized(R.string.could_not_rename, item.name)) {
            change(localized(R.string.renaming_to, item.path.text, name)) { target ->
                stage.waiting(localized(R.string.renaming, item.name)) { target.session.rename(item.path, item.kind, new) }
                model.clearSelection()
                model.highlight = new
                target.moved(item.path, new, item.isFolder)
                target.changed(new.parent)
            }
        }
    }

    /** Not every server has them. */
    val canEditPermissions: Boolean get() = server.kind.hasPermissions

    fun askForPermissions(items: List<FileItem>) {
        if (items.isEmpty()) return
        val what = describe(items)
        stage.attempt(localized(R.string.could_not_change_the_permissions_of, what)) {
            val edit = stage.waiting(localized(R.string.reading_the_permissions_of, what)) { connection.session.modes(items.map { it.path }) }
            prompt = Prompt.Permissions(items, edit)
        }
    }

    fun setPermissions(items: List<FileItem>, edit: ModeEdit) {
        model.clearSelection()
        val paths = items.map { it.path }
        val what = nameOrCount(paths.map { it.text })
        stage.attempt(localized(R.string.could_not_change_the_permissions_of, describe(items))) {
            // Those that were changed already stay as they are if it is done again.
            change(localized(R.string.changing_the_permissions_of, what)) { target ->
                try {
                    stage.waiting(localized(R.string.changing_permissions)) { target.session.setModes(paths, edit) }
                } finally {
                    // Some may have changed even if others couldn't.
                    paths.map { it.parent }.distinct().forEach(target::changed)
                }
            }
        }
    }

    fun delete(items: List<FileItem>) {
        model.clearSelection()
        // If the server does not permit it, sudo mode is offered as for every other transfer.
        app.transfers.delete(items.separate(), connection)
    }

    /** Never replaces anything. */
    fun move(items: List<FileItem>, target: ServerPath) {
        model.clearSelection()
        val what = nameOrCount(items.map { it.path.displayName })
        // What was moved already is not there to be moved again.
        val left = items.separate().filterTo(mutableListOf()) { it.path.parent != target }
        stage.attempt(localized(R.string.could_not_move_everything)) {
            change(localized(R.string.moving_to, what, target.text)) { connection ->
                val touched = linkedSetOf(target)
                try {
                    stage.waiting(localized(R.string.moving, what)) {
                        while (left.isNotEmpty()) {
                            val item = left.first()
                            val path = item.path
                            val new = target.child(path.name ?: ByteArray(0))
                            connection.session.rename(path, item.kind, new)
                            left.removeAt(0)
                            connection.moved(path, new, item.isFolder)
                            touched += path.parent
                        }
                    }
                    stage.say(localized(R.string.moved_to, what, target.displayName), localized(R.string.open)) { nav.open(server, target) }
                } finally {
                    touched.forEach(connection::changed)
                }
            }
        }
    }

    fun copy(items: List<FileItem>, source: Connection, target: ServerPath, connection: Connection, isMove: Boolean = false) {
        model.clearSelection()
        app.transfers.copy(items.separate(), source, target, connection, isMove)
        val place = target.displayName
        val said = localized(if (isMove) R.string.moving_everything_to else R.string.copying_everything_to, place)
        stage.say(said, localized(R.string.show)) { nav.showTransfers() }
    }

    fun download(items: List<FileItem>) {
        model.clearSelection()
        app.transfers.download(items.separate(), connection)
        stage.say(localized(R.string.downloading_to_download_starport), localized(R.string.show)) { nav.showTransfers() }
    }

    fun share(items: List<FileItem>) = stage.attempt(localized(R.string.could_not_get_the_files_from)) {
        val what = describe(items)
        change(localized(R.string.downloading, what)) { connection ->
            // Other apps may take a while to read them, so they stay until the app is started again.
            val staging = Staging(context)
            val files = try {
                stage.waiting(localized(R.string.preparing_what, what)) { busy ->
                    items.map { item ->
                        val target = staging.place(localName(item.path.name ?: ByteArray(0)))
                        val job = connection.session.download(item.path.remote, item.kind, target.path, Existing.FAIL)
                        busy.job = job
                        job.run().problems.firstOrNull()?.let { throw StarportException.Failed(it.kind, it.message) }
                        target
                    }
                }
            } catch (error: Exception) {
                staging.remove()
                throw error
            }
            context.startActivity(shareIntent(context, files))
            model.clearSelection()
        }
    }

    fun copyAddress(item: FileItem) {
        copyText(context, server.address(item.path))
    }

    /** Copies an address where anyone can download the file for this many hours. */
    fun copyLink(item: FileItem, hours: Int) = stage.attempt(localized(R.string.could_not_create_a_link_to, item.name)) {
        val connection = connection
        val link = stage.waiting(localized(R.string.creating_a_link_to, item.name)) { connection.session.link(item.path, hours) }
        copyText(context, link)
    }

    /** A link may lead to a file, which only shows once it is followed. */
    fun canCalculateHashes(items: List<FileItem>): Boolean =
        items.isNotEmpty() && items.all { it.kind == EntryKind.FILE || it.kind == EntryKind.SYMLINK }

    fun hashing(items: List<FileItem>, algorithm: HashAlgorithm): Hashing =
        connection.session.hashing(items.map { it.path.remote }, algorithm)

    fun upload(uris: List<Uri>, folder: ServerPath? = null, onDone: () -> Unit = {}) =
        collect(folder, onDone) { staging -> uris.map { staging.take(it) } }

    fun uploadTree(uri: Uri) = collect(null) { staging -> listOf(staging.takeTree(uri)) }

    /** Gets hold of everything first, as other apps may not let us have it for long. */
    private fun collect(folder: ServerPath?, onDone: () -> Unit = {}, take: suspend (Staging) -> List<File>) {
        val target = folder ?: model.path ?: return
        stage.attempt(localized(R.string.could_not_read_the_files)) {
            val staging = app.transfers.staging()
            try {
                val files = stage.waiting(localized(R.string.getting_the_files_ready)) { take(staging) }
                app.transfers.upload(files, target, connection, staging)
            } catch (error: Exception) {
                staging.remove()
                throw error
            } finally {
                onDone()
            }
        }
    }

    /** What is being dragged, for this app only. */
    class Dragged(val connection: Connection, val items: List<FileItem>) {
        internal val id = UUID.randomUUID().toString()
    }

    /** Other apps can have files, but not folders. They are downloaded once they are dropped. */
    fun clip(items: List<FileItem>): ClipData {
        val files = items.filter { !it.isFolder }
        val types = files.map { FileKinds.mimeType(it.name) }.distinct().ifEmpty { listOf("application/x-starport") }
        val description = ClipDescription(files.firstOrNull()?.name ?: items.first().name, types.toTypedArray())
        val dragged = Dragged(connection, items)
        latest = dragged
        description.extras = PersistableBundle().apply { putString(DRAG, dragged.id) }
        if (files.isEmpty()) return ClipData(description, ClipData.Item(""))
        val uris = files.map { ClipData.Item(StarportDocuments.uri(context, server, it)) }
        return ClipData(description, uris.first()).apply { uris.drop(1).forEach(::addItem) }
    }

    companion object {
        private const val DRAG = "com.dangeredwolf.starport.drag"

        /** Android would only let the window that it comes from have this. */
        private var latest: Dragged? = null

        /** What other apps were given, until the app is started again. */
        private val given = ConcurrentHashMap.newKeySet<Uri>()

        fun hasShared(uri: Uri): Boolean = uri in given

        /** What is being dragged, if it comes from one of our windows. */
        fun dragged(event: DragEvent): Dragged? =
            latest?.takeIf { it.id == event.clipDescription?.extras?.getString(DRAG) }

        private fun intent(action: String, uri: Uri): Intent {
            val name = StarportDocuments.name(uri)
            return Intent(action).setDataAndType(uri, FileKinds.mimeType(name))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        }

        /** Everything that takes such a file, including what can only edit, and says nothing about showing. */
        fun chooser(context: Context, uri: Uri): Intent {
            fun apps(action: String) = context.packageManager
                .queryIntentActivities(intent(action, uri), PackageManager.MATCH_DEFAULT_ONLY).map { it.activityInfo }
            val known = apps(Intent.ACTION_VIEW).map { it.packageName }.toSet() + context.packageName
            val editors = apps(Intent.ACTION_EDIT).filter { it.packageName !in known }
                .map { intent(Intent.ACTION_EDIT, uri).setComponent(ComponentName(it.packageName, it.name)) }
            return Intent.createChooser(intent(Intent.ACTION_VIEW, uri), null)
                .putExtra(Intent.EXTRA_INITIAL_INTENTS, editors.toTypedArray<Parcelable>())
        }

        fun shareIntent(context: Context, files: List<File>): Intent {
            val uris = files.map { FileProvider.getUriForFile(context, "${context.packageName}.files", it) }
            given += uris
            val types = files.map { FileKinds.mimeType(it.name) }.distinct()
            val type = types.singleOrNull()
                ?: types.map { it.substringBefore('/') }.distinct().singleOrNull()?.let { "$it/*" } ?: "*/*"
            val send = if (uris.size == 1) Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, uris[0])
            else Intent(Intent.ACTION_SEND_MULTIPLE).putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris))
            send.setType(type).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            send.clipData = ClipData(null, arrayOf(type), ClipData.Item(uris[0])).apply {
                uris.drop(1).forEach { addItem(ClipData.Item(it)) }
            }
            return Intent.createChooser(send, null).apply { if (context !is Activity) addFlags(Intent.FLAG_ACTIVITY_NEW_TASK) }
        }
    }
}

/** The name of a file, or how many there are. */
fun describe(items: List<FileItem>): String = nameOrCount(items.map { it.name })

fun copyText(context: Context, text: String) {
    // Android says that it was copied.
    context.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText(null, text))
}
