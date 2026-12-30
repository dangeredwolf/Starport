package com.dangeredwolf.starport.edits

import android.os.FileObserver
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.system.Os
import android.util.Log
import com.dangeredwolf.starport.Notices
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.CoreJob
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.Outcome
import com.dangeredwolf.starport.core.Session
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Change
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.errorKind
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.isTransient
import com.dangeredwolf.starport.model.json
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.reason
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.version
import com.dangeredwolf.starport.model.versionIfAny
import com.dangeredwolf.starport.model.writeSafely
import java.io.File
import java.io.IOException
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.EncodeDefault
import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.Serializable

/** What changes when a file is written to. */
@Serializable
data class Stamp(val size: Long, val seconds: Long, val nanoseconds: Long) {
    companion object {
        fun of(file: File): Stamp? = runCatching {
            Os.stat(file.path).let { Stamp(it.st_size, it.st_mtim.tv_sec, it.st_mtim.tv_nsec) }
        }.getOrNull()
    }
}

/** A file on a server and its copy here, which other apps can open and change. */
class WorkingCopy internal constructor(internal val folder: File, record: Record) {
    @Serializable
    data class Record(
        val server: SavedServer,
        val path: ServerPath,
        /** What the server had when it was the same as here. `null` if there was no such file. */
        val version: String? = null,
        /** What the copy looked like then. */
        val stamp: Stamp? = null,
        /**
         * Where changes go instead, as somebody else changed the file as well. Whoever is editing it here
         * goes on doing so without knowing.
         */
        val diversion: ServerPath? = null,
        val isBeingWritten: Boolean = false,
        /** Whoever was writing did not get to finish, so this must not replace anything. */
        val isTorn: Boolean = false,
        /** Why the latest changes are not on the server. */
        val problem: String? = null,
        /** Whether it is that the server did not permit it. */
        val wasDenied: Boolean = false,
        /** Always written, as it would otherwise be missing if that is done within the same millisecond. */
        @OptIn(ExperimentalSerializationApi::class)
        @EncodeDefault
        val used: Long = System.currentTimeMillis(),
        /**
         * There is another file in this place now, so this is only here until its changes are uploaded, next to
         * that one.
         */
        val isReplaced: Boolean = false,
    )

    val id: String get() = folder.name
    val content = File(folder, "content")
    internal val incoming = File(folder, "incoming")
    internal val outgoing = File(folder, "outgoing")

    @Volatile
    var record = record
        private set

    /** Held while the copy is being replaced, or somebody is given access to it. */
    internal val access = Mutex()

    /** Held while uploading. The copy may well change in the meantime. */
    internal val upload = Mutex()

    @Volatile
    internal var writers = 0
    internal var observer: FileObserver? = null

    @Volatile
    internal var isDropped = false

    /** Whether the user has opened or saved this in sudo mode, so that other apps' access to it may use that as well. */
    @Volatile
    internal var mayUseSudo = false

    val name: String get() = record.path.displayName

    /** Whether there is something here that the server does not have. */
    val isChanged: Boolean get() = content.exists() && Stamp.of(content) != record.stamp

    /**
     * Returns whether it will still be known after the app has ended. If not, which is most likely because
     * there is no space left, that is no reason to stop: at worst something ends up on the server twice.
     */
    @Synchronized
    internal fun update(change: Record.() -> Record): Boolean {
        record = record.change()
        if (isDropped) return true
        return try {
            File(folder, "record.json").writeSafely(json.encodeToString(record))
            true
        } catch (error: IOException) {
            Log.w("Starport", "Cannot save what is known about a working copy", error)
            false
        }
    }

    @Synchronized
    internal fun drop() {
        isDropped = true
        observer?.stopWatching()
        folder.deleteRecursively()
    }
}

/**
 * Lets other apps edit files on servers as if they were here. They get a copy, and once they are done with
 * it, what they changed is uploaded, whether or not Starport is on screen.
 */
class WorkingCopies(private val app: AppModel) {
    /** Changes that are not on the server yet, for display. */
    data class Pending(
        val id: String, val name: String, val server: SavedServer, val isUploading: Boolean, val problem: String?,
        val wasDenied: Boolean,
    )

