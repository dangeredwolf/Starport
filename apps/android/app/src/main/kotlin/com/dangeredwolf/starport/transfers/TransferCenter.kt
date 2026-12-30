package com.dangeredwolf.starport.transfers

import android.Manifest
import android.media.MediaScannerConnection
import android.os.Build
import android.os.Environment
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.neverEqualPolicy
import androidx.compose.runtime.setValue
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import com.dangeredwolf.starport.Notices
import com.dangeredwolf.starport.core.ConflictAnswer
import com.dangeredwolf.starport.core.ConflictRule
import com.dangeredwolf.starport.core.Existing
import com.dangeredwolf.starport.core.RemoteName
import com.dangeredwolf.starport.core.Resolution
import com.dangeredwolf.starport.core.TransferDirection
import com.dangeredwolf.starport.core.TransferEnd
import com.dangeredwolf.starport.core.TransferHost
import com.dangeredwolf.starport.core.TransferQueue
import com.dangeredwolf.starport.core.TransferRoot
import com.dangeredwolf.starport.core.TransferServer
import com.dangeredwolf.starport.core.localNames
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.ServerPath
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * All transfers. The core keeps those that go on after the app was closed. Deleting things and whatever is done as
 * root end with the app, as nobody should do those over because of a list. For the main thread.
 */
class TransferCenter(private val app: AppModel, folder: File = File(app.context.noBackupFilesDir, "Transfers")) {
    /** What is going on comes first, then what is next, and then what is over, with the latest first. */
    var transfers by mutableStateOf(emptyList<Transfer>(), neverEqualPolicy())
        private set

    /** What there is to say here about those in the queue. */
    private val queued = HashMap<ULong, Transfer>()

    /** Those that end with the app, latest first. */
    private val direct = mutableListOf<Transfer>()

    /** What Android wants to wait for now. */
    private val held = mutableSetOf<Transfer>()

    /** For copies of what is to be uploaded. Android cleans up the cache whenever it likes, but not this. */
    private val stagingFolder = File(folder, "Staging").apply { mkdirs() }

    /** What was there before. */
    private val leftovers = stagingFolder.listFiles().orEmpty()

    // Android may move the app to another place, together with all of its files.
    private val queue = TransferQueue(
        folder.path, listOf(TransferRoot("data", app.context.dataDir.path)), stagingFolder.path,
        app.preferences.settings, Host(),
    )

    /** Goes up several times per second while there is progress to show. */
    var beat by mutableLongStateOf(0)
        private set
    private var heartbeat: Job? = null
    private var sweep: Job? = null

    /** Folders on servers that need to be looked at again. */
    private val changed = LinkedHashSet<Pair<Connection, ServerPath>>()
    private var lastReport = 0L

    private val endings = MutableSharedFlow<Transfer>(extraBufferCapacity = 100)

    /** Transfers that are over, successfully or not. */
    val ended: SharedFlow<Transfer> = endings.asSharedFlow()

    val active: List<Transfer> get() = transfers.filter { it.isActive }

    init {
        app.scope.launch {
            app.networkChanges.collect {
                // The network takes a moment to settle.
                delay(1000)
                queue.networkChanged()
                resume()
            }
        }
        app.scope.launch {
            app.preferences.changes.collect {
                queue.useSettings(app.preferences.settings)
                tidy()
            }
        }
        if (leftovers.isNotEmpty()) app.scope.launch(Dispatchers.IO) {
            // If the list cannot be read, there may be others that need them.
            val needed = queue.baggage()?.map { File(it).name } ?: return@launch
            leftovers.filter { it.name !in needed }.forEach { it.deleteRecursively() }
        }
    }