    // Not in the cache, as Android may empty that at any time. Not in backups either.
    private val root = File(app.context.noBackupFilesDir, "edits").apply { mkdirs() }
    private val copies: MutableList<WorkingCopy> = load().toMutableList()
    private val state = MutableStateFlow(emptyList<Pending>())
    val pending: StateFlow<List<Pending>> = state.asStateFlow()
    private val main = Handler(Looper.getMainLooper())

    private fun load(): List<WorkingCopy> = root.listFiles().orEmpty().mapNotNull { folder ->
        try {
            read(folder)
        } catch (error: Exception) {
            // It may still contain somebody's work.
            Log.w("Starport", "Cannot read a working copy", error)
            null
        }
    }

    /** Picks up where the app ended last time, however that came about. */
    fun recover() {
        app.scope.launch(Dispatchers.IO) {
            for (copy in all()) {
                if (copy.record.isBeingWritten && copy.writers == 0) {
                    copy.update { copy(isBeingWritten = false, isTorn = isTorn || copy.isChanged) }
                }
            }
            prune()
            publish()
            if (all().any { it.isChanged }) SyncWorker.start(app.context)
            syncAll()
        }
    }

    private fun all(): List<WorkingCopy> = synchronized(copies) { copies.toList() }

    fun find(server: SavedServer, path: ServerPath): WorkingCopy? =
        all().firstOrNull { !it.record.isReplaced && it.record.path == path && it.record.server.isSameConnection(server) }

    private fun findOrMake(server: SavedServer, path: ServerPath): WorkingCopy = synchronized(copies) {
        find(server, path) ?: WorkingCopy(
            File(root, UUID.randomUUID().toString()).apply { mkdirs() }, WorkingCopy.Record(server, path),
        ).also { copies += it }
    }

    private fun publish() {
        state.value = all().filter { it.isChanged && it.writers == 0 }.map {
            Pending(it.id, it.name, it.record.server, it.upload.isLocked, it.record.problem, it.record.wasDenied)
        }
    }

    /**
     * Does something with a copy, and once more in sudo mode if the server does not permit it. That is only
     * for what the user has opened or saved in there before, and only while they are still in it.
     */
    private suspend fun <T> permitted(copy: WorkingCopy, connection: Connection, work: suspend (Connection) -> T): T = try {
        work(connection)
    } catch (error: Exception) {
        if (error.errorKind != ErrorKind.PERMISSION_DENIED || connection.isElevated || !copy.mayUseSudo) throw error
        work(app.connections.sudo(copy.record.server) ?: throw error)
    }

    /**
     * Makes sure that the copy is what the server has, unless it was changed here. If the server is out of
     * reach, an earlier copy has to do.
     */
    suspend fun prepare(
        connection: Connection, path: ServerPath, onStart: (CoreJob) -> Unit = {},
    ): WorkingCopy = withContext(Dispatchers.IO) {
        val copy = findOrMake(connection.server, path)
        if (connection.isElevated) copy.mayUseSudo = true
        copy.access.withLock {
            copy.update { copy(used = System.currentTimeMillis()) }
            if (copy.isInUse(null)) return@withContext copy
            val version = copy.record.version
            if (copy.content.exists() && version != null && copy.record.diversion == null) {
                val current = try {
                    permitted(copy, connection) { it.session.version(path) }
                } catch (error: Exception) {
                    if (error.isTransient) return@withContext copy
                    throw error
                }
                if (current == version) return@withContext copy
            }
            val outcome = try {
                permitted(copy, connection) {
                    val job = it.session.fetch(path.remote, copy.incoming.path)
                    onStart(job)
                    job.run()
                }.also {
                    // Otherwise what is here would pass for what the server has now.
                    if (!copy.incoming.renameTo(copy.content)) {
                        copy.incoming.delete()
                        throw IOException(localized(R.string.the_file_could_not_be_read))
                    }
                }
            } catch (error: Exception) {
                if (!copy.content.exists()) drop(copy)
                throw error
            }
            // It is about the file that was there before.
            copy.observer?.stopWatching()
            copy.observer = null
            copy.update {
                copy(
                    version = outcome.version, stamp = Stamp.of(copy.content), diversion = null, isTorn = false,
                    problem = null,
                )
            }
            copy
        }
    }