    /** What the core has to know about servers, and tells about transfers. It does so on any thread. */
    private inner class Host : TransferHost {
        private val isTold = AtomicBoolean()

        override suspend fun session(server: TransferServer): TransferEnd? = app.connections.forTransfers(server)

        override suspend fun resolve(transfer: ULong, item: UInt): ConflictAnswer = withContext(Dispatchers.Main) {
            val found = find(transfer) ?: return@withContext ConflictAnswer(Resolution.STOP, false)
            // It may have been waiting for the server until now.
            update()
            found.resolve(item, app.dialogs)
        }

        override fun ended(transfer: ULong, item: UInt, isOver: Boolean) {
            app.scope.launch(Dispatchers.Main) {
                val found = find(transfer) ?: return@launch
                found.items(item.toInt(), 1).forEach { ended(found, it, isOver) }
            }
        }

        /** Comes rather often. */
        override fun changed() {
            if (!isTold.compareAndSet(false, true)) return
            app.scope.launch(Dispatchers.Main) {
                delay(30)
                isTold.set(false)
                update()
            }
        }
    }

    private fun find(number: ULong): Transfer? {
        if (number !in queued) update()
        return queued[number]
    }

    /** Waits until everything from before is there. */
    suspend fun loaded() {
        queue.loaded()
        update()
    }

    /** What is in the queue goes on with the next one. Android ends the app without telling, so this is for tests. */
    internal suspend fun stop() {
        cancelDirect()
        queue.close(3000u)
        heartbeat?.cancel()
    }

    /** For copies of files that are to be uploaded. */
    fun staging() = Staging(app.context, stagingFolder)

    private fun end(connection: Connection) =
        TransferEnd(app.servers.reference(connection.server), connection.session)

    private fun begin(
        direction: TransferDirection, connection: Connection, place: String, source: Connection? = null,
    ): Transfer {
        if (direction == TransferDirection.DELETE || connection.isElevated || source?.isElevated == true) {
            val transfer = Transfer(direction, connection, place, app, source)
            transfer.onItemEnd = { ended(transfer, it, isOver = transfer.isOver) }
            direct.add(0, transfer)
            return transfer
        }
        val transfer = Transfer(queue.begin(direction, place, end(connection), source?.let(::end)), app)
        queued[transfer.number] = transfer
        return transfer
    }

    /** `staging` has copies of files that are only there for this. */
    fun upload(files: List<File>, folder: ServerPath, connection: Connection, staging: Staging? = null): Transfer {
        val transfer = begin(TransferDirection.UPLOAD, connection, folder.displayName)
        staging?.let(transfer::keep)
        for (file in files) transfer.upload(file, folder)
        started(transfer)
        return transfer
    }

    /** To where people look for what they downloaded. */
    fun download(items: List<FileItem>, connection: Connection): Transfer {
        val transfer = begin(TransferDirection.DOWNLOAD, connection, downloads.name)
        downloads.mkdirs()
        // Nobody wants to be asked about what is in Downloads already.
        val existing = if (app.preferences.settings.conflicts == ConflictRule.ASK) Existing.KEEP_BOTH else Existing.FAIL
        val names = localNames(downloads.path, items.map { RemoteName(it.path.name ?: ByteArray(0), it.isFolder) })
        for ((item, name) in items.zip(names)) transfer.download(item, File(downloads, name), existing)
        started(transfer)
        return transfer
    }

    /**
     * From `source` into `folder` on another server. To move things, the originals are deleted once everything
     * has arrived.
     */
    fun copy(
        items: List<FileItem>, source: Connection, folder: ServerPath, connection: Connection, isMove: Boolean = false,
    ): Transfer {
        val direction = if (isMove) TransferDirection.MOVE else TransferDirection.COPY
        val transfer = begin(direction, connection, folder.displayName, source)
        for (item in items) transfer.copy(item, source, folder)
        started(transfer)
        return transfer
    }

    fun delete(items: List<FileItem>, connection: Connection): Transfer {
        val transfer = begin(TransferDirection.DELETE, connection, connection.server.title)
        for (item in items) transfer.delete(item.path, item.name, item.kind)
        started(transfer)
        return transfer
    }

    /**
     * Goes on with only what the server did not permit before. The connection is one that may. This takes the
     * place of the first attempt, unless there is more to say about that.
     */
    fun redoDenied(transfer: Transfer, connection: Connection): Transfer? {
        // It may have been taken care of while the user was being asked.
        if (transfer.denied.isEmpty() || transfer !in transfers) return null
        val retry = begin(transfer.direction, connection, transfer.place)
        // It has the files, and nothing is lost if the app is closed before this is over.
        if (transfer.wasOnlyDenied) retry.original = transfer
        retry.takeOverDenied(transfer)
        started(retry)
        return retry
    }

    private fun started(transfer: Transfer) {
        transfer.ready()
        update()
        if (active.isEmpty()) return
        keepGoing(app.context)
        // Deleting is over too soon for anyone to want to hear about it.
        if (transfer.direction != TransferDirection.DELETE && Build.VERSION.SDK_INT >= 33) {
            app.scope.launch { app.permissions.ask(Manifest.permission.POST_NOTIFICATIONS) }
        }
    }

    /** Something of a transfer has ended. If `isOver`, that was all of it. */
    private fun ended(transfer: Transfer, item: Transfer.Item, isOver: Boolean) {
        transfer.refresh()
        // Nobody looks at servers that are not open.
        val connection = transfer.connection
        val origin = if (transfer.sourceTitle == null) connection else transfer.source
        if (connection != null) item.changes?.let { changed += connection to it }
        if (origin != null) item.target?.let { path ->
            changed += origin to path.parent
            if (item.error == null) origin.gone(path, item.isFolder)
        }
        if (isOver) {
            reportChanges()
            if (transfer.direction == TransferDirection.DOWNLOAD) announce(transfer.savedFiles)
            transfer.original?.takeIf { !transfer.canRetry }?.let {
                transfer.original = null
                forget(it)
            }
            endings.tryEmit(transfer)
            val isLooking = ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
            if (!isLooking && !transfer.isSafeToRetry && !transfer.wasCancelled) Notices.result(app.context, transfer)
        }
        update()
        tidy()
    }

    /** Lets go of what is done, if the user wants that to happen by itself. */
    private fun tidy() {
        sweep?.cancel()
        sweep = null
        val patience = app.preferences.clearDelay?.inWholeMilliseconds ?: return
        val now = SystemClock.elapsedRealtime()
        val ends = transfers.filter { it.isSettled }.mapNotNull { transfer -> transfer.endTime?.let { transfer to it + patience } }
        val soonest = ends.map { it.second }.filter { it > now }.minOrNull()
        if (soonest != null) {
            sweep = app.scope.launch {
                delay(soonest - now)
                tidy()
            }
        }
        val old = ends.filter { it.second <= now }
        if (old.isEmpty()) return
        old.forEach { forget(it.first) }
        update()
    }

    /** So that they show up in galleries and the like. */
    private fun announce(files: List<File>) {
        val all = files.flatMap { if (it.isDirectory) it.walk().filter(File::isFile).take(5000).toList() else listOf(it) }
        if (all.isNotEmpty()) {
            MediaScannerConnection.scanFile(app.context, all.map { it.path }.toTypedArray(), null, null)
        }
    }

    /** So that whoever shows these folders is up to date. */
    private fun reportChanges() {
        lastReport = System.nanoTime()
        val report = changed.toList()
        changed.clear()
        for ((connection, folder) in report) connection.changed(folder)
    }

    private fun update() {
        val groups = queue.transfers().associateBy { it.id() }
        queued.keys.retainAll(groups.keys)
        for ((number, group) in groups) {
            if (number in queued) group.close() else queued[number] = Transfer(group, app)
        }
        val hidden = direct.mapNotNull { it.original }
        val all = direct + groups.keys.mapNotNull { queued[it] }.filter { it !in hidden }
        all.forEach { it.refresh() }
        val (over, open) = all.partition { it.isOver }
        // The core has put its own in order already.
        val ended = over.filter { it.isQueued }.toMutableList()
        for (transfer in over.filter { !it.isQueued }) {
            val next = ended.indexOfFirst { (it.endTime ?: 0) < (transfer.endTime ?: 0) }
            ended.add(if (next < 0) ended.size else next, transfer)
        }
        transfers = open.sortedByDescending { it.isActive } + ended
        beat++
        if (active.isEmpty()) {
            heartbeat?.cancel()
            heartbeat = null
        } else if (heartbeat == null) {
            keepGoing(app.context)
            heartbeat = app.scope.launch {
                while (isActive) {
                    delay(200)
                    active.forEach { it.measure() }
                    // Not after each of a thousand files.
                    if (changed.isNotEmpty() && System.nanoTime() - lastReport > 2_000_000_000) reportChanges()
                    beat++
                }
            }
        }
    }