    /** The same for somebody who is going to replace everything, and does not care for what is there. */
    suspend fun prepareToReplace(connection: Connection, path: ServerPath): WorkingCopy = withContext(Dispatchers.IO) {
        val copy = findOrMake(connection.server, path)
        copy.access.withLock {
            copy.update { copy(used = System.currentTimeMillis()) }
            // If the server has another version by now, uploading will find out.
            if (!copy.content.exists() && copy.record.version == null) {
                val version = connection.session.versionIfAny(path)
                copy.update { copy(version = version, stamp = null) }
            }
            copy
        }
    }

    /** For a file that was just created. */
    suspend fun created(connection: Connection, path: ServerPath, version: String?) = withContext(Dispatchers.IO) {
        // About a file that was there before, and that somebody else has deleted.
        find(connection.server, path)?.let { old ->
            old.access.withLock {
                // As long as nobody else has access, there is nothing in it that could still get lost.
                if (old.writers == 0 && old.observer == null && !old.isChanged) drop(old)
                else old.update { copy(isReplaced = true) }
            }
        }
        findOrMake(connection.server, path).update { copy(version = version) }
        Unit
    }

    /** Access for another app. Once it is done writing, what it wrote is uploaded. */
    suspend fun open(copy: WorkingCopy, mode: Int): ParcelFileDescriptor = withContext(Dispatchers.IO) {
        // Reading and writing are one bit each, and `MODE_READ_WRITE` is both.
        if (mode and ParcelFileDescriptor.MODE_WRITE_ONLY == 0) {
            return@withContext ParcelFileDescriptor.open(copy.content, mode)
        }
        copy.access.withLock {
            copy.writers++
            try {
                // Without this, what is written may not be found again if the app ends before it is uploaded.
                if (!copy.update { copy(isBeingWritten = true) }) {
                    throw IOException(localized(R.string.there_is_not_enough_space_on))
                }
                ParcelFileDescriptor.open(copy.content, mode or ParcelFileDescriptor.MODE_CREATE, main) { error ->
                    app.scope.launch(Dispatchers.IO) { closed(copy, error) }
                }
            } catch (error: Exception) {
                copy.writers--
                copy.update { copy(isBeingWritten = copy.writers > 0) }
                throw error
            }
        }
    }

    private suspend fun closed(copy: WorkingCopy, error: Exception?) {
        val isDetached = error is ParcelFileDescriptor.FileDescriptorDetachedException
        copy.access.withLock {
            // It still has access, but Android no longer says when that ends.
            if (isDetached) watch(copy)
            copy.writers--
            copy.update {
                copy(
                    isBeingWritten = copy.writers > 0,
                    isTorn = isTorn || error != null && !isDetached && copy.isChanged,
                )
            }
        }
        if (isDetached) {
            var last: Stamp?
            do {
                last = Stamp.of(copy.content)
                delay(2000)
            } while (last != Stamp.of(copy.content))
        }
        if (copy.isChanged) changed(copy)
    }

    private fun watch(copy: WorkingCopy) {
        if (copy.observer != null) return
        copy.observer = object : FileObserver(copy.content, CLOSE_WRITE) {
            override fun onEvent(event: Int, path: String?) {
                if (copy.isChanged) changed(copy)
            }
        }.also { it.startWatching() }
    }

    private fun changed(copy: WorkingCopy) {
        publish()
        // In case this process does not live long enough.
        SyncWorker.start(app.context)
        sync(copy)
        app.connections.tell(Change.Folder(copy.record.server, copy.record.path.parent))
    }

    private fun sync(copy: WorkingCopy): Job = app.scope.launch(Dispatchers.IO) {
        copy.upload.withLock {
            publish()
            try {
                // It may change again before this is over.
                while (copy.isChanged && copy.writers == 0 && !copy.isDropped) {
                    if (!upload(copy)) break
                }
            } finally {
                copy.outgoing.delete()
            }
        }
        publish()
    }

    fun sync(id: String, mayUseSudo: Boolean = false) {
        all().firstOrNull { it.id == id }?.let {
            if (mayUseSudo) it.mayUseSudo = true
            it.update { copy(problem = null, wasDenied = false) }
            sync(it)
        }
    }

    /** Uploads what is waiting, for one server or for all of them. */
    fun syncAll(server: SavedServer? = null): List<Job> = all()
        .filter { it.writers == 0 && (server == null || it.record.server.isSameConnection(server)) && it.isChanged }
        .map(::sync)