    fun retry(transfer: Transfer) {
        app.scope.launch {
            // Nobody has asked for that yet if the server was not open since the app was started.
            if (transfer.isQueued && transfer.connection == null) {
                transfer.addresses.forEach { app.localNetwork.allow(it.host, app.dialogs) }
            }
            transfer.retry()
            started(transfer)
        }
    }

    fun pauseAll() = queue.pauseAll()
    fun resumeAll() = queue.resumeAll()
    val canPauseAny: Boolean get() = transfers.any { it.canPause }
    val canResumeAny: Boolean get() = transfers.any { it.canResume }

    /** Goes before everything else that has not begun yet. */
    fun prioritize(transfer: Transfer, isPrioritized: Boolean) = queue.prioritize(transfer.number, isPrioritized)

    private val movable: List<Transfer> get() = transfers.filter { it.canBeMoved }

    /** Whether there is one to change places with. */
    fun canShift(transfer: Transfer, isUp: Boolean): Boolean {
        val movable = movable
        val index = movable.indexOf(transfer)
        return index >= 0 && if (isUp) index > 0 else index < movable.lastIndex
    }

    /** Changes places with the one that is next to it. */
    fun shift(transfer: Transfer, isUp: Boolean) {
        val movable = movable
        if (!canShift(transfer, isUp)) return
        val index = movable.indexOf(transfer)
        queue.moveBefore(transfer.number, movable.getOrNull(if (isUp) index - 1 else index + 2)?.number)
    }

    /** Takes a transfer off the list. If it is not over, this also stops it. */
    fun remove(transfer: Transfer) {
        transfer.cancel()
        forget(transfer)
        update()
    }

    private fun forget(transfer: Transfer) {
        transfer.original?.let(::forget)
        if (transfer.isQueued) {
            queue.remove(transfer.number)
        } else {
            transfer.forget()
            direct -= transfer
        }
    }

    /** What is paused, or could still be finished, stays. */
    fun clearFinished() {
        direct.filter { it.isClearable }.forEach(::forget)
        queue.clearFinished()
        update()
    }

    /** The server let us in, so what was waiting for that goes on. */
    internal fun connected(connection: Connection) = queue.connected(end(connection))

    /** What was going on waits until the user connects again, or until the app is started the next time. */
    internal fun disconnected(connection: Connection) {
        cancelDirect(connection)
        queue.disconnected(app.servers.reference(connection.server))
    }

    /** Ends those that do not go on later. */
    fun cancelDirect(connection: Connection? = null) {
        app.scope.launch {
            direct.filter { connection == null || it.connection === connection || it.source === connection }
                .forEach { it.cancel() }
        }
    }

    /** The user does not want anything to go on right now. */
    fun stopForNow() {
        pauseAll()
        cancelDirect()
    }

    /** Whether there is something to stay awake for. */
    internal val isBusy: Boolean get() = transfers.any { it.isActive || it.triesAgainSoon }

    /** Android wants everything to stop for now. */
    internal fun suspendAll() {
        val busy = transfers.filter { it.isActive || it.triesAgainSoon }
        held += busy.filter { it.isQueued }
        busy.forEach { it.suspend() }
    }

    /** Picks up what stopped for no reason of its own. What would replace or delete something waits for the user. */
    fun resume() {
        val waiting = held.toList() + direct.filter { it.isSafeToRetry }
        held.clear()
        if (waiting.isEmpty()) return
        waiting.forEach { it.retry(isAutomatic = true) }
        update()
    }

    companion object {
        @Suppress("DEPRECATION")
        val downloads: File
            get() = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Starport")
    }
}