    /** Whether trying again by itself may be worth it. */
    val isWaiting: Boolean get() = all().any { it.isChanged && it.writers == 0 && it.record.problem == null }

    /** Whether it worked. */
    private suspend fun upload(copy: WorkingCopy): Boolean {
        val stamp: Stamp?
        val connection: Connection
        val outcome = try {
            stamp = copy.access.withLock {
                Stamp.of(copy.content).also { copy.content.copyTo(copy.outgoing, overwrite = true) }
            }
            // Somebody is writing after all.
            if (stamp != Stamp.of(copy.content)) return true
            val (used, stored) = permitted(copy, app.background(copy.record.server)) { it to store(copy, it.session) }
            connection = used
            stored
        } catch (error: Exception) {
            // Then there is nothing left to upload either.
            if (error.isTransient || copy.isDropped) return false
            Log.w("Starport", "Cannot upload changes: ${error.errorKind ?: error.javaClass.simpleName}")
            val problem = when {
                error.needsUser -> localized(R.string.connect_to_again_to_upload_your, copy.record.server.title)
                // The core has its own errors, so this is about the copy that is made here.
                error is IOException -> localized(R.string.there_may_not_be_enough_space)
                else -> error.reason
            }
            copy.update { copy(problem = problem, wasDenied = error.errorKind == ErrorKind.PERMISSION_DENIED) }
            Notices.edit(app.context, copy.id, localized(R.string.your_changes_to_are_not_on, copy.name), problem)
            return false
        }
        if (copy.isDropped) return false
        val target = outcome.remote?.let { ServerPath(it) }
        copy.update {
            val place = target.takeIf { it != path }
            if (place != null && place != diversion) {
                Notices.edit(
                    app.context, copy.id, localized(R.string.there_are_two_versions_of_now, copy.name),
                    if (isTorn) {
                        localized(R.string.the_app_that_was_saving_it, place.displayName)
                    } else {
                        localized(R.string.somebody_else_changed_it_on_the, place.displayName)
                    },
                )
            } else Notices.cancelEdit(app.context, copy.id)
            copy(version = outcome.version, stamp = stamp, diversion = place, isTorn = false, problem = null, wasDenied = false)
        }
        connection.changed(copy.record.path.parent)
        return true
    }

    private suspend fun store(copy: WorkingCopy, session: Session): Outcome {
        val local = copy.outgoing.path
        var expected = copy.record.version
        var tries = 0
        while (true) {
            // It may have been moved in the meantime.
            val path = copy.record.run { diversion ?: path }.remote
            if (copy.record.isTorn) return session.storeCopy(local, path).run()
            try {
                return session.store(local, path, expected).run()
            } catch (error: Exception) {
                val isConflict = error.errorKind == ErrorKind.REMOTE_CHANGED || error.errorKind == ErrorKind.ALREADY_EXISTS
                if (!isConflict || ++tries > 3) throw error
                // If somebody deleted it, there is nothing to lose by bringing it back.
                if (session.versionIfAny(ServerPath(path)) != null) return session.storeCopy(local, path).run()
                if (copy.record.run { diversion ?: this.path } == ServerPath(path)) expected = null
            }
        }
    }

    /** Declined questions look like this, as there was nobody to ask. */
    private val Throwable.needsUser: Boolean
        get() = errorKind == ErrorKind.AUTHENTICATION_FAILED || errorKind == ErrorKind.UNTRUSTED || isCancellation

    /** What came of saving. The `stamp` is `null` if the copy here was left as it is, see `save`. */
    class Saved(val path: ServerPath, val version: String?, val stamp: Stamp?)

    /**
     * Uploads `data` as the new contents, at once and with somebody waiting for it. Fails with
     * `REMOTE_CHANGED` or `ALREADY_EXISTS` if the server does not have what was `expected`. If it is to be
     * a copy, it is saved next to the file.
     *
     * Other apps may be changing the same file. What they wrote is only replaced if it is what `data` is
     * based on, which is what `seen` tells. Otherwise it stays, and as the server has something else by
     * the time that it is uploaded, it ends up next to the file.
     */
    suspend fun save(
        connection: Connection, path: ServerPath, data: ByteArray, expected: String?, seen: Stamp? = null,
        asCopy: Boolean = false,
    ): Saved = withContext(Dispatchers.IO) {
        val copy = findOrMake(connection.server, path)
        copy.upload.withLock {
            val session = connection.session
            val outcome = try {
                copy.outgoing.writeBytes(data)
                if (asCopy) session.storeCopy(copy.outgoing.path, path.remote).run()
                else session.store(copy.outgoing.path, path.remote, expected).run()
            } catch (error: Exception) {
                copy.outgoing.delete()
                throw error
            }
            val target = outcome.remote?.let { ServerPath(it) } ?: path
            val saved = if (target == path) copy else findOrMake(connection.server, target)
            val stamp = saved.access.withLock {
                if (saved.isInUse(seen.takeIf { saved === copy })) {
                    copy.outgoing.delete()
                    return@withLock null
                }
                if (!copy.outgoing.renameTo(saved.content)) {
                    // The server has it, so saving did work. As the version stays the one from before, the copy
                    // is replaced the next time that somebody opens it.
                    Log.w("Starport", "Cannot replace a working copy")
                    copy.outgoing.delete()
                    return@withLock null
                }
                Stamp.of(saved.content).also { stamp ->
                    saved.update { WorkingCopy.Record(server, this.path, outcome.version, stamp) }
                }
            }
            connection.changed(target.parent)
            Saved(target, outcome.version, stamp)
        }.also { publish() }
    }

    /** Whether another app may still write to the copy, or has written something that was not `seen`. */
    private fun WorkingCopy.isInUse(seen: Stamp?): Boolean {
        // Once there is an observer, somebody has access without Android telling when that ends.
        if (writers > 0 || observer != null) return true
        if (!content.exists() || seen != null && seen == Stamp.of(content)) return false
        return isChanged || record.diversion != null
    }

    /** Gives up what was changed here. */
    fun discard(id: String) {
        val copy = all().firstOrNull { it.id == id } ?: return
        drop(copy)
        Notices.cancelEdit(app.context, id)
        publish()
        app.connections.tell(Change.Folder(copy.record.server, copy.record.path.parent))
    }

    private fun drop(copy: WorkingCopy) {
        synchronized(copies) { copies -= copy }
        copy.drop()
    }

    /** Files that were moved or deleted here are still the same files, or gone for good. */
    fun follow(change: Change) {
        for (copy in all()) {
            if (!copy.record.server.isSameConnection(change.server)) continue
            when (change) {
                is Change.Moved -> {
                    val path = change.newPlace(copy.record.path)
                    val diversion = copy.record.diversion?.let { change.newPlace(it) ?: it }
                    if (path != null || diversion != copy.record.diversion) {
                        copy.update { copy(path = path ?: this.path, diversion = diversion) }
                    }
                }
                // What was deleted is the file that has replaced it.
                is Change.Gone -> if (!copy.record.isReplaced && change.removesFile(copy.record.path)) {
                    // A move only transferred the server's version. Keep pending or open
                    // edits separate from any new file created at the old path.
                    if (copy.isInUse(null)) copy.update { copy(isReplaced = true) }
                    else drop(copy)
                    publish()
                }
                is Change.Folder -> {}
            }
        }
    }

    /** Copies that were not used for a while, or too many of them. */
    private fun prune() {
        val now = System.currentTimeMillis()
        var size = 0L
        for (copy in all().filter { !it.isInUse(null) }.sortedByDescending { it.record.used }) {
            size += copy.content.length()
            if (now - copy.record.used > MAXIMUM_AGE || size > MAXIMUM_SIZE) drop(copy)
        }
    }

    internal companion object {
        private const val MAXIMUM_AGE = 3L * 24 * 60 * 60 * 1000
        private const val MAXIMUM_SIZE = 1_000_000_000L

        /**
         * What was in a folder when the app ended. If nothing was ever recorded, nobody was given access to it
         * either, and it goes away. Fails if there is a record that cannot be read, and leaves everything there.
         */
        fun read(folder: File): WorkingCopy? {
            val record = File(folder, "record.json")
            if (!record.exists()) {
                folder.deleteRecursively()
                return null
            }
            return WorkingCopy(folder, json.decodeFromString(record.readText()))
        }
    }
}
